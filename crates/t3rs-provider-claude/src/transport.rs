//! The byte channel to one Claude Code process, and the real subprocess behind it.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;

use crate::protocol::{DecodeError, LineBuffer};

/// Matches the stderr tail the SDK keeps for a CLI it spawns itself.
pub const STDERR_TAIL_LENGTH: usize = 2_048;
/// The process group is killed on exit, so its stderr closes promptly.
pub const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a closed CLI gets to exit by itself before its group is killed.
pub const CLOSE_GRACE: Duration = Duration::from_secs(5);
/// Names one CLI in the environment of every process it starts, so a detached job is found by it.
pub const CLI_MARKER_ENV: &str = "T3CODE_CLAUDE_CLI";

/// How the process ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessExit {
    Code(i32),
    Signal(i32),
    /// The exit status could not be read.
    Unknown,
}

impl ProcessExit {
    pub fn is_success(&self) -> bool {
        *self == Self::Code(0)
    }

    /// The status sentence and failure code for an exit that ended a query.
    pub fn describe(&self) -> Option<(String, &'static str)> {
        match self {
            Self::Code(0) | Self::Unknown => None,
            Self::Code(code) => Some((
                format!("Claude Code process exited with code {code}"),
                "process_exited_nonzero",
            )),
            Self::Signal(signal) => Some((
                format!("Claude Code process terminated by signal {signal}"),
                "process_killed_by_signal",
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    Spawn(String),
    Closed,
    Io(String),
    Frame(DecodeError),
}

/// What to launch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SpawnSpec {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    /// The whole environment; `None` inherits the server's.
    pub env: Option<BTreeMap<String, String>>,
}

/// One live channel: lines in, lines out, and the process's fate.
#[async_trait]
pub trait Transport: Send {
    /// Writes one already-terminated line to stdin.
    async fn send(&mut self, line: &str) -> Result<(), TransportError>;
    /// The next stdout line; `Ok(None)` once stdout has closed.
    async fn recv(&mut self) -> Result<Option<String>, TransportError>;
    /// Closes stdin, which ends the CLI's input stream.
    async fn close_input(&mut self);
    /// Stops the process and everything in its group, then reports how it ended.
    async fn shutdown(&mut self) -> ProcessExit;
    /// The last stderr the process wrote, for curated start-up diagnosis only.
    fn stderr_tail(&self) -> String;
    /// Drops stderr collected so far and stops collecting: once the CLI has answered, its
    /// stderr can hold private text and is never used.
    fn discard_stderr(&mut self);
}

/// Starts transports. The session runtime depends on this, so tests supply scripted ones.
#[async_trait]
pub trait Spawner: Send + Sync {
    async fn spawn(&self, spec: SpawnSpec) -> Result<Box<dyn Transport>, TransportError>;
}

#[derive(Debug, Default)]
struct StderrTail {
    text: String,
    discarded: bool,
}

impl StderrTail {
    fn append(&mut self, chunk: &str) {
        if self.discarded {
            return;
        }
        self.text.push_str(chunk);
        if self.text.len() > STDERR_TAIL_LENGTH {
            let mut start = self.text.len() - STDERR_TAIL_LENGTH;
            while !self.text.is_char_boundary(start) {
                start += 1;
            }
            self.text.drain(..start);
        }
    }
}

/// A Claude Code CLI running as the leader of its own process group.
pub struct ProcessTransport {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
    buffer: LineBuffer,
    ready: std::collections::VecDeque<String>,
    stdout_closed: bool,
    stderr: Arc<Mutex<StderrTail>>,
    stderr_closed: watch::Receiver<bool>,
    pid: Option<u32>,
    marker: String,
    close_grace: Duration,
}

impl ProcessTransport {
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// The `NAME=value` this CLI's descendants carry in their environment.
    pub fn marker(&self) -> &str {
        &self.marker
    }

    /// Signals the CLI's whole group, which holds its MCP servers and shell jobs. Only a group
    /// this transport created at spawn is ever signalled.
    #[cfg(unix)]
    fn signal_group(&self, signal: i32) {
        if let Some(pid) = self
            .pid
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 1)
        {
            // SAFETY: kill(2) with a negative pid signals a process group and has no memory
            // effects; the group id is the pid of the child this transport spawned as a leader.
            unsafe {
                kill(-pid, signal);
            }
        }
    }

    #[cfg(not(unix))]
    fn signal_group(&self, _signal: i32) {}

    async fn wait(&mut self) -> ProcessExit {
        match self.child.wait().await {
            Ok(status) => exit_of(status),
            Err(_) => ProcessExit::Unknown,
        }
    }
}

#[cfg(unix)]
extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

#[cfg(unix)]
const SIGTERM: i32 = 15;
#[cfg(unix)]
const SIGKILL: i32 = 9;
#[cfg(not(unix))]
const SIGTERM: i32 = 15;
#[cfg(not(unix))]
const SIGKILL: i32 = 9;

fn exit_of(status: std::process::ExitStatus) -> ProcessExit {
    if let Some(code) = status.code() {
        return ProcessExit::Code(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return ProcessExit::Signal(signal);
        }
    }
    ProcessExit::Unknown
}

#[async_trait]
impl Transport for ProcessTransport {
    async fn send(&mut self, line: &str) -> Result<(), TransportError> {
        let stdin = self.stdin.as_mut().ok_or(TransportError::Closed)?;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| TransportError::Io(error.kind().to_string()))?;
        stdin
            .flush()
            .await
            .map_err(|error| TransportError::Io(error.kind().to_string()))
    }

    async fn recv(&mut self) -> Result<Option<String>, TransportError> {
        let mut chunk = vec![0_u8; 64 * 1024];
        loop {
            if let Some(line) = self.ready.pop_front() {
                return Ok(Some(line));
            }
            if self.stdout_closed {
                return Ok(None);
            }
            let read = self
                .stdout
                .read(&mut chunk)
                .await
                .map_err(|error| TransportError::Io(error.kind().to_string()))?;
            if read == 0 {
                self.stdout_closed = true;
                self.ready.extend(self.buffer.finish());
                continue;
            }
            self.ready.extend(
                self.buffer
                    .push(&chunk[..read])
                    .map_err(TransportError::Frame)?,
            );
        }
    }

    async fn close_input(&mut self) {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.shutdown().await;
        }
    }

