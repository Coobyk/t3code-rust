//! Newline-delimited JSON-RPC 2.0, the framing ACP agents and the Codex app-server use
//! over stdio. One peer serves both directions: it sends requests and notifications and
//! hands the other side's to the owner.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};

use crate::cause::ErrorCause;
use crate::protocol_logging::structural_protocol_method;

pub const JSONRPC_PARSE_ERROR: i64 = -32700;
pub const JSONRPC_INVALID_REQUEST: i64 = -32600;
pub const JSONRPC_METHOD_NOT_FOUND: i64 = -32601;
pub const JSONRPC_INVALID_PARAMS: i64 = -32602;
pub const JSONRPC_INTERNAL_ERROR: i64 = -32603;

#[derive(Debug, Clone)]
pub struct JsonRpcOptions {
    /// A longer line ends the connection: the stream cannot be resynchronised safely.
    pub max_line_bytes: usize,
    /// Messages from the other side waiting for the owner. Reading pauses when full, so a
    /// slow consumer applies backpressure instead of growing memory.
    pub incoming_capacity: usize,
}

impl Default for JsonRpcOptions {
    fn default() -> Self {
        Self {
            max_line_bytes: 64 * 1024 * 1024,
            incoming_capacity: 1024,
        }
    }
}

/// The error member of a JSON-RPC response.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcErrorObject {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcErrorObject {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(
            JSONRPC_METHOD_NOT_FOUND,
            format!("Method not found: {}", structural_protocol_method(method)),
        )
    }
}

/// Why the connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    /// The other side closed its output.
    Eof,
    /// [`JsonRpcPeer::close`] was called.
    Local,
    Io(String),
    LineTooLong,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum JsonRpcError {
    #[error("{method} failed with code {}.", .error.code)]
    Rpc {
        method: String,
        error: RpcErrorObject,
    },
    #[error("{method} got no answer within {} ms.", .timeout.as_millis())]
    Timeout { method: String, timeout: Duration },
    #[error("The connection closed before {method} was answered.")]
    Closed { method: String, reason: CloseReason },
}

impl JsonRpcError {
    /// A structural cause under `tag`. Carries the method and code, plus the other side's
    /// message as `message` for the classifier's fixed-shape matches; it is never shown raw.
    pub fn to_cause(&self, tag: &str) -> ErrorCause {
        match self {
            Self::Rpc { method, error } => ErrorCause::tagged(tag)
                .with_field("method", method.clone())
                .with_field("code", error.code)
                .with_message(error.message.clone()),
            Self::Timeout { method, .. } => ErrorCause::tagged(tag)
                .with_field("method", method.clone())
                .with_field("timedOut", true),
            Self::Closed { method, .. } => ErrorCause::tagged(tag)
                .with_field("method", method.clone())
                .with_field("closed", true),
        }
    }
}

/// A message the other side started.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    /// Must be answered with [`JsonRpcPeer::respond`] using the same `id`.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, RpcErrorObject>>>;

struct Inner {
    next_id: AtomicU64,
    pending: Mutex<Pending>,
    outgoing: mpsc::UnboundedSender<String>,
    closed: watch::Sender<Option<CloseReason>>,
}

impl Inner {
    fn close(&self, reason: CloseReason) {
        self.closed.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(reason);
            true
        });
        // Dropping the senders fails every waiting request.
        self.pending.lock().expect("pending lock").clear();
    }

    fn close_reason(&self) -> Option<CloseReason> {
        self.closed.borrow().clone()
    }

    fn send(&self, message: &Value) -> bool {
        self.close_reason().is_none() && self.outgoing.send(message.to_string()).is_ok()
    }
}

/// Removes the pending entry when a request is dropped or times out, so a late response
/// is ignored and the map cannot grow.
struct PendingGuard<'a> {
    inner: &'a Inner,
    id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.inner
            .pending
            .lock()
            .expect("pending lock")
            .remove(&self.id);
    }
}

#[derive(Clone)]
pub struct JsonRpcPeer {
    inner: Arc<Inner>,
}

