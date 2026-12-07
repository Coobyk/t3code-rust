//! JSON-RPC over newline-delimited JSON, as spoken by `codex app-server`.
//!
//! The protocol owns three tasks: a reader that frames and routes incoming
//! lines, a writer that drains the outgoing queue, and a dispatcher that runs
//! notification handlers in arrival order. Request handlers run concurrently,
//! one task per request, so a handler waiting on the user never blocks routing.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};

use super::errors::{
    AppServerError, ParseOperation, ProtocolErrorShape, ProtocolParseError, RequestError,
    TransportOperation,
};

/// Request handlers Codex may have waiting on this client at once.
pub const MAX_ACTIVE_REQUEST_HANDLERS: usize = 32;
pub const MAX_INCOMING_MESSAGE_BYTES: usize = 128 * 1024 * 1024;
const EXIT_STATUS_GRACE: Duration = Duration::from_millis(250);

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(i64),
    String(String),
}

impl RequestId {
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::String(id) => Some(Self::String(id.clone())),
            Value::Number(id) => id.as_i64().map(Self::Number),
            _ => None,
        }
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(id) => write!(f, "{id}"),
            Self::String(id) => f.write_str(id),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncomingRequest {
    pub id: RequestId,
    pub method: String,
    pub params: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncomingNotification {
    pub method: String,
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogDirection {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogStage {
    Raw,
    Decoded,
    DecodeFailed,
}

#[derive(Debug, Clone)]
pub struct ProtocolLogEvent {
    pub direction: LogDirection,
    pub stage: LogStage,
    pub payload: Value,
}

pub type RequestHandler =
    Arc<dyn Fn(IncomingRequest) -> BoxFuture<Result<Value, AppServerError>> + Send + Sync>;
pub type NotificationHandler = Arc<dyn Fn(IncomingNotification) -> BoxFuture<()> + Send + Sync>;
pub type TerminationProbe = Arc<dyn Fn() -> BoxFuture<AppServerError> + Send + Sync>;
pub type TerminationHook = Arc<dyn Fn(&AppServerError) + Send + Sync>;
pub type ProtocolLogger = Arc<dyn Fn(ProtocolLogEvent) + Send + Sync>;

#[derive(Clone, Default)]
pub struct ProtocolOptions {
    pub max_incoming_message_bytes: Option<usize>,
    pub on_request: Option<RequestHandler>,
    pub on_notification: Option<NotificationHandler>,
    /// Classifies why the peer went away, e.g. by reading the child's exit status.
    pub termination_error: Option<TerminationProbe>,
    pub on_termination: Option<TerminationHook>,
    pub logger: Option<ProtocolLogger>,
    pub log_incoming: bool,
    pub log_outgoing: bool,
}

struct PendingRequest {
    sender: oneshot::Sender<Result<Value, AppServerError>>,
    method: String,
}

struct Shared {
    options: ProtocolOptions,
    outgoing: Mutex<Option<mpsc::UnboundedSender<String>>>,
    pending: Mutex<HashMap<String, PendingRequest>>,
    next_request_id: AtomicU64,
    termination_handled: AtomicBool,
    termination_failure: Mutex<Option<AppServerError>>,
    terminated: watch::Sender<bool>,
    request_handlers: Mutex<HashMap<RequestId, AbortHandle>>,
}

/// A live JSON-RPC peer. Dropping it stops its tasks and fails pending requests.
pub struct Protocol {
    shared: Arc<Shared>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Protocol {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        self.shared
            .finish_termination(AppServerError::InputStreamEnded);
    }
}

fn response_message(
    id: &RequestId,
    result: Option<Value>,
    error: Option<ProtocolErrorShape>,
) -> Value {
    let mut message = Map::new();
    message.insert("id".into(), serde_json::to_value(id).unwrap_or(Value::Null));
    if let Some(result) = result {
        message.insert("result".into(), result);
    }
    if let Some(error) = error {
        message.insert(
            "error".into(),
            serde_json::to_value(error).unwrap_or(Value::Null),
        );
    }
    Value::Object(message)
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Shared {
    fn log(&self, direction: LogDirection, stage: LogStage, payload: impl FnOnce() -> Value) {
        let enabled = match direction {
            LogDirection::Incoming => self.options.log_incoming,
            LogDirection::Outgoing => self.options.log_outgoing,
        };
        if !enabled {
            return;
        }
        let event = ProtocolLogEvent {
            direction,
            stage,
            payload: payload(),
        };
        match &self.options.logger {
            Some(logger) => logger(event),
            None => tracing::debug!(?event, "Codex App Server protocol event"),
        }
    }

    fn failure(&self) -> Option<AppServerError> {
        self.termination_failure.lock().unwrap().clone()
    }

    /// Returns false when another caller already handled termination.
    fn begin_termination(&self) -> bool {
        !self.termination_handled.swap(true, Ordering::SeqCst)
    }

    fn finish_termination(&self, error: AppServerError) {
        {
            let mut failure = self.termination_failure.lock().unwrap();
            if failure.is_some() {
                return;
            }
            *failure = Some(error.clone());
        }
        self.termination_handled.store(true, Ordering::SeqCst);
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        for (_, request) in pending {
            let _ = request.sender.send(Err(error.clone()));
        }
        self.outgoing.lock().unwrap().take();
        let _ = self.terminated.send(true);
        let handlers = std::mem::take(&mut *self.request_handlers.lock().unwrap());
        for (_, handler) in handlers {
            handler.abort();
        }
        if let Some(hook) = &self.options.on_termination {
            hook(&error);
        }
    }

    async fn handle_termination(&self, classify: impl Future<Output = AppServerError>) {
        if !self.begin_termination() {
            return;
        }
        let error = classify.await;
        self.finish_termination(error);
    }

    // The reader can see end-of-stream before the exit of a crashed process is
    // observable, so wait briefly for the exit status. Pipes can also close
    // while the process keeps running, so the wait must not hang pending requests.
    async fn exit_status_or(&self, fallback: AppServerError) -> AppServerError {
        match &self.options.termination_error {
            None => fallback,
            Some(probe) => tokio::time::timeout(EXIT_STATUS_GRACE, probe())
                .await
                .unwrap_or(fallback),
        }
    }

    fn offer_outgoing(&self, message: Value) -> Result<(), AppServerError> {
        if let Some(failure) = self.failure() {
            return Err(failure);
        }
        self.log(LogDirection::Outgoing, LogStage::Decoded, || {
            message.clone()
        });
        let mut encoded = serde_json::to_string(&message).map_err(|cause| {
            ProtocolParseError::from_serde(
                ParseOperation::EncodeWireMessage,
                &cause,
                message.get("method").and_then(Value::as_str),
                message
                    .get("id")
                    .and_then(RequestId::from_value)
                    .map(|id| id.to_string())
                    .as_deref(),
            )
        })?;
        encoded.push('\n');
        self.log(LogDirection::Outgoing, LogStage::Raw, || {
            Value::String(encoded.clone())
        });
        let sent = match &*self.outgoing.lock().unwrap() {
            Some(sender) => sender.send(encoded).is_ok(),
            None => false,
        };
        if sent {
            Ok(())
        } else {
            Err(self.failure().unwrap_or(AppServerError::InputStreamEnded))
        }
    }

    fn respond(&self, id: &RequestId, result: Value) -> Result<(), AppServerError> {
        self.offer_outgoing(response_message(id, Some(result), None))
    }

    fn respond_error(&self, id: &RequestId, error: &RequestError) -> Result<(), AppServerError> {
        self.offer_outgoing(response_message(id, None, Some(error.to_protocol_error())))
    }

    fn handle_response(&self, id: &RequestId, message: &Map<String, Value>) {
        let request_id = id.to_string();
        let Some(pending) = self.pending.lock().unwrap().remove(&request_id) else {
            return;
        };
        let outcome =
            match message.get("error") {
                Some(error) if !error.is_null() => {
                    match serde_json::from_value::<ProtocolErrorShape>(error.clone()) {
                        Ok(error) => Err(AppServerError::Request(
                            RequestError::from_protocol_error(error, &pending.method, &request_id),
                        )),
                        Err(cause) => Err(AppServerError::ProtocolParse(
                            ProtocolParseError::from_serde(
                                ParseOperation::DecodeResponsePayload,
                                &cause,
                                Some(&pending.method),
                                Some(&request_id),
                            ),
                        )),
                    }
                }
                _ => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
        let _ = pending.sender.send(outcome);
    }

    fn handle_request(self: &Arc<Self>, request: IncomingRequest) {
        let Some(handler) = self.options.on_request.clone() else {
            return;
        };
        let mut handlers = self.request_handlers.lock().unwrap();
        if handlers.len() >= MAX_ACTIVE_REQUEST_HANDLERS {
            drop(handlers);
            let _ = self.respond_error(
                &request.id,
                &RequestError::overloaded("Too many Codex requests are already active."),
            );
            return;
        }
        let shared = Arc::clone(self);
        let id = request.id.clone();
        let task = tokio::spawn(async move {
            let id = request.id.clone();
            let method = request.method.clone();
            // The handler runs in its own task so a panic still answers Codex,
            // which waits for a response regardless.
            let inner = AbortOnDrop(tokio::spawn(handler(request)));
            let mut inner = inner;
            let outcome = match (&mut inner.0).await {
                Ok(outcome) => outcome,
                Err(_) => {
                    tracing::error!(%method, "Codex request handler failed");
                    Err(AppServerError::Request(RequestError::internal_error(
                        "Internal error",
                    )))
                }
            };
            let sent = match outcome {
                Ok(result) => shared.respond(&id, result),
                Err(error) => {
                    shared.respond_error(&id, &RequestError::from_app_server_error(error, &method))
                }
            };
            shared.request_handlers.lock().unwrap().remove(&id);
            if let Err(error) = sent {
                shared.handle_termination(async { error }).await;
            }
        });
        handlers.insert(id, task.abort_handle());
    }

    fn route_message(
        self: &Arc<Self>,
        message: Value,
        notifications: &mpsc::UnboundedSender<IncomingNotification>,
    ) -> Result<(), AppServerError> {
        if self.failure().is_some() {
            return Ok(());
        }
        let Value::Object(object) = &message else {
            return Err(ProtocolParseError::from_unroutable_message(&message).into());
        };
        let id = object.get("id").and_then(RequestId::from_value);
        match (object.get("method").and_then(Value::as_str), id) {
            (Some(method), Some(id)) => {
                self.handle_request(IncomingRequest {
                    id,
                    method: method.to_owned(),
                    params: object.get("params").cloned(),
                });
                Ok(())
            }
            (Some(method), None) if !object.contains_key("id") => {
                let params = object.get("params").cloned();
                // Codex settles requests itself when their turn ends; a handler
                // still waiting would hold its slot.
                if method == "serverRequest/resolved" {
                    let resolved = params
                        .as_ref()
                        .and_then(|params| params.get("requestId"))
                        .and_then(RequestId::from_value);
                    if let Some(resolved) = resolved {
                        if let Some(handler) =
                            self.request_handlers.lock().unwrap().remove(&resolved)
                        {
                            handler.abort();
                        }
                    }
                }
                let _ = notifications.send(IncomingNotification {
                    method: method.to_owned(),
                    params,
                });
                Ok(())
            }
            (None, Some(id)) => {
                self.handle_response(&id, object);
                Ok(())
            }
            _ => Err(ProtocolParseError::from_unroutable_message(&message).into()),
        }
    }

    fn handle_line(
        self: &Arc<Self>,
        line: &[u8],
        notifications: &mpsc::UnboundedSender<IncomingNotification>,
    ) -> Result<(), AppServerError> {
        let line = String::from_utf8_lossy(line);
        let line = line.strip_suffix('\r').unwrap_or(&line);
        if line.trim().is_empty() {
            return Ok(());
        }
        self.log(LogDirection::Incoming, LogStage::Raw, || {
            Value::String(line.to_owned())
        });
        let decoded: Value = serde_json::from_str(line).map_err(|cause| {
            let error = ProtocolParseError::from_serde(
                ParseOperation::DecodeWireMessage,
                &cause,
                None,
                None,
            );
            self.log(
                LogDirection::Incoming,
                LogStage::DecodeFailed,
                || serde_json::json!({ "operation": error.operation.as_str() }),
            );
            error
        })?;
        self.log(LogDirection::Incoming, LogStage::Decoded, || {
            decoded.clone()
        });
        self.route_message(decoded, notifications)
    }

    async fn read_loop<R: AsyncRead + Unpin>(
        self: &Arc<Self>,
        mut input: R,
        notifications: mpsc::UnboundedSender<IncomingNotification>,
    ) {
        let max = self
            .options
            .max_incoming_message_bytes
            .unwrap_or(MAX_INCOMING_MESSAGE_BYTES);
        let mut terminated = self.terminated.subscribe();
        let mut remainder: Vec<u8> = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        let failure = loop {
            let read = tokio::select! {
                read = input.read(&mut chunk) => read,
                _ = terminated.wait_for(|done| *done) => return,
            };
            let read = match read {
                Ok(0) => break None,
                Ok(read) => read,
                Err(cause) => {
                    break Some(AppServerError::Transport {
                        operation: TransportOperation::ReadInputStream,
                        pid: None,
                        cause: cause.to_string(),
                    })
                }
            };
            let mut rest = &chunk[..read];
            let mut failed = None;
            while !rest.is_empty() {
                let newline = rest.iter().position(|byte| *byte == b'\n');
                let fragment = &rest[..newline.unwrap_or(rest.len())];
                if remainder.len() + fragment.len() > max {
                    remainder.clear();
                    failed = Some(AppServerError::Transport {
                        operation: TransportOperation::ReadInputStream,
                        pid: None,
                        cause: format!("Incoming message exceeded {max} bytes."),
                    });
                    break;
                }
                remainder.extend_from_slice(fragment);
                let Some(newline) = newline else { break };
                let line = std::mem::take(&mut remainder);
                if let Err(error) = self.handle_line(&line, &notifications) {
                    failed = Some(error);
                    break;
                }
                rest = &rest[newline + 1..];
            }
            if failed.is_some() {
                break failed;
            }
        };
        match failure {
            Some(error) => self.handle_termination(async { error }).await,
            None => match self.handle_line(&remainder, &notifications) {
                Err(error) => self.handle_termination(async { error }).await,
                Ok(()) => {
                    self.handle_termination(self.exit_status_or(AppServerError::InputStreamEnded))
                        .await
                }
            },
        }
    }
}

impl Protocol {
    /// Starts the protocol over `input` (what the peer writes) and `output`
    /// (what the peer reads). Must be called inside a Tokio runtime.
    pub fn start<R, W>(input: R, output: W, options: ProtocolOptions) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded_channel::<String>();
        let (notification_tx, mut notification_rx) =
            mpsc::unbounded_channel::<IncomingNotification>();
        let (terminated, _) = watch::channel(false);
        let shared = Arc::new(Shared {
            options,
            outgoing: Mutex::new(Some(outgoing_tx)),
            pending: Mutex::new(HashMap::new()),
            next_request_id: AtomicU64::new(1),
            termination_handled: AtomicBool::new(false),
            termination_failure: Mutex::new(None),
            terminated,
            request_handlers: Mutex::new(HashMap::new()),
        });

        let reader = {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move { shared.read_loop(input, notification_tx).await })
        };
        let writer = {
            let shared = Arc::clone(&shared);
            let mut output = output;
            tokio::spawn(async move {
                while let Some(encoded) = outgoing_rx.recv().await {
                    let written = async {
                        output.write_all(encoded.as_bytes()).await?;
                        output.flush().await
                    }
                    .await;
                    if let Err(cause) = written {
                        // Writing to a process that already exited fails with
                        // a broken pipe; report the exit instead.
                        let fallback = AppServerError::Transport {
                            operation: TransportOperation::WriteOutputStream,
                            pid: None,
                            cause: cause.to_string(),
                        };
                        shared
                            .handle_termination(shared.exit_status_or(fallback))
                            .await;
                        return;
                    }
                }
                let _ = output.shutdown().await;
            })
        };
        let dispatcher = {
            let handler = shared.options.on_notification.clone();
            tokio::spawn(async move {
                while let Some(notification) = notification_rx.recv().await {
                    if let Some(handler) = &handler {
                        handler(notification).await;
                    }
                }
            })
        };
        Self {
            shared,
            tasks: vec![reader, writer, dispatcher],
        }
    }

    /// Sends a request and waits for its response. Cancel-safe: dropping the
    /// future forgets the pending request.
    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, AppServerError> {
        struct Forget<'a>(&'a Shared, String);
        impl Drop for Forget<'_> {
            fn drop(&mut self) {
                self.0.pending.lock().unwrap().remove(&self.1);
            }
        }

        let id = self.shared.next_request_id.fetch_add(1, Ordering::SeqCst);
        let key = id.to_string();
        let (sender, receiver) = oneshot::channel();
        self.shared.pending.lock().unwrap().insert(
            key.clone(),
            PendingRequest {
                sender,
                method: method.to_owned(),
            },
        );
        let _forget = Forget(&self.shared, key);
        // Termination may have drained `pending` just before the insert.
        if let Some(failure) = self.shared.failure() {
            return Err(failure);
        }
        let mut message = Map::new();
        message.insert("id".into(), Value::from(id));
        message.insert("method".into(), Value::String(method.to_owned()));
        if let Some(params) = params {
            message.insert("params".into(), params);
        }
        self.shared.offer_outgoing(Value::Object(message))?;
        match receiver.await {
            Ok(outcome) => outcome,
            Err(_) => Err(self
                .shared
                .failure()
                .unwrap_or(AppServerError::InputStreamEnded)),
        }
    }

    pub fn notify(&self, method: &str, params: Option<Value>) -> Result<(), AppServerError> {
        let mut message = Map::new();
        message.insert("method".into(), Value::String(method.to_owned()));
        if let Some(params) = params {
            message.insert("params".into(), params);
        }
        self.shared.offer_outgoing(Value::Object(message))
    }

    pub fn respond(&self, id: &RequestId, result: Value) -> Result<(), AppServerError> {
        self.shared.respond(id, result)
    }

    pub fn respond_error(
        &self,
        id: &RequestId,
        error: &RequestError,
    ) -> Result<(), AppServerError> {
        self.shared.respond_error(id, error)
    }

    /// The reason the peer went away, once it has.
    pub fn termination_failure(&self) -> Option<AppServerError> {
        self.shared.failure()
    }

    /// Resolves when the protocol has terminated.
    pub async fn terminated(&self) -> AppServerError {
        self.termination().await
    }

    /// [`Self::terminated`] as a future that does not borrow the protocol.
    pub fn termination(&self) -> impl Future<Output = AppServerError> + Send + 'static {
        let shared = Arc::clone(&self.shared);
        async move {
            let mut terminated = shared.terminated.subscribe();
            let _ = terminated.wait_for(|done| *done).await;
            shared.failure().unwrap_or(AppServerError::InputStreamEnded)
        }
    }

    /// Stops the protocol, failing pending requests with `error`.
    pub fn close(&self, error: AppServerError) {
        self.shared.finish_termination(error);
    }
}
