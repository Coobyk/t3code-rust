//! JSON-RPC 2.0 over newline-delimited JSON, as spoken by ACP agents.
//!
//! One reader task decodes lines strictly (a malformed line ends the
//! connection), one writer task drains a FIFO queue so a notification queued
//! after a request can never overtake it.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::errors::{AcpError, AcpRequestError, AcpResult, RequestId};

pub const MAX_BUFFERED_RAW_NOTIFICATIONS: usize = 32;
pub const MAX_BUFFERED_RAW_NOTIFICATION_JSON_LENGTH: usize = 16 * 1024 * 1024;
/// Outgoing request IDs start high so they are easy to tell from agent IDs in logs.
pub const RPC_REQUEST_ID_START: u64 = 1 << 30;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

#[derive(Debug, Clone)]
pub struct IncomingRequest {
    pub id: RequestId,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IncomingNotification {
    pub method: String,
    pub params: Value,
}

pub type RequestHandler = Arc<dyn Fn(IncomingRequest) -> BoxFuture<AcpResult<Value>> + Send + Sync>;
pub type NotificationHandler = Arc<dyn Fn(IncomingNotification) -> BoxFuture<()> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogDirection {
    Incoming,
    Outgoing,
}

pub type ProtocolLogger = Arc<dyn Fn(LogDirection, &str) + Send + Sync>;

#[derive(Default, Clone)]
pub struct ConnectionOptions {
    pub logger: Option<ProtocolLogger>,
}

struct Outgoing {
    line: String,
    /// Settles once the line has been written and flushed, or failed.
    written: Option<oneshot::Sender<AcpResult<()>>>,
}

struct BufferedNotification {
    notification: IncomingNotification,
    json_length: usize,
}

#[derive(Default)]
struct State {
    pending: HashMap<String, oneshot::Sender<AcpResult<Value>>>,
    request_handler: Option<RequestHandler>,
    notification_handler: Option<NotificationHandler>,
    buffered: VecDeque<BufferedNotification>,
    buffered_length: usize,
    termination: Option<AcpError>,
}

struct Inner {
    state: Mutex<State>,
    outgoing: mpsc::UnboundedSender<Outgoing>,
    next_id: AtomicU64,
    terminated: watch::Sender<Option<AcpError>>,
    options: ConnectionOptions,
    /// Serializes notification delivery between the reader and a late handler registration.
    delivery: tokio::sync::Mutex<()>,
}

/// A live JSON-RPC connection. Cloning shares the connection.
#[derive(Clone)]
pub struct AcpConnection {
    inner: Arc<Inner>,
}

impl AcpConnection {
    /// Starts the reader and writer tasks on the current Tokio runtime.
    pub fn spawn<R, W>(reader: R, writer: W, options: ConnectionOptions) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing, outgoing_rx) = mpsc::unbounded_channel();
        let (terminated, _) = watch::channel(None);
        let inner = Arc::new(Inner {
            state: Mutex::new(State::default()),
            outgoing,
            next_id: AtomicU64::new(RPC_REQUEST_ID_START),
            terminated,
            options,
            delivery: tokio::sync::Mutex::new(()),
        });
        tokio::spawn(write_loop(inner.clone(), writer, outgoing_rx));
        tokio::spawn(read_loop(inner.clone(), reader));
        Self { inner }
    }

    /// Sends a request and waits for its response.
    pub async fn request(&self, method: &str, params: Value) -> AcpResult<Value> {
        self.request_with_queued(method, params, None).await
    }

    /// Like [`request`](Self::request); `queued` settles once the request
    /// line has been handed to the agent's stdin.
    pub async fn request_with_queued(
        &self,
        method: &str,
        params: Value,
        queued: Option<oneshot::Sender<()>>,
    ) -> AcpResult<Value> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let request_id = RequestId::Number(id.into());
        let identity = request_id.identity();
        let (response_tx, response_rx) = oneshot::channel();
        {
            let mut state = self.inner.state.lock().unwrap();
            if let Some(error) = &state.termination {
                return Err(error.clone());
            }
            state.pending.insert(identity.clone(), response_tx);
        }
        let guard = PendingGuard {
            inner: &self.inner,
            identity: Some(identity),
        };
        let line =
            encode(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let (written_tx, written_rx) = oneshot::channel();
        if self
            .inner
            .outgoing
            .send(Outgoing {
                line,
                written: Some(written_tx),
            })
            .is_err()
        {
            return Err(self.inner.termination_error());
        }
        match written_rx.await {
            Ok(Ok(())) => {
                if let Some(queued) = queued {
                    let _ = queued.send(());
                }
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(self.inner.termination_error()),
        }
        let result = match response_rx.await {
            Ok(result) => result,
            Err(_) => Err(self.inner.termination_error()),
        };
        guard.disarm();
        result.map_err(|error| match error {
            AcpError::Request(mut request) => {
                request.method = Some(method.to_owned());
                AcpError::Request(request)
            }
            other => other,
        })
    }

    /// Sends a notification; resolves once it has been written.
    pub async fn notify(&self, method: &str, params: Value) -> AcpResult<()> {
        if let Some(error) = self.inner.state.lock().unwrap().termination.clone() {
            return Err(error);
        }
        let line = encode(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
        let (written_tx, written_rx) = oneshot::channel();
        if self
            .inner
            .outgoing
            .send(Outgoing {
                line,
                written: Some(written_tx),
            })
            .is_err()
        {
            return Err(self.inner.termination_error());
        }
        written_rx
            .await
            .unwrap_or_else(|_| Err(self.inner.termination_error()))
    }

    pub fn set_request_handler(&self, handler: RequestHandler) {
        self.inner.state.lock().unwrap().request_handler = Some(handler);
    }

    /// Installs the notification handler and delivers anything buffered
    /// before it existed, oldest first.
    pub async fn set_notification_handler(&self, handler: NotificationHandler) {
        let _delivery = self.inner.delivery.lock().await;
        let buffered: Vec<_> = {
            let mut state = self.inner.state.lock().unwrap();
            state.notification_handler = Some(handler.clone());
            state.buffered_length = 0;
            state.buffered.drain(..).collect()
        };
        for entry in buffered {
            handler(entry.notification).await;
        }
    }

    /// The error the connection ended with, if it has ended.
    pub fn termination(&self) -> Option<AcpError> {
        self.inner.state.lock().unwrap().termination.clone()
    }

    /// Resolves when the connection ends.
    pub async fn terminated(&self) -> AcpError {
        let mut receiver = self.inner.terminated.subscribe();
        loop {
            if let Some(error) = receiver.borrow_and_update().clone() {
                return error;
            }
            if receiver.changed().await.is_err() {
                return self.inner.termination_error();
            }
        }
    }

    /// Ends the connection locally; pending requests fail with `error`.
    pub fn close(&self, error: AcpError) {
        self.inner.terminate(error);
    }
}

struct PendingGuard<'a> {
    inner: &'a Inner,
    identity: Option<String>,
}

