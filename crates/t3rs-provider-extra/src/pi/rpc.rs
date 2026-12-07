//! Pi's `--mode rpc` protocol: LF-delimited JSON records over stdio.
//!
//! Requests carry a generated `id`; a `response` record with a matching id
//! settles the request. Every other record, including responses to commands
//! sent without waiting, is delivered in order on the event queue.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use crate::runtime::process::{ExitInfo, Inbound};
use crate::runtime::transport::{LineTransport, Terminator};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_TOOL_OUTPUT_IMAGES: usize = 8;
const MAX_TOOL_OUTPUT_IMAGE_BASE64_LENGTH: usize = 8 * 1024 * 1024;
/// MCP duplicates images in model content and the tool result; budget both plus bounded overhead.
pub const MAX_PI_RECORD_BYTES: usize =
    2 * MAX_TOOL_OUTPUT_IMAGES * MAX_TOOL_OUTPUT_IMAGE_BASE64_LENGTH + 8 * 1024 * 1024;

pub type Record = Map<String, Value>;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PiRpcError {
    #[error("Pi RPC {operation} failed{}.", detail.as_ref().map(|d| format!(": {d}")).unwrap_or_default())]
    Failed {
        operation: String,
        detail: Option<String>,
        /// Set when the failure is the transport itself going away.
        exit: Option<ExitInfo>,
    },
    #[error("Pi RPC {operation} failed: timed out after {timeout_ms}ms.")]
    Timeout { operation: String, timeout_ms: u64 },
}

impl PiRpcError {
    fn failed(operation: &str, detail: impl Into<Option<String>>) -> Self {
        Self::Failed {
            operation: operation.to_owned(),
            detail: detail.into(),
            exit: None,
        }
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }
}

pub fn field<'a>(input: &'a Value, key: &str) -> Option<&'a Value> {
    input.as_object()?.get(key)
}

pub fn string<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    field(input, key)?.as_str()
}

pub fn number(input: &Value, key: &str) -> Option<f64> {
    field(input, key)?.as_f64().filter(|n| n.is_finite())
}

