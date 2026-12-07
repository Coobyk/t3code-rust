//! A scripted Claude Code stand-in for deterministic tests of everything above the transport.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::transport::{ProcessExit, SpawnSpec, Spawner, Transport, TransportError};

/// The test's end of one fake CLI.
pub struct FakeCli {
    pub spec: SpawnSpec,
    /// Frames the adapter wrote to stdin.
    pub stdin: mpsc::UnboundedReceiver<Value>,
    stdout: Option<mpsc::UnboundedSender<String>>,
    state: Arc<Mutex<FakeState>>,
}

#[derive(Default)]
struct FakeState {
    stderr: String,
    exit: Option<ProcessExit>,
    shut_down: bool,
}

impl FakeCli {
    /// Writes one frame to the fake stdout.
    pub fn emit(&self, frame: Value) {
        if let Some(stdout) = &self.stdout {
            let _ = stdout.send(frame.to_string());
        }
    }

    pub fn emit_raw(&self, line: &str) {
        if let Some(stdout) = &self.stdout {
            let _ = stdout.send(line.to_owned());
        }
    }

    /// The next stdin frame, failing the test if none arrives.
    pub async fn next(&mut self) -> Value {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.stdin.recv())
            .await
            .expect("the adapter wrote nothing")
            .expect("stdin closed")
    }

    /// Reads the next control request and returns `(request_id, body)`.
    pub async fn next_control(&mut self) -> (String, Value) {
        let frame = self.next().await;
        assert_eq!(
            frame["type"], "control_request",
            "expected a control request, got {frame}"
        );
        (
            frame["request_id"].as_str().unwrap().to_owned(),
            frame["request"].clone(),
        )
    }

    pub fn respond(&self, request_id: &str, response: Value) {
        self.emit(json!({"type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": response}}));
    }

    pub fn respond_error(&self, request_id: &str, error: &str) {
        self.emit(json!({"type": "control_response",
            "response": {"subtype": "error", "request_id": request_id, "error": error}}));
    }

    /// Answers `initialize`, and returns its body.
    pub async fn initialize(&mut self) -> Value {
        let (id, request) = self.next_control().await;
        assert_eq!(request["subtype"], "initialize");
        self.respond(&id, json!({"commands": [], "models": []}));
        request
    }

    /// Ends stdout as an exiting process would.
    pub fn exit(&mut self, exit: ProcessExit, stderr: &str) {
        let mut state = self.state.lock().unwrap();
        state.exit = Some(exit);
        state.stderr = stderr.to_owned();
        drop(state);
        self.stdout = None;
    }

    pub fn was_shut_down(&self) -> bool {
        self.state.lock().unwrap().shut_down
    }
}

struct FakeTransport {
    stdin: mpsc::UnboundedSender<Value>,
    stdout: mpsc::UnboundedReceiver<String>,
    state: Arc<Mutex<FakeState>>,
    input_closed: bool,
    discarded: bool,
}

#[async_trait]
impl Transport for FakeTransport {
    async fn send(&mut self, line: &str) -> Result<(), TransportError> {
        if self.input_closed {
            return Err(TransportError::Closed);
        }
        let frame =
            serde_json::from_str(line).map_err(|_| TransportError::Io("bad frame".into()))?;
        self.stdin.send(frame).map_err(|_| TransportError::Closed)
    }

    async fn recv(&mut self) -> Result<Option<String>, TransportError> {
        Ok(self.stdout.recv().await)
    }

    async fn close_input(&mut self) {
        self.input_closed = true;
    }

    async fn shutdown(&mut self) -> ProcessExit {
        self.input_closed = true;
        let mut state = self.state.lock().unwrap();
        state.shut_down = true;
        state.exit.clone().unwrap_or(ProcessExit::Code(0))
    }

    fn stderr_tail(&self) -> String {
        if self.discarded {
            String::new()
        } else {
            self.state.lock().unwrap().stderr.clone()
        }
    }

    fn discard_stderr(&mut self) {
        self.discarded = true;
    }
}

/// Hands each spawn to the test through a channel.
pub struct FakeSpawner {
    spawned: mpsc::UnboundedSender<FakeCli>,
    failures: Mutex<VecDeque<TransportError>>,
}

impl FakeSpawner {
    pub fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<FakeCli>) {
        let (spawned, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                spawned,
                failures: Mutex::default(),
            }),
            receiver,
        )
    }

    /// Makes the next spawn fail.
    pub fn fail_next(&self, error: TransportError) {
        self.failures.lock().unwrap().push_back(error);
    }
}

#[async_trait]
impl Spawner for FakeSpawner {
    async fn spawn(&self, spec: SpawnSpec) -> Result<Box<dyn Transport>, TransportError> {
        if let Some(error) = self.failures.lock().unwrap().pop_front() {
            return Err(error);
        }
        let (stdin_tx, stdin) = mpsc::unbounded_channel();
        let (stdout_tx, stdout) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let cli = FakeCli {
            spec,
            stdin,
            stdout: Some(stdout_tx),
            state: Arc::clone(&state),
        };
        self.spawned
            .send(cli)
            .map_err(|_| TransportError::Spawn("test ended".into()))?;
        Ok(Box::new(FakeTransport {
            stdin: stdin_tx,
            stdout,
            state,
            input_closed: false,
            discarded: false,
        }))
    }
}