impl PendingGuard<'_> {
    fn disarm(mut self) {
        self.identity = None;
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if let Some(identity) = self.identity.take() {
            self.inner.state.lock().unwrap().pending.remove(&identity);
        }
    }
}

impl Inner {
    fn termination_error(&self) -> AcpError {
        self.state
            .lock()
            .unwrap()
            .termination
            .clone()
            .unwrap_or_else(|| AcpError::transport("The ACP connection is closed."))
    }

    fn terminate(&self, error: AcpError) {
        let pending = {
            let mut state = self.state.lock().unwrap();
            if state.termination.is_some() {
                return;
            }
            state.termination = Some(error.clone());
            std::mem::take(&mut state.pending)
        };
        for (_, sender) in pending {
            let _ = sender.send(Err(error.clone()));
        }
        self.terminated.send_replace(Some(error));
    }

    fn log(&self, direction: LogDirection, line: &str) {
        if let Some(logger) = &self.options.logger {
            logger(direction, line);
        }
    }

    fn send_response(&self, id: &RequestId, result: AcpResult<Value>) {
        let message = match result {
            Ok(value) => json!({ "jsonrpc": "2.0", "id": id.to_value(), "result": value }),
            Err(error) => json!({
                "jsonrpc": "2.0",
                "id": id.to_value(),
                "error": error.to_request_error().to_wire(),
            }),
        };
        let _ = self.outgoing.send(Outgoing {
            line: encode(message),
            written: None,
        });
    }
}