pub fn non_negative_integer(input: &Value, key: &str) -> Option<u64> {
    number(input, key)
        .filter(|n| *n >= 0.0 && n.fract() == 0.0)
        .map(|n| n as u64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiModelRef {
    pub provider: String,
    pub model_id: String,
}

/// Pi provider names and model ids may both contain "/", so a slug only splits
/// reliably through the `{provider, id}` pairs `get_available_models` reported.
pub fn find_reported_model(slug: &str, reported: &[Value]) -> Option<PiModelRef> {
    reported.iter().find_map(|model| {
        let provider = string(model, "provider")?;
        let model_id = string(model, "id")?;
        (format!("{provider}/{model_id}") == slug).then(|| PiModelRef {
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
        })
    })
}

pub fn resolve_model_slug(slug: &str, reported: &[Value]) -> Option<PiModelRef> {
    if let Some(found) = find_reported_model(slug, reported) {
        return Some(found);
    }
    let (provider, model_id) = slug.split_once('/')?;
    (!provider.is_empty() && !model_id.is_empty()).then(|| PiModelRef {
        provider: provider.to_owned(),
        model_id: model_id.to_owned(),
    })
}

const ERROR_DETAIL_MAX_CHARS: usize = 200;

/// The error payload as bounded text. Diagnostic only: callers must not show it unredacted.
fn summarize_error(error: Option<&Value>) -> String {
    let text = match error {
        None => return "unknown error".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    };
    if text.chars().count() > ERROR_DETAIL_MAX_CHARS {
        let mut bounded: String = text.chars().take(ERROR_DETAIL_MAX_CHARS).collect();
        bounded.push('…');
        bounded
    } else {
        text
    }
}

/// Pi 0.84+ may exit 1 during import without any protocol output.
fn describe_stdout_closure(exit: Option<ExitInfo>) -> String {
    match exit.and_then(|exit| exit.code) {
        Some(code) => format!("pi process exited with code {code}"),
        None => "pi process closed stdout".to_owned(),
    }
}

/// What the session pump receives.
#[derive(Debug)]
pub enum PiEvent {
    Record(Record),
    /// The transport is gone; nothing follows.
    Down(PiRpcError),
}

type Pending = oneshot::Sender<Result<Value, PiRpcError>>;

struct Shared {
    pending: Mutex<HashMap<String, Pending>>,
    down: Mutex<Option<PiRpcError>>,
    events: mpsc::UnboundedSender<PiEvent>,
}

impl Shared {
    /// First failure wins; later ones (for example a broken stdin after stdout closed) are ignored.
    fn fail(&self, error: PiRpcError) {
        {
            let mut down = self.down.lock().expect("pi down lock");
            if down.is_some() {
                return;
            }
            *down = Some(error.clone());
        }
        let pending: Vec<Pending> = self
            .pending
            .lock()
            .expect("pi pending lock")
            .drain()
            .map(|(_, sender)| sender)
            .collect();
        for sender in pending {
            let _ = sender.send(Err(error.clone()));
        }
        let _ = self.events.send(PiEvent::Down(error));
    }

    fn route(&self, record: Record) {
        if record.get("type").and_then(Value::as_str) == Some("response") {
            if let Some(id) = record.get("id").and_then(Value::as_str) {
                let pending = self.pending.lock().expect("pi pending lock").remove(id);
                if let Some(sender) = pending {
                    let result = if record.get("success") == Some(&Value::Bool(true)) {
                        Ok(record.get("data").cloned().unwrap_or(Value::Null))
                    } else {
                        Err(PiRpcError::failed(
                            record
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or("request"),
                            Some(summarize_error(record.get("error"))),
                        ))
                    };
                    let _ = sender.send(result);
                    return;
                }
            }
        }
        let _ = self.events.send(PiEvent::Record(record));
    }
}

#[derive(Clone)]
pub struct PiRpc {
    shared: Arc<Shared>,
    outgoing: mpsc::UnboundedSender<String>,
    terminator: Arc<dyn Terminator>,
    next_request_id: Arc<AtomicU64>,
    terminated: Arc<AtomicBool>,
    /// Lets the session post its own records behind native ones already queued.
    events: mpsc::UnboundedSender<PiEvent>,
}

impl PiRpc {
    pub fn connect(transport: LineTransport) -> (Self, mpsc::UnboundedReceiver<PiEvent>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            pending: Mutex::new(HashMap::new()),
            down: Mutex::new(None),
            events: events_tx.clone(),
        });
        let LineTransport {
            outgoing,
            mut inbound,
            terminator,
        } = transport;
        let reader = Arc::clone(&shared);
        tokio::spawn(async move {
            while let Some(inbound) = inbound.recv().await {
                match inbound {
                    Inbound::Line(line) => match serde_json::from_str::<Value>(&line) {
                        Ok(Value::Object(record)) => reader.route(record),
                        _ => tracing::debug!(
                            line_length = line.len(),
                            "dropping non-JSON pi stdout line"
                        ),
                    },
                    Inbound::Dropped(_) => {}
                    Inbound::Closed { exit } => {
                        reader.fail(PiRpcError::Failed {
                            operation: "read".to_owned(),
                            detail: Some(describe_stdout_closure(exit)),
                            exit,
                        });
                        return;
                    }
                }
            }
            reader.fail(PiRpcError::failed(
                "read",
                Some(describe_stdout_closure(None)),
            ));
        });
        (
            Self {
                shared,
                outgoing,
                terminator,
                next_request_id: Arc::new(AtomicU64::new(0)),
                terminated: Arc::new(AtomicBool::new(false)),
                events: events_tx,
            },
            events_rx,
        )
    }

    fn down(&self) -> Option<PiRpcError> {
        self.shared.down.lock().expect("pi down lock").clone()
    }

    pub fn is_down(&self) -> bool {
        self.down().is_some()
    }

    /// Queues a record without waiting for any response.
    pub fn send(&self, record: Record) -> Result<(), PiRpcError> {
        if let Some(error) = self.down() {
            return Err(error);
        }
        let line = serde_json::to_string(&Value::Object(record))
            .map_err(|error| PiRpcError::failed("write", Some(error.to_string())))?;
        self.outgoing.send(line).map_err(|_| {
            let error = PiRpcError::failed("write", Some("pi stdin is closed".to_owned()));
            self.shared.fail(error.clone());
            error
        })
    }

    /// Posts a session-internal record behind everything already queued.
    pub fn post_internal(&self, record: Record) {
        let _ = self.events.send(PiEvent::Record(record));
    }

    pub async fn request(&self, record: Record, timeout: Duration) -> Result<Value, PiRpcError> {
        let operation = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("request")
            .to_owned();
        let id = format!("t3-{}", self.next_request_id.fetch_add(1, Ordering::SeqCst));
        let (sender, receiver) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .expect("pi pending lock")
            .insert(id.clone(), sender);
        // Forget the request however this future ends, including cancellation.
        let _guard = PendingGuard {
            shared: &self.shared,
            id: &id,
        };
        let mut record = record;
        record.insert("id".to_owned(), Value::String(id.clone()));
        self.send(record)?;
        match tokio::time::timeout(timeout, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(self
                .down()
                .unwrap_or_else(|| PiRpcError::failed(&operation, None))),
            Err(_) => Err(PiRpcError::Timeout {
                operation,
                timeout_ms: timeout.as_millis() as u64,
            }),
        }
    }

    /// Fails everything in flight, then stops the process.
    pub async fn terminate(&self) {
        if self.terminated.swap(true, Ordering::SeqCst) {
            return;
        }
        self.shared.fail(PiRpcError::failed(
            "terminate",
            Some("pi process was stopped".to_owned()),
        ));
        self.terminator.terminate().await;
    }

    pub fn stderr_tail(&self) -> String {
        self.terminator.stderr_tail()
    }
}

