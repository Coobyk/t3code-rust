//! A provider CLI run as its own process group.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;

use crate::cause::ErrorCause;
use crate::env::EnvMap;
use crate::process_group::{signal_process_group, SIGKILL, SIGTERM};

/// How much trailing stderr is kept for exit diagnostics.
pub const STDERR_TAIL_BYTES: usize = 64 * 1024;
/// How long a process gets to exit after SIGTERM before its group is killed.
pub const DEFAULT_TERMINATE_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    pub executable: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// The complete environment. Nothing is inherited beyond it, so an instance's
    /// credentials never leak into another instance's process.
    pub env: EnvMap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessExit {
    pub code: Option<i32>,
    /// `SIG...` name when a signal ended the process.
    pub signal: Option<String>,
}

impl ProcessExit {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// The structural cause failure classification reads. `stderr` is used only to recognise
    /// known conditions and is never shown.
    pub fn to_cause(&self, tag: &str, stderr: &str) -> ErrorCause {
        let mut cause = ErrorCause::tagged(tag).with_field("stderr", stderr);
        if let Some(code) = self.code {
            cause = cause.with_field("code", code);
        }
        if let Some(signal) = &self.signal {
            cause = cause.with_field("signal", signal.clone());
        }
        cause
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("Could not start {executable}.")]
    Spawn {
        executable: String,
        #[source]
        source: std::io::Error,
    },
    #[error("The process has no {0} pipe.")]
    MissingPipe(&'static str),
}

impl ProcessError {
    /// True when the executable was not found, i.e. the provider is not installed.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Spawn { source, .. } if source.kind() == std::io::ErrorKind::NotFound)
    }
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGINT => "SIGINT".into(),
        libc::SIGQUIT => "SIGQUIT".into(),
        libc::SIGABRT => "SIGABRT".into(),
        libc::SIGKILL => "SIGKILL".into(),
        libc::SIGSEGV => "SIGSEGV".into(),
        libc::SIGPIPE => "SIGPIPE".into(),
        libc::SIGTERM => "SIGTERM".into(),
        other => format!("SIG{other}"),
    }
}

fn exit_of(status: std::process::ExitStatus) -> ProcessExit {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(signal_name)
    };
    #[cfg(not(unix))]
    let signal = None;
    ProcessExit {
        code: status.code(),
        signal,
    }
}

#[derive(Default)]
struct StderrTail(Mutex<VecDeque<u8>>);

impl StderrTail {
    fn push(&self, bytes: &[u8]) {
        let mut tail = self.0.lock().expect("stderr tail lock");
        tail.extend(bytes);
        let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
        tail.drain(..excess);
    }