fn encode(message: Value) -> String {
    // serde_json never emits raw newlines, so one message is one line.
    let mut line = message.to_string();
    line.push('\n');
    line
}

async fn write_loop<W>(
    inner: Arc<Inner>,
    mut writer: W,
    mut queue: mpsc::UnboundedReceiver<Outgoing>,
) where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut terminated = inner.terminated.subscribe();
    loop {
        let outgoing = tokio::select! {
            outgoing = queue.recv() => match outgoing {
                Some(outgoing) => outgoing,
                None => break,
            },
            _ = terminated.wait_for(Option::is_some) => break,
        };
        inner.log(LogDirection::Outgoing, outgoing.line.trim_end());
        let result = async {
            writer.write_all(outgoing.line.as_bytes()).await?;
            writer.flush().await
        }
        .await;
        match result {
            Ok(()) => {
                if let Some(written) = outgoing.written {
                    let _ = written.send(Ok(()));
                }
            }
            Err(cause) => {
                let error = AcpError::Transport {
                    operation: Some("write".to_owned()),
                    method: None,
                    detail: format!("Failed to write to the ACP agent: {cause}"),
                };
                if let Some(written) = outgoing.written {
                    let _ = written.send(Err(error.clone()));
                }
                inner.terminate(error);
                break;
            }
        }
    }
    // Anything still queued can never be written.
    queue.close();
    let error = inner.termination_error();
    while let Ok(outgoing) = queue.try_recv() {
        if let Some(written) = outgoing.written {
            let _ = written.send(Err(error.clone()));
        }
    }
    let _ = writer.shutdown().await;
}

async fn read_loop<R>(inner: Arc<Inner>, reader: R)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut reader = BufReader::new(reader);
    let mut terminated = inner.terminated.subscribe();
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let read = tokio::select! {
            read = reader.read_until(b'\n', &mut buffer) => read,
            _ = terminated.wait_for(Option::is_some) => return,
        };
        match read {
            Ok(0) => {
                inner.terminate(AcpError::InputStreamEnded);
                return;
            }
            Ok(_) => {}
            Err(cause) => {
                inner.terminate(AcpError::Transport {
                    operation: Some("read".to_owned()),
                    method: None,
                    detail: format!("Failed to read from the ACP agent: {cause}"),
                });
                return;
            }
        }
        let line = match std::str::from_utf8(&buffer) {
            Ok(line) => line.trim_end_matches(['\n', '\r']),
            Err(_) => {
                inner.terminate(AcpError::ProtocolParse {
                    detail: "ACP agent wrote a line that is not valid UTF-8".to_owned(),
                });
                return;
            }
        };
        if line.is_empty() {
            continue;
        }
        inner.log(LogDirection::Incoming, line);
        let message = match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(message)) => message,
            Ok(_) => {
                inner.terminate(AcpError::ProtocolParse {
                    detail: "ACP agent wrote a JSON value that is not a JSON-RPC message"
                        .to_owned(),
                });
                return;
            }
            Err(cause) => {
                inner.terminate(AcpError::ProtocolParse {
                    detail: cause.to_string(),
                });
                return;
            }
        };
        dispatch(&inner, message, line.len()).await;
    }
}