impl JsonRpcPeer {
    /// Starts the read and write loops. The receiver yields the other side's requests and
    /// notifications in order and ends when the connection closes.
    pub fn connect<R, W>(
        reader: R,
        writer: W,
        options: JsonRpcOptions,
    ) -> (Self, mpsc::Receiver<Incoming>)
    where
        R: AsyncBufRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing, outgoing_receiver) = mpsc::unbounded_channel();
        let (incoming_sender, incoming) = mpsc::channel(options.incoming_capacity.max(1));
        let (closed, _) = watch::channel(None);
        let inner = Arc::new(Inner {
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            outgoing,
            closed,
        });
        tokio::spawn(write_loop(Arc::clone(&inner), writer, outgoing_receiver));
        tokio::spawn(read_loop(
            Arc::clone(&inner),
            reader,
            incoming_sender,
            options.max_line_bytes,
        ));
        (Self { inner }, incoming)
    }

    /// Sends a request and waits for its response. `None` waits until the connection closes.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, JsonRpcError> {
        let closed = |inner: &Inner| JsonRpcError::Closed {
            method: method.to_owned(),
            reason: inner.close_reason().unwrap_or(CloseReason::Local),
        };
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        self.inner
            .pending
            .lock()
            .expect("pending lock")
            .insert(id, sender);
        let _guard = PendingGuard {
            inner: &self.inner,
            id,
        };
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if !self.inner.send(&message) {
            return Err(closed(&self.inner));
        }
        let response = match timeout {
            Some(limit) => match tokio::time::timeout(limit, receiver).await {
                Ok(response) => response,
                Err(_) => {
                    return Err(JsonRpcError::Timeout {
                        method: method.to_owned(),
                        timeout: limit,
                    })
                }
            },
            None => receiver.await,
        };
        match response {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(JsonRpcError::Rpc {
                method: method.to_owned(),
                error,
            }),
            Err(_) => Err(closed(&self.inner)),
        }
    }

    /// Sends a notification. False when the connection is closed.
    pub fn notify(&self, method: &str, params: Value) -> bool {
        self.inner
            .send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    /// Answers a request from the other side. False when the connection is closed.
    pub fn respond(&self, id: Value, result: Result<Value, RpcErrorObject>) -> bool {
        let message = match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => {
                let mut body = json!({ "code": error.code, "message": error.message });
                if let Some(data) = error.data {
                    body["data"] = data;
                }
                json!({ "jsonrpc": "2.0", "id": id, "error": body })
            }
        };
        self.inner.send(&message)
    }

    /// Closes the connection and fails every waiting request.
    pub fn close(&self) {
        self.inner.close(CloseReason::Local);
    }

    pub fn close_reason(&self) -> Option<CloseReason> {
        self.inner.close_reason()
    }

    /// Completes once the connection has closed.
    pub async fn closed(&self) -> CloseReason {
        let mut closed = self.inner.closed.subscribe();
        loop {
            if let Some(reason) = closed.borrow_and_update().clone() {
                return reason;
            }
            if closed.changed().await.is_err() {
                return CloseReason::Local;
            }
        }
    }

    pub fn pending_requests(&self) -> usize {
        self.inner.pending.lock().expect("pending lock").len()
    }
}

async fn write_loop<W: AsyncWrite + Unpin>(
    inner: Arc<Inner>,
    mut writer: W,
    mut outgoing: mpsc::UnboundedReceiver<String>,
) {
    let mut closed = inner.closed.subscribe();
    loop {
        let line = tokio::select! {
            line = outgoing.recv() => line,
            _ = closed.wait_for(Option::is_some) => None,
        };
        let Some(mut line) = line else {
            break;
        };
        line.push('\n');
        let written = async {
            writer.write_all(line.as_bytes()).await?;
            writer.flush().await
        };
        if let Err(error) = written.await {
            inner.close(CloseReason::Io(error.kind().to_string()));
            break;
        }
    }
    let _ = writer.shutdown().await;
}

enum Line {
    Text(Vec<u8>),
    Eof,
    TooLong,
}

async fn read_line<R: AsyncBufRead + Unpin>(reader: &mut R, max: usize) -> std::io::Result<Line> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if line.is_empty() {
                Line::Eof
            } else {
                Line::Text(line)
            });
        }
        let (chunk, done) = match available.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&available[..end], true),
            None => (available, false),
        };
        if line.len() + chunk.len() > max {
            return Ok(Line::TooLong);
        }
        line.extend_from_slice(chunk);
        let consumed = chunk.len() + usize::from(done);
        reader.consume(consumed);
        if done {
            return Ok(Line::Text(line));
        }
    }
}