    fn text(&self) -> String {
        let tail = self.0.lock().expect("stderr tail lock");
        let (front, back) = tail.as_slices();
        let mut bytes = front.to_vec();
        bytes.extend_from_slice(back);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// A running provider process. Dropping it kills the whole group.
pub struct ProviderProcess {
    pid: Option<u32>,
    stdin: Option<ChildStdin>,
    stdout: Option<BufReader<ChildStdout>>,
    stderr: Arc<StderrTail>,
    exit: watch::Receiver<Option<ProcessExit>>,
}

impl ProviderProcess {
    /// Starts the process in its own group with piped stdio.
    pub fn spawn(spec: &ProcessSpec) -> Result<Self, ProcessError> {
        let mut command = Command::new(&spec.executable);
        command
            .args(&spec.args)
            .env_clear()
            .envs(&spec.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        // Its own group, so signals reach the tools it starts and never this server.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|source| ProcessError::Spawn {
            executable: spec.executable.clone(),
            source,
        })?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().map(BufReader::new);
        let stderr = Arc::new(StderrTail::default());
        if let Some(mut pipe) = child.stderr.take() {
            let tail = Arc::clone(&stderr);
            tokio::spawn(async move {
                let mut buffer = [0u8; 8192];
                while let Ok(read) = pipe.read(&mut buffer).await {
                    if read == 0 {
                        break;
                    }
                    tail.push(&buffer[..read]);
                }
            });
        }
        let (exit_sender, exit) = watch::channel(None);
        tokio::spawn(wait_for_exit(child, pid, exit_sender));
        Ok(Self {
            pid,
            stdin,
            stdout,
            stderr,
            exit,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn take_stdin(&mut self) -> Result<ChildStdin, ProcessError> {
        self.stdin.take().ok_or(ProcessError::MissingPipe("stdin"))
    }

    pub fn take_stdout(&mut self) -> Result<BufReader<ChildStdout>, ProcessError> {
        self.stdout
            .take()
            .ok_or(ProcessError::MissingPipe("stdout"))
    }

    /// The last [`STDERR_TAIL_BYTES`] of stderr. For diagnostics only: it can hold secrets.
    pub fn stderr_tail(&self) -> String {
        self.stderr.text()
    }

    pub fn exit_status(&self) -> Option<ProcessExit> {
        self.exit.borrow().clone()
    }

    /// A handle that outlives borrows of the process, for exit watchers.
    pub fn exit_watch(&self) -> watch::Receiver<Option<ProcessExit>> {
        self.exit.clone()
    }

    pub async fn wait(&self) -> ProcessExit {
        let mut exit = self.exit.clone();
        loop {
            if let Some(status) = exit.borrow_and_update().clone() {
                return status;
            }
            if exit.changed().await.is_err() {
                return ProcessExit {
                    code: None,
                    signal: None,
                };
            }
        }
    }

    /// Signals the whole group. A group that is already gone is not an error.
    pub fn signal(&self, signal: i32) {
        if let Some(pid) = self.pid {
            if self.exit_status().is_none() {
                let _ = signal_process_group(i64::from(pid), signal);
            }
        }
    }

    /// SIGTERM, then SIGKILL for the whole group after `grace`. The group is killed even when
    /// the leader exits in time, since tools it started may ignore SIGTERM.
    pub async fn terminate(&self, grace: Duration) -> ProcessExit {
        self.signal(SIGTERM);
        let exit = match tokio::time::timeout(grace, self.wait()).await {
            Ok(exit) => exit,
            Err(_) => {
                self.kill_group();
                self.wait().await
            }
        };
        self.kill_group();
        exit
    }

    fn kill_group(&self) {
        if let Some(pid) = self.pid {
            let _ = signal_process_group(i64::from(pid), SIGKILL);
        }
    }
}

impl Drop for ProviderProcess {
    fn drop(&mut self) {
        self.kill_group();
    }
}

async fn wait_for_exit(
    mut child: Child,
    pid: Option<u32>,
    exit: watch::Sender<Option<ProcessExit>>,
) {
    let status = tokio::select! {
        status = child.wait() => status.ok(),
        // Every handle is gone: kill the group rather than leave an orphan.
        () = exit.closed() => {
            if let Some(pid) = pid {
                let _ = signal_process_group(i64::from(pid), SIGKILL);
            }
            child.wait().await.ok()
        }
    };
    let _ = exit.send(Some(status.map_or(
        ProcessExit {
            code: None,
            signal: None,
        },
        exit_of,
    )));
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::process_group::process_group_alive;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    fn sh(script: &str) -> ProcessSpec {
        ProcessSpec {
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            env: EnvMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
        }
    }

    #[tokio::test]
    async fn pipes_stdio_and_reports_exit_code() {
        let mut process =
            ProviderProcess::spawn(&sh("read line; echo \"got $line\"; echo oops >&2; exit 3"))
                .unwrap();
        let mut stdin = process.take_stdin().unwrap();
        let mut stdout = process.take_stdout().unwrap();
        stdin.write_all(b"hello\n").await.unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).await.unwrap();
        assert_eq!(line, "got hello\n");
        let exit = process.wait().await;
        assert_eq!(exit.code, Some(3));
        assert!(!exit.success());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(process.stderr_tail(), "oops\n");
        let cause = exit.to_cause("AcpProcessExitedError", &process.stderr_tail());
        assert_eq!(cause.field("code").and_then(|code| code.as_i64()), Some(3));
    }

    #[tokio::test]
    async fn environment_is_not_inherited() {
        std::env::set_var("T3RS_TEST_LEAK", "secret");
        let mut process = ProviderProcess::spawn(&sh("echo \"[${T3RS_TEST_LEAK}]\"")).unwrap();
        let mut line = String::new();
        process
            .take_stdout()
            .unwrap()
            .read_line(&mut line)
            .await
            .unwrap();
        assert_eq!(line, "[]\n");
    }

    #[tokio::test]
    async fn terminate_kills_children_that_ignore_sigterm() {
        let mut process =
            ProviderProcess::spawn(&sh("trap '' TERM; (sleep 600) & echo ready; sleep 600"))
                .unwrap();
        let pid = i64::from(process.pid().unwrap());
        let mut line = String::new();
        process
            .take_stdout()
            .unwrap()
            .read_line(&mut line)
            .await
            .unwrap();
        assert!(process_group_alive(pid));
        let exit = process.terminate(Duration::from_millis(100)).await;
        assert_eq!(exit.signal.as_deref(), Some("SIGKILL"));
        for _ in 0..50 {
            if !process_group_alive(pid) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!process_group_alive(pid));
    }

    #[tokio::test]
    async fn missing_executable_is_not_found() {
        let error = ProviderProcess::spawn(&ProcessSpec {
            executable: "/nonexistent/t3rs-provider".into(),
            args: vec![],
            cwd: None,
            env: EnvMap::new(),
        })
        .err()
        .unwrap();
        assert!(error.is_not_found());
        assert_eq!(
            error.to_string(),
            "Could not start /nonexistent/t3rs-provider."
        );
    }

    #[tokio::test]
    async fn stderr_tail_is_bounded() {
        let process = ProviderProcess::spawn(&sh(
            "i=0; while [ $i -lt 3000 ]; do echo 0123456789012345678901234567890123456789 >&2; i=$((i+1)); done",
        ))
        .unwrap();
        process.wait().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(process.stderr_tail().len() <= STDERR_TAIL_BYTES);
        assert!(process.stderr_tail().len() > STDERR_TAIL_BYTES / 2);
    }
}