async fn dispatch(inner: &Arc<Inner>, mut message: Map<String, Value>, json_length: usize) {
    let id = message.get("id").and_then(RequestId::from_value);
    let method = match message.remove("method") {
        Some(Value::String(method)) => Some(method),
        _ => None,
    };
    match (method, id) {
        (Some(method), Some(id)) => {
            let params = message.remove("params").unwrap_or(Value::Null);
            let handler = inner.state.lock().unwrap().request_handler.clone();
            let inner = inner.clone();
            tokio::spawn(async move {
                let result = match handler {
                    Some(handler) => {
                        handler(IncomingRequest {
                            id: id.clone(),
                            method,
                            params,
                        })
                        .await
                    }
                    None => Err(AcpRequestError::method_not_found(&method).into()),
                };
                inner.send_response(&id, result);
            });
        }
        (Some(method), None) => {
            let params = message.remove("params").unwrap_or(Value::Null);
            let notification = IncomingNotification { method, params };
            let _delivery = inner.delivery.lock().await;
            let handler = {
                let mut state = inner.state.lock().unwrap();
                match state.notification_handler.clone() {
                    Some(handler) => Some(handler),
                    None => {
                        buffer_notification(&mut state, notification.clone(), json_length);
                        None
                    }
                }
            };
            if let Some(handler) = handler {
                handler(notification).await;
            }
        }
        (None, Some(id)) => {
            let sender = inner.state.lock().unwrap().pending.remove(&id.identity());
            let Some(sender) = sender else {
                tracing::debug!(request_id = %id, "ACP response for an unknown request");
                return;
            };
            let result = match message.remove("error") {
                Some(error) if !error.is_null() => Err(AcpRequestError::from_wire(&error).into()),
                _ => Ok(message.remove("result").unwrap_or(Value::Null)),
            };
            let _ = sender.send(result);
        }
        (None, None) => {
            tracing::debug!("ACP message with neither a method nor an id was ignored");
        }
    }
}