fn response_id(id: &Value) -> Option<u64> {
    id.as_u64()
        .or_else(|| id.as_str().and_then(|text| text.parse().ok()))
}

async fn read_loop<R: AsyncBufRead + Unpin>(
    inner: Arc<Inner>,
    mut reader: R,
    incoming: mpsc::Sender<Incoming>,
    max_line_bytes: usize,
) {
    let mut closed = inner.closed.subscribe();
    loop {
        let line = tokio::select! {
            line = read_line(&mut reader, max_line_bytes) => line,
            _ = closed.wait_for(Option::is_some) => return,
        };
        let line = match line {
            Ok(Line::Text(line)) => line,
            Ok(Line::Eof) => return inner.close(CloseReason::Eof),
            Ok(Line::TooLong) => return inner.close(CloseReason::LineTooLong),
            Err(error) => return inner.close(CloseReason::Io(error.kind().to_string())),
        };
        // CLIs print stray text on stdout; a line that is not a JSON object is not protocol.
        let Ok(Value::Object(mut message)) = serde_json::from_slice::<Value>(&line) else {
            if !line.iter().all(u8::is_ascii_whitespace) {
                tracing::debug!(byte_length = line.len(), "ignored non-JSON-RPC line");
            }
            continue;
        };
        let id = message.remove("id").filter(|id| !id.is_null());
        let method = match message.remove("method") {
            Some(Value::String(method)) => Some(method),
            _ => None,
        };
        let event = match (method, id) {
            (Some(method), id) => {
                let params = message.remove("params").unwrap_or(Value::Null);
                match id {
                    Some(id) => Incoming::Request { id, method, params },
                    None => Incoming::Notification { method, params },
                }
            }
            (None, Some(id)) => {
                let waiter = response_id(&id)
                    .and_then(|id| inner.pending.lock().expect("pending lock").remove(&id));
                if let Some(waiter) = waiter {
                    let result = match message.remove("error") {
                        Some(Value::Object(error)) => Err(RpcErrorObject {
                            code: error
                                .get("code")
                                .and_then(Value::as_i64)
                                .unwrap_or(JSONRPC_INTERNAL_ERROR),
                            message: error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            data: error.get("data").cloned(),
                        }),
                        _ => Ok(message.remove("result").unwrap_or(Value::Null)),
                    };
                    let _ = waiter.send(result);
                }
                continue;
            }
            (None, None) => continue,
        };
        let delivered = tokio::select! {
            sent = incoming.send(event) => sent.is_ok(),
            _ = closed.wait_for(Option::is_some) => return,
        };
        if !delivered {
            // The owner stopped listening; nothing can answer requests any more.
            return inner.close(CloseReason::Local);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, split, BufReader};

    fn pair() -> (
        (JsonRpcPeer, mpsc::Receiver<Incoming>),
        (JsonRpcPeer, mpsc::Receiver<Incoming>),
    ) {
        let (left, right) = duplex(4096);
        let (left_read, left_write) = split(left);
        let (right_read, right_write) = split(right);
        (
            JsonRpcPeer::connect(
                BufReader::new(left_read),
                left_write,
                JsonRpcOptions::default(),
            ),
            JsonRpcPeer::connect(
                BufReader::new(right_read),
                right_write,
                JsonRpcOptions::default(),
            ),
        )
    }

    #[tokio::test]
    async fn requests_notifications_and_errors_round_trip() {
        let ((client, mut client_incoming), (server, mut server_incoming)) = pair();
        let serving = tokio::spawn(async move {
            while let Some(message) = server_incoming.recv().await {
                match message {
                    Incoming::Request { id, method, params } => {
                        let result = match method.as_str() {
                            "initialize" => Ok(json!({ "echo": params })),
                            other => Err(RpcErrorObject::method_not_found(other)),
                        };
                        server.notify("session/update", json!({ "seq": 1 }));
                        server.respond(id, result);
                    }
                    Incoming::Notification { method, .. } => assert_eq!(method, "initialized"),
                }
            }
        });
        let result = client
            .request("initialize", json!({ "protocolVersion": 2 }), None)
            .await
            .unwrap();
        assert_eq!(result, json!({ "echo": { "protocolVersion": 2 } }));
        assert_eq!(
            client_incoming.recv().await,
            Some(Incoming::Notification {
                method: "session/update".into(),
                params: json!({ "seq": 1 }),
            })
        );
        assert!(client.notify("initialized", Value::Null));
        let error = client
            .request("secret method", Value::Null, None)
            .await
            .unwrap_err();
        match &error {
            JsonRpcError::Rpc { error, .. } => {
                assert_eq!(error.code, JSONRPC_METHOD_NOT_FOUND);
                assert_eq!(error.message, "Method not found: unknown");
            }
            other => panic!("unexpected {other:?}"),
        }
        let cause = error.to_cause("AcpRequestError");
        assert_eq!(cause.field("code").and_then(Value::as_i64), Some(-32601));
        assert_eq!(client.pending_requests(), 0);
        client.close();
        serving.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_forgets_the_request_and_ignores_a_late_answer() {
        let ((client, _client_incoming), (server, mut server_incoming)) = pair();
        let error = client
            .request("turn/start", Value::Null, Some(Duration::from_secs(120)))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "turn/start got no answer within 120000 ms."
        );
        assert_eq!(client.pending_requests(), 0);
        let Some(Incoming::Request { id, .. }) = server_incoming.recv().await else {
            panic!("expected the request");
        };
        server.respond(id, Ok(Value::Null));
        let answer = client
            .request("ping", Value::Null, Some(Duration::from_secs(1)))
            .await;
        assert!(matches!(answer, Err(JsonRpcError::Timeout { .. })));
    }

    #[tokio::test]
    async fn close_fails_waiting_requests() {
        let ((client, _client_incoming), (server, mut server_incoming)) = pair();
        let waiting = {
            let client = client.clone();
            tokio::spawn(async move { client.request("session/prompt", Value::Null, None).await })
        };
        assert!(server_incoming.recv().await.is_some());
        drop(server_incoming);
        server.close();
        let error = waiting.await.unwrap().unwrap_err();
        assert_eq!(
            error,
            JsonRpcError::Closed {
                method: "session/prompt".into(),
                reason: CloseReason::Eof,
            }
        );
        assert_eq!(client.closed().await, CloseReason::Eof);
        assert!(!client.notify("late", Value::Null));
    }

    #[tokio::test]
    async fn skips_noise_and_ends_on_an_oversized_line() {
        let (mut raw, peer_side) = duplex(4096);
        let (read, write) = split(peer_side);
        let (peer, mut incoming) = JsonRpcPeer::connect(
            BufReader::new(read),
            write,
            JsonRpcOptions {
                max_line_bytes: 64,
                incoming_capacity: 4,
            },
        );
        raw.write_all(
            b"Welcome to the CLI!\n\n[1,2]\n{\"jsonrpc\":\"2.0\",\"method\":\"ready\"}\n",
        )
        .await
        .unwrap();
        assert_eq!(
            incoming.recv().await,
            Some(Incoming::Notification {
                method: "ready".into(),
                params: Value::Null,
            })
        );
        raw.write_all(&[b'x'; 200]).await.unwrap();
        assert_eq!(peer.closed().await, CloseReason::LineTooLong);
        assert_eq!(incoming.recv().await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn speaks_to_a_real_subprocess() {
        use crate::env::EnvMap;
        use crate::process::{ProcessSpec, ProviderProcess};

        // A tiny agent: answers request 1, then exits.
        let script = r#"read line; echo '{"jsonrpc":"2.0","method":"log","params":{"line":"started"}}'; echo '{"jsonrpc":"2.0","id":1,"result":{"ok":true}}'"#;
        let mut process = ProviderProcess::spawn(&ProcessSpec {
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: None,
            env: EnvMap::from([("PATH".to_owned(), "/usr/bin:/bin".to_owned())]),
        })
        .unwrap();
        let (peer, mut incoming) = JsonRpcPeer::connect(
            process.take_stdout().unwrap(),
            process.take_stdin().unwrap(),
            JsonRpcOptions::default(),
        );
        let result = peer
            .request("initialize", json!({}), Some(Duration::from_secs(10)))
            .await
            .unwrap();
        assert_eq!(result, json!({ "ok": true }));
        assert!(matches!(
            incoming.recv().await,
            Some(Incoming::Notification { .. })
        ));
        assert_eq!(peer.closed().await, CloseReason::Eof);
        assert!(process.wait().await.success());
    }
}