struct PendingGuard<'a> {
    shared: &'a Shared,
    id: &'a str,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.shared
            .pending
            .lock()
            .expect("pi pending lock")
            .remove(self.id);
    }
}

/// Builds a record from a `json!({...})` object literal.
pub fn record(value: Value) -> Record {
    match value {
        Value::Object(map) => map,
        _ => Record::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::transport::memory_transport;
    use serde_json::json;

    fn line(value: Value) -> Inbound {
        Inbound::Line(value.to_string())
    }

    #[test]
    fn model_slugs_prefer_reported_pairs_then_split_on_the_first_slash() {
        let reported = vec![json!({"provider": "openrouter/eu", "id": "meta/llama"})];
        assert_eq!(
            resolve_model_slug("openrouter/eu/meta/llama", &reported),
            Some(PiModelRef {
                provider: "openrouter/eu".into(),
                model_id: "meta/llama".into()
            })
        );
        assert_eq!(
            resolve_model_slug("a/b/c", &[]),
            Some(PiModelRef {
                provider: "a".into(),
                model_id: "b/c".into()
            })
        );
        assert_eq!(resolve_model_slug("nomodel", &[]), None);
        assert_eq!(resolve_model_slug("/x", &[]), None);
        assert_eq!(resolve_model_slug("x/", &[]), None);
    }

    #[tokio::test]
    async fn correlates_responses_and_queues_everything_else_in_order() {
        let (transport, mut peer) = memory_transport();
        let (rpc, mut events) = PiRpc::connect(transport);
        let request = tokio::spawn({
            let rpc = rpc.clone();
            async move {
                rpc.request(
                    record(json!({"type": "get_state"})),
                    DEFAULT_REQUEST_TIMEOUT,
                )
                .await
            }
        });
        let sent: Value = serde_json::from_str(&peer.received.recv().await.unwrap()).unwrap();
        assert_eq!(sent, json!({"type": "get_state", "id": "t3-0"}));
        peer.send
            .send(line(json!({"type": "agent_start"})))
            .unwrap();
        peer.send.send(Inbound::Line("not json".into())).unwrap();
        peer.send
            .send(line(json!({"type": "response", "id": "t3-0", "command": "get_state", "success": true, "data": {"sessionFile": "/s"}})))
            .unwrap();
        peer.send
            .send(line(
                json!({"type": "response", "id": "p-1", "command": "prompt", "success": true}),
            ))
            .unwrap();
        assert_eq!(
            request.await.unwrap().unwrap(),
            json!({"sessionFile": "/s"})
        );
        let PiEvent::Record(first) = events.recv().await.unwrap() else {
            panic!("expected record")
        };
        assert_eq!(first["type"], "agent_start");
        let PiEvent::Record(second) = events.recv().await.unwrap() else {
            panic!("expected record")
        };
        assert_eq!(second["id"], "p-1");
    }

    #[tokio::test]
    async fn failed_responses_become_errors_with_a_bounded_summary() {
        let (transport, mut peer) = memory_transport();
        let (rpc, _events) = PiRpc::connect(transport);
        let request = tokio::spawn({
            let rpc = rpc.clone();
            async move {
                rpc.request(
                    record(json!({"type": "set_model"})),
                    DEFAULT_REQUEST_TIMEOUT,
                )
                .await
            }
        });
        peer.received.recv().await.unwrap();
        peer.send
            .send(line(json!({"type": "response", "id": "t3-0", "command": "set_model", "success": false, "error": "no such model"})))
            .unwrap();
        assert_eq!(
            request.await.unwrap().unwrap_err().to_string(),
            "Pi RPC set_model failed: no such model."
        );
    }

    #[tokio::test(start_paused = true)]
    async fn requests_time_out_and_are_forgotten() {
        let (transport, _peer) = memory_transport();
        let (rpc, _events) = PiRpc::connect(transport);
        let error = rpc
            .request(record(json!({"type": "abort"})), Duration::from_secs(2))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            PiRpcError::Timeout {
                operation: "abort".into(),
                timeout_ms: 2_000
            }
        );
        assert!(rpc.shared.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn transport_closure_fails_pending_requests_and_ends_the_event_queue() {
        let (transport, mut peer) = memory_transport();
        let (rpc, mut events) = PiRpc::connect(transport);
        let request = tokio::spawn({
            let rpc = rpc.clone();
            async move {
                rpc.request(
                    record(json!({"type": "get_state"})),
                    DEFAULT_REQUEST_TIMEOUT,
                )
                .await
            }
        });
        peer.received.recv().await.unwrap();
        peer.send
            .send(Inbound::Closed {
                exit: Some(ExitInfo {
                    code: Some(2),
                    signal: None,
                }),
            })
            .unwrap();
        let error = request.await.unwrap().unwrap_err();
        assert_eq!(
            error.to_string(),
            "Pi RPC read failed: pi process exited with code 2."
        );
        assert!(matches!(events.recv().await, Some(PiEvent::Down(_))));
        assert!(rpc.send(record(json!({"type": "abort"}))).is_err());
    }

    #[tokio::test]
    async fn terminate_fails_in_flight_work_and_stops_the_peer() {
        let (transport, peer) = memory_transport();
        let (rpc, mut events) = PiRpc::connect(transport);
        rpc.terminate().await;
        assert!(peer.terminated.load(Ordering::SeqCst));
        let Some(PiEvent::Down(error)) = events.recv().await else {
            panic!("expected down")
        };
        assert_eq!(
            error.to_string(),
            "Pi RPC terminate failed: pi process was stopped."
        );
    }
}