    async fn shutdown(&mut self) -> ProcessExit {
        self.close_input().await;
        let exit = match tokio::time::timeout(self.close_grace, self.wait()).await {
            Ok(exit) => exit,
            Err(_) => {
                self.signal_group(SIGTERM);
                match tokio::time::timeout(self.close_grace, self.wait()).await {
                    Ok(exit) => exit,
                    Err(_) => {
                        let _ = self.child.start_kill();
                        self.wait().await
                    }
                }
            }
        };
        // The CLI is gone; whatever it left in its group (MCP servers, shell jobs) goes too.
        self.signal_group(SIGKILL);
        // The exit can be seen before the last stderr the CLI wrote has been read.
        let mut closed = self.stderr_closed.clone();
        let _ = tokio::time::timeout(STDERR_DRAIN_TIMEOUT, closed.wait_for(|done| *done)).await;
        exit
    }

    fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .map(|tail| tail.text.clone())
            .unwrap_or_default()
    }

    fn discard_stderr(&mut self) {
        if let Ok(mut tail) = self.stderr.lock() {
            tail.discarded = true;
            tail.text.clear();
        }
    }
}

impl Drop for ProcessTransport {
    fn drop(&mut self) {
        // A transport dropped without shutdown must not leave the CLI or its group running.
        if matches!(self.child.try_wait(), Ok(None)) {
            self.signal_group(SIGKILL);
            let _ = self.child.start_kill();
        }
    }
}

/// Spawns the real Claude Code CLI.
#[derive(Debug, Clone)]
pub struct ProcessSpawner {
    /// How long a closed CLI gets to exit by itself, and again after SIGTERM.
    pub close_grace: Duration,
}

impl Default for ProcessSpawner {
    fn default() -> Self {
        Self {
            close_grace: CLOSE_GRACE,
        }
    }
}

