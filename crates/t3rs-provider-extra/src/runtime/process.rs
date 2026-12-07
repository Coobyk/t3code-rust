//! Provider child processes speaking line-delimited JSON over stdio.
//!
//! The child gets its own process group so teardown reaches helpers it
//! spawned. Stdin stays open for the child's whole life: several CLIs treat
//! stdin EOF as "quit without cleanup".

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

use super::jsonl::JsonlFramer;

const TERMINATION_GRACE: Duration = Duration::from_secs(1);
const TERMINATION_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long stdout closure waits for the exit status before reporting without one.
const EXIT_DIAGNOSIS_WAIT: Duration = Duration::from_millis(250);
const STDERR_TAIL_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Default)]
pub struct SpawnSpec {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    /// The complete environment; the parent's is not inherited.
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Inbound {
    Line(String),
    /// A record crossed the size cap and was discarded.
    Dropped(usize),
    /// Stdout closed. `exit` is set when the process was seen to exit.
    Closed {
        exit: Option<ExitInfo>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("failed to spawn {command}: {source}")]
    Spawn {
        command: String,
        source: std::io::Error,
    },
    #[error("provider process stdin is closed")]
    StdinClosed,
}

/// Handle to a running provider process.
#[derive(Debug)]
pub struct ChildProcess {
    pid: Option<u32>,
    outgoing: mpsc::UnboundedSender<Vec<u8>>,
    exit: watch::Receiver<Option<ExitInfo>>,
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
    terminated: AtomicBool,
}

pub fn spawn(
    spec: &SpawnSpec,
    max_record_bytes: usize,
) -> Result<(ChildProcess, mpsc::UnboundedReceiver<Inbound>), ProcessError> {
    let mut command = Command::new(&spec.command);
    command
        .args(&spec.args)
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().map_err(|source| ProcessError::Spawn {
        command: spec.command.clone(),
        source,
    })?;
    let pid = child.id();
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");

    let (exit_tx, exit_rx) = watch::channel(None);
    let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
    let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));

    // Watch exit before reading stdout so an immediate crash is available for diagnosis.
    tokio::spawn(async move {
        let status = child.wait().await.ok();
        let info = status.map(|status| ExitInfo {
            code: status.code(),
            signal: exit_signal(&status),
        });
        let _ = exit_tx.send(Some(info.unwrap_or(ExitInfo {
            code: None,
            signal: None,
        })));
    });

    let mut exit_for_reader = exit_rx.clone();
    tokio::spawn(async move {
        let mut framer = JsonlFramer::new(max_record_bytes);
        let mut buffer = vec![0u8; 64 * 1024];
        let forward = |framed: super::jsonl::Framed| {
            for length in framed.dropped_lengths {
                tracing::warn!(
                    record_length = length,
                    "dropping oversized provider stdout record"
                );
                let _ = inbound_tx.send(Inbound::Dropped(length));
            }
            for line in framed.lines {
                let _ = inbound_tx.send(Inbound::Line(line));
            }
        };
        loop {
            match stdout.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => forward(framer.push(&buffer[..read])),
            }
        }
        forward(framer.finish());
        let exit = if exit_for_reader.borrow().is_some() {
            *exit_for_reader.borrow()
        } else {
            tokio::time::timeout(
                EXIT_DIAGNOSIS_WAIT,
                exit_for_reader.wait_for(Option::is_some),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|value| *value)
        };
        let _ = inbound_tx.send(Inbound::Closed { exit });
    });

    let tail = Arc::clone(&stderr_tail);
    tokio::spawn(async move {
        let mut buffer = vec![0u8; 8 * 1024];
        loop {
            match stderr.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    // Length only: stderr may contain credentials or prompts.
                    tracing::debug!(stderr_length = read, "provider stderr");
                    let mut tail = tail.lock().expect("stderr tail lock");
                    tail.extend(&buffer[..read]);
                    while tail.len() > STDERR_TAIL_BYTES {
                        tail.pop_front();
                    }
                }
            }
        }
    });

    tokio::spawn(async move {
        while let Some(bytes) = outgoing_rx.recv().await {
            if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        // Keep stdin open until the handle is dropped or the write side breaks.
    });

    Ok((
        ChildProcess {
            pid,
            outgoing: outgoing_tx,
            exit: exit_rx,
            stderr_tail,
            terminated: AtomicBool::new(false),
        },
        inbound_rx,
    ))
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

impl ChildProcess {
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Queues one record followed by LF.
    pub fn send_line(&self, line: &str) -> Result<(), ProcessError> {
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        self.outgoing
            .send(bytes)
            .map_err(|_| ProcessError::StdinClosed)
    }

    pub fn exit_info(&self) -> Option<ExitInfo> {
        *self.exit.borrow()
    }

    pub fn has_exited(&self) -> bool {
        self.exit.borrow().is_some()
    }

    pub async fn wait_exit(&self) -> ExitInfo {
        let mut exit = self.exit.clone();
        let result = match exit.wait_for(Option::is_some).await {
            Ok(value) => *value,
            Err(_) => None,
        };
        result.unwrap_or(ExitInfo {
            code: None,
            signal: None,
        })
    }

    /// The last few KiB of stderr, for recognising exit guidance only. Never shown to a client.
    pub fn stderr_tail(&self) -> String {
        let tail = self.stderr_tail.lock().expect("stderr tail lock");
        String::from_utf8_lossy(&tail.iter().copied().collect::<Vec<u8>>()).into_owned()
    }

    /// SIGTERM to the process group, then SIGKILL after the grace period.
    ///
    /// Exit is rechecked before each signal: once the child is gone its pid
    /// can be recycled, and escalating blindly could kill an unrelated process.
    pub async fn terminate(&self) {
        if self.terminated.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(pid) = self.pid else { return };
        if self.has_exited() && group_gone(pid) {
            return;
        }
        if !signal_group(pid, Signal::Term) {
            return;
        }
        let deadline = tokio::time::Instant::now() + TERMINATION_GRACE;
        while tokio::time::Instant::now() < deadline {
            if group_gone(pid) {
                return;
            }
            tokio::time::sleep(TERMINATION_POLL_INTERVAL).await;
        }
        if self.has_exited() && group_gone(pid) {
            return;
        }
        signal_group(pid, Signal::Kill);
    }
}

#[derive(Clone, Copy)]
enum Signal {
    Term,
    Kill,
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: Signal) -> bool {
    let signal = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: `killpg` only sends a signal; the group id is the child we spawned as group leader.
    unsafe { libc::killpg(pid as libc::pid_t, signal) == 0 }
}

/// EPERM means a group member is still alive, so only ESRCH counts as gone.
#[cfg(unix)]
fn group_gone(pid: u32) -> bool {
    // SAFETY: signal 0 performs the existence check without delivering anything.
    let result = unsafe { libc::killpg(pid as libc::pid_t, 0) };
    result != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn signal_group(pid: u32, _signal: Signal) -> bool {
    // `taskkill /T` reaps the tree; a plain kill leaves helper children and pipes alive.
    std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(not(unix))]
fn group_gone(_pid: u32) -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> SpawnSpec {
        SpawnSpec {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
        }
    }

    #[tokio::test]
    async fn echoes_lines_and_reports_exit_code_on_close() {
        let (child, mut inbound) =
            spawn(&sh("read line; echo \"got:$line\"; exit 3"), 1024).unwrap();
        child.send_line("hello").unwrap();
        assert_eq!(
            inbound.recv().await,
            Some(Inbound::Line("got:hello".into()))
        );
        assert_eq!(
            inbound.recv().await,
            Some(Inbound::Closed {
                exit: Some(ExitInfo {
                    code: Some(3),
                    signal: None
                })
            })
        );
        assert_eq!(child.wait_exit().await.code, Some(3));
    }

    #[tokio::test]
    async fn terminate_reaches_the_whole_process_group() {
        let (child, mut inbound) = spawn(&sh("sleep 600 & echo ready; wait"), 1024).unwrap();
        assert_eq!(inbound.recv().await, Some(Inbound::Line("ready".into())));
        child.terminate().await;
        let exit = child.wait_exit().await;
        assert_eq!(exit.signal, Some(libc::SIGTERM));
        let pid = child.pid().unwrap();
        for _ in 0..100 {
            if group_gone(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("process group survived terminate");
    }

    #[tokio::test]
    async fn spawn_failure_is_reported() {
        let spec = SpawnSpec {
            command: "/nonexistent/provider-binary".into(),
            ..Default::default()
        };
        assert!(matches!(spawn(&spec, 16), Err(ProcessError::Spawn { .. })));
    }
}