/// Keeps the newest notifications that fit both limits, always including the latest.
fn buffer_notification(state: &mut State, notification: IncomingNotification, json_length: usize) {
    state.buffered.push_back(BufferedNotification {
        notification,
        json_length,
    });
    state.buffered_length += json_length;
    while state.buffered.len() > 1
        && (state.buffered.len() > MAX_BUFFERED_RAW_NOTIFICATIONS
            || state.buffered_length > MAX_BUFFERED_RAW_NOTIFICATION_JSON_LENGTH)
    {
        if let Some(dropped) = state.buffered.pop_front() {
            state.buffered_length -= dropped.json_length;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, split, AsyncReadExt, DuplexStream};

    struct Peer {
        reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
        writer: tokio::io::WriteHalf<DuplexStream>,
    }

    impl Peer {
        async fn read(&mut self) -> Value {
            let mut line = String::new();
            self.reader.read_line(&mut line).await.unwrap();
            serde_json::from_str(&line).unwrap()
        }

        async fn write(&mut self, value: Value) {
            self.writer
                .write_all(format!("{value}\n").as_bytes())
                .await
                .unwrap();
        }
    }

    fn connect() -> (AcpConnection, Peer) {
        let (client, agent) = duplex(1 << 20);
        let (client_read, client_write) = split(client);
        let (agent_read, agent_write) = split(agent);
        let connection =
            AcpConnection::spawn(client_read, client_write, ConnectionOptions::default());
        (
            connection,
            Peer {
                reader: BufReader::new(agent_read),
                writer: agent_write,
            },
        )
    }

    #[tokio::test]
    async fn request_response_round_trip() {
        let (connection, mut peer) = connect();
        let call = tokio::spawn({
            let connection = connection.clone();
            async move {
                connection
                    .request("initialize", json!({"protocolVersion": 2}))
                    .await
            }
        });
        let request = peer.read().await;
        assert_eq!(request["method"], "initialize");
        assert_eq!(request["id"], json!(RPC_REQUEST_ID_START));
        peer.write(json!({"jsonrpc": "2.0", "id": request["id"], "result": {"ok": true}}))
            .await;
        assert_eq!(call.await.unwrap().unwrap(), json!({"ok": true}));
    }

    #[tokio::test]
    async fn error_response_carries_code_and_method() {
        let (connection, mut peer) = connect();
        let call = tokio::spawn({
            let connection = connection.clone();
            async move { connection.request("session/new", json!({})).await }
        });
        let request = peer.read().await;
        peer.write(json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32000, "message": "auth"}}))
            .await;
        let error = call.await.unwrap().unwrap_err();
        assert!(error.is_auth_required());
        assert_eq!(
            error.as_request().unwrap().method.as_deref(),
            Some("session/new")
        );
    }

    #[tokio::test]
    async fn notifications_keep_fifo_order_with_requests() {
        let (connection, mut peer) = connect();
        let first = tokio::spawn({
            let connection = connection.clone();
            async move { connection.request("session/prompt", json!({})).await }
        });
        let request = peer.read().await;
        connection
            .notify("session/cancel", json!({"sessionId": "s"}))
            .await
            .unwrap();
        let cancel = peer.read().await;
        assert_eq!(request["method"], "session/prompt");
        assert_eq!(cancel["method"], "session/cancel");
        assert!(cancel.get("id").is_none());
        drop(first);
    }

    #[tokio::test]
    async fn incoming_requests_are_answered_and_failures_do_not_leak() {
        let (connection, mut peer) = connect();
        connection.set_request_handler(Arc::new(|request| {
            Box::pin(async move {
                match request.method.as_str() {
                    "ok" => Ok(json!({"echo": request.params})),
                    "leak" => Err(AcpError::transport("/home/secret")),
                    other => Err(AcpRequestError::method_not_found(other).into()),
                }
            })
        }));
        peer.write(json!({"jsonrpc": "2.0", "id": "a", "method": "ok", "params": [1]}))
            .await;
        assert_eq!(
            peer.read().await,
            json!({"jsonrpc": "2.0", "id": "a", "result": {"echo": [1]}})
        );
        peer.write(json!({"jsonrpc": "2.0", "id": 7, "method": "leak"}))
            .await;
        let response = peer.read().await;
        assert_eq!(
            response["error"],
            json!({"code": -32603, "message": "Internal error"})
        );
        peer.write(json!({"jsonrpc": "2.0", "id": 8, "method": "nope"}))
            .await;
        assert_eq!(peer.read().await["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn buffered_notifications_are_bounded_and_flushed_in_order() {
        let (connection, mut peer) = connect();
        for index in 0..40 {
            peer.write(
                json!({"jsonrpc": "2.0", "method": "session/update", "params": {"n": index}}),
            )
            .await;
        }
        // A request round trip proves the reader has consumed every notification.
        connection.set_request_handler(Arc::new(|_| Box::pin(async { Ok(Value::Null) })));
        peer.write(json!({"jsonrpc": "2.0", "id": 1, "method": "sync"}))
            .await;
        peer.read().await;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        connection
            .set_notification_handler(Arc::new(move |notification| {
                let sink = sink.clone();
                Box::pin(async move {
                    sink.lock()
                        .unwrap()
                        .push(notification.params["n"].as_u64().unwrap());
                })
            }))
            .await;
        assert_eq!(*seen.lock().unwrap(), (8..40).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn malformed_line_terminates_and_fails_pending() {
        let (connection, mut peer) = connect();
        let call = tokio::spawn({
            let connection = connection.clone();
            async move { connection.request("initialize", json!({})).await }
        });
        peer.read().await;
        peer.writer.write_all(b"not json\n").await.unwrap();
        assert!(matches!(
            call.await.unwrap(),
            Err(AcpError::ProtocolParse { .. })
        ));
        assert!(matches!(
            connection.terminated().await,
            AcpError::ProtocolParse { .. }
        ));
        assert!(connection.notify("x", Value::Null).await.is_err());
    }

    #[tokio::test]
    async fn end_of_input_terminates() {
        let (connection, peer) = connect();
        drop(peer);
        assert!(matches!(
            connection.terminated().await,
            AcpError::InputStreamEnded
        ));
        assert!(matches!(
            connection.request("x", Value::Null).await,
            Err(AcpError::InputStreamEnded)
        ));
    }

    #[tokio::test]
    async fn string_and_number_ids_do_not_collide() {
        let (connection, mut peer) = connect();
        let call = tokio::spawn({
            let connection = connection.clone();
            async move { connection.request("a", Value::Null).await }
        });
        let request = peer.read().await;
        let id = request["id"].as_u64().unwrap();
        // A string response with the same digits is not this request's response.
        peer.write(json!({"jsonrpc": "2.0", "id": id.to_string(), "result": "wrong"}))
            .await;
        peer.write(json!({"jsonrpc": "2.0", "id": id, "result": "right"}))
            .await;
        assert_eq!(call.await.unwrap().unwrap(), json!("right"));
        let mut rest = Vec::new();
        connection.close(AcpError::transport("done"));
        let _ = peer.reader.read_to_end(&mut rest).await;
    }
}