#[async_trait]
impl Spawner for ProcessSpawner {
    async fn spawn(&self, spec: SpawnSpec) -> Result<Box<dyn Transport>, TransportError> {
        let marker_id = uuid::Uuid::new_v4().to_string();
        let mut command = Command::new(&spec.command);
        command
            .args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        if let Some(env) = &spec.env {
            command.env_clear().envs(env);
        }
        command.env(CLI_MARKER_ENV, &marker_id);
        // Its own group, so stopping it also stops the MCP servers and jobs it started.
        #[cfg(unix)]
        command.process_group(0);
        // The message names only the error kind: the OS text can repeat argv.
        let mut child = command
            .spawn()
            .map_err(|error| TransportError::Spawn(error.kind().to_string()))?;
        let pid = child.id();
        let closed = || TransportError::Spawn("missing stdio pipe".to_owned());
        let stdin = child.stdin.take().ok_or_else(closed)?;
        let stdout = child.stdout.take().ok_or_else(closed)?;
        let mut stderr_pipe = child.stderr.take().ok_or_else(closed)?;
        let stderr = Arc::new(Mutex::new(StderrTail::default()));
        let (closed_tx, stderr_closed) = watch::channel(false);
        let tail = Arc::clone(&stderr);
        tokio::spawn(async move {
            let mut chunk = vec![0_u8; 4096];
            while let Ok(read) = stderr_pipe.read(&mut chunk).await {
                if read == 0 {
                    break;
                }
                if let Ok(mut tail) = tail.lock() {
                    tail.append(&String::from_utf8_lossy(&chunk[..read]));
                }
            }
            let _ = closed_tx.send(true);
        });
        Ok(Box::new(ProcessTransport {
            child,
            stdin: Some(stdin),
            stdout,
            buffer: LineBuffer::default(),
            ready: Default::default(),
            stdout_closed: false,
            stderr,
            stderr_closed,
            pid,
            marker: format!("{CLI_MARKER_ENV}={marker_id}"),
            close_grace: self.close_grace,
        }))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> SpawnSpec {
        SpawnSpec {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn exchanges_lines_with_a_real_process() {
        let mut transport = ProcessSpawner::default()
            .spawn(shell(
                "while IFS= read -r line; do printf 'echo:%s\\n' \"$line\"; done",
            ))
            .await
            .unwrap();
        transport.send("one\n").await.unwrap();
        assert_eq!(transport.recv().await.unwrap().as_deref(), Some("echo:one"));
        transport.send("two\n").await.unwrap();
        assert_eq!(transport.recv().await.unwrap().as_deref(), Some("echo:two"));
        transport.close_input().await;
        assert_eq!(transport.recv().await.unwrap(), None);
        assert_eq!(transport.shutdown().await, ProcessExit::Code(0));
        assert_eq!(transport.send("x\n").await, Err(TransportError::Closed));
    }

    #[tokio::test]
    async fn keeps_a_bounded_stderr_tail_and_the_exit_code() {
        let mut transport = ProcessSpawner::default()
            .spawn(shell("i=0; while [ $i -lt 400 ]; do printf 'padding-%s ' $i >&2; i=$((i+1)); done; echo END >&2; exit 3"))
            .await
            .unwrap();
        assert_eq!(transport.recv().await.unwrap(), None);
        let exit = transport.shutdown().await;
        assert_eq!(exit, ProcessExit::Code(3));
        assert_eq!(exit.describe().unwrap().1, "process_exited_nonzero");
        let tail = transport.stderr_tail();
        assert!(tail.len() <= STDERR_TAIL_LENGTH);
        assert!(tail.trim_end().ends_with("END"));
        transport.discard_stderr();
        assert_eq!(transport.stderr_tail(), "");
    }

    #[tokio::test]
    async fn shutdown_kills_the_whole_process_group() {
        // The child ignores stdin closing and starts a grandchild that would outlive it.
        let mut transport = ProcessSpawner {
            close_grace: Duration::from_millis(100),
        }
        .spawn(shell("trap '' TERM; sleep 300 & echo $!; exec sleep 300"))
        .await
        .unwrap();
        let grandchild: i32 = transport
            .recv()
            .await
            .unwrap()
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let exit = transport.shutdown().await;
        assert_eq!(exit, ProcessExit::Signal(9));
        let mut gone = false;
        for _ in 0..100 {
            let stat =
                std::fs::read_to_string(format!("/proc/{grandchild}/stat")).unwrap_or_default();
            // Gone, or a zombie awaiting its reaper.
            if stat.is_empty()
                || stat
                    .rsplit(')')
                    .next()
                    .is_some_and(|rest| rest.trim_start().starts_with('Z'))
            {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(gone, "the grandchild survived the group kill");
    }

    #[tokio::test]
    async fn spawn_failure_is_reported_without_argv() {
        let error = ProcessSpawner::default()
            .spawn(SpawnSpec {
                command: "/nonexistent/claude-secret".into(),
                ..Default::default()
            })
            .await
            .err()
            .unwrap();
        assert!(matches!(&error, TransportError::Spawn(text) if !text.contains("secret")));
    }
}
