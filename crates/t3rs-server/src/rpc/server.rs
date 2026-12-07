//! The websocket RPC engine: routes requests to handlers and runs them with
//! per-request cancellation, stream flow control and scope authorization.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, Notify};

use super::authorization::{AuthorizationFailure, RpcAuthorizer};
use super::message::{Exit, FromClient, FromServer, Request, RequestId};
use super::output_window::{window_kind_for, StreamFlow};

/// Values a stream hands over in one chunk at most.
const MAX_CHUNK_VALUES: usize = 64;

/// How a handler fails.
#[derive(Debug, Clone, PartialEq)]
pub enum RpcError {
    /// A typed error declared by the RPC, already encoded.
    Fail(Value),
    /// An unexpected failure; ends this request only.
    Die(Value),
}

impl RpcError {
    pub fn fail(error: impl Serialize) -> Self {
        match serde_json::to_value(error) {
            Ok(value) => Self::Fail(value),
            Err(error) => Self::die(format!("Failed to encode RPC error: {error}")),
        }
    }
    pub fn die(message: impl Into<String>) -> Self {
        Self::Die(Value::String(message.into()))
    }
}

/// What a handler produces.
pub enum RpcReply {
    Value(Value),
    /// A void success.
    Void,
    Stream(BoxStream<'static, Result<Value, RpcError>>),
}

impl RpcReply {
    pub fn value(value: impl Serialize) -> Result<Self, RpcError> {
        serde_json::to_value(value)
            .map(Self::Value)
            .map_err(|error| RpcError::die(format!("Failed to encode response: {error}")))
    }
}

/// Decodes a request payload into its contract type.
pub fn decode_payload<T: DeserializeOwned>(payload: Value) -> Result<T, RpcError> {
    serde_json::from_value(payload).map_err(|error| RpcError::die(error.to_string()))
}

/// Per-call facts handed to a handler.
#[derive(Debug, Clone)]
pub struct RpcCall<C> {
    pub connection: Arc<C>,
    pub method: Arc<str>,
    pub request_id: RequestId,
    pub headers: Vec<(String, String)>,
}

#[async_trait]
pub trait RpcHandler<C>: Send + Sync {
    async fn call(&self, call: RpcCall<C>, payload: Value) -> Result<RpcReply, RpcError>;
}

#[async_trait]
impl<C, F, Fut> RpcHandler<C> for F
where
    C: Send + Sync + 'static,
    F: Fn(RpcCall<C>, Value) -> Fut + Send + Sync,
    Fut: std::future::Future<Output = Result<RpcReply, RpcError>> + Send,
{
    async fn call(&self, call: RpcCall<C>, payload: Value) -> Result<RpcReply, RpcError> {
        self(call, payload).await
    }
}

/// A handler was registered for a method the contract does not declare.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{method} is not a declared websocket RPC")]
pub struct UnknownRpcMethod {
    pub method: String,
}

/// The handlers the server serves, keyed by method.
pub struct RpcRouter<C> {
    handlers: HashMap<&'static str, Arc<dyn RpcHandler<C>>>,
}

impl<C> Default for RpcRouter<C> {
    fn default() -> Self {
        Self {
            handlers: HashMap::new(),
        }
    }
}

impl<C: Send + Sync + 'static> RpcRouter<C> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers the handler of a declared method, replacing any earlier one.
    pub fn register(
        &mut self,
        method: &str,
        handler: impl RpcHandler<C> + 'static,
    ) -> Result<&mut Self, UnknownRpcMethod> {
        let descriptor = t3rs_contracts::WS_RPCS
            .iter()
            .find(|rpc| rpc.method == method)
            .ok_or_else(|| UnknownRpcMethod {
                method: method.to_owned(),
            })?;
        self.handlers.insert(descriptor.method, Arc::new(handler));
        Ok(self)
    }

    /// Adds every handler of `other`, which win over existing ones.
    pub fn merge(&mut self, other: RpcRouter<C>) -> &mut Self {
        self.handlers.extend(other.handlers);
        self
    }

    pub fn has(&self, method: &str) -> bool {
        self.handlers.contains_key(method)
    }

    /// Declared methods no handler serves yet.
    pub fn unserved_methods(&self) -> Vec<&'static str> {
        t3rs_contracts::WS_RPCS
            .iter()
            .map(|rpc| rpc.method)
            .filter(|m| !self.handlers.contains_key(m))
            .collect()
    }
}

/// Runs once after an authorized request succeeds; for a stream, when it completes.
pub type OnAuthorized = Arc<dyn Fn(&str, &Value) + Send + Sync>;

#[derive(Clone)]
pub struct RpcConnectionOptions {
    pub authorizer: RpcAuthorizer,
    pub ack_window: usize,
    pub on_authorized: Option<OnAuthorized>,
}

struct ActiveRequest {
    cancel: Arc<Notify>,
    flow: Arc<StreamFlow>,
    task: tokio::task::AbortHandle,
}

#[derive(Default)]
struct ConnectionState {
    requests: HashMap<String, ActiveRequest>,
    ended: bool,
    closed: bool,
}

struct Shared<C> {
    router: Arc<RpcRouter<C>>,
    context: Arc<C>,
    options: RpcConnectionOptions,
    outgoing: mpsc::Sender<FromServer>,
    state: Mutex<ConnectionState>,
    finished: Notify,
    notifications: AtomicU64,
}

/// The server side of one client connection.
///
/// Responses are written to the channel given at construction; the caller
/// owns the socket. Dropping the connection cancels every running request.
pub struct RpcConnection<C> {
    shared: Arc<Shared<C>>,
}

impl<C: Send + Sync + 'static> RpcConnection<C> {
    pub fn new(
        router: Arc<RpcRouter<C>>,
        context: Arc<C>,
        options: RpcConnectionOptions,
        outgoing: mpsc::Sender<FromServer>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                router,
                context,
                options,
                outgoing,
                state: Mutex::new(ConnectionState::default()),
                finished: Notify::new(),
                notifications: AtomicU64::new(0),
            }),
        }
    }

    /// Handles one text frame from the client.
    pub async fn handle_frame(&self, text: &str) {
        let shared = &self.shared;
        let next_notification = || {
            let n = shared.notifications.fetch_add(1, Ordering::Relaxed);
            RequestId::String(format!("@effect/rpc/notification/{n}"))
        };
        match FromClient::decode_frame(text, next_notification) {
            Ok(messages) => {
                for message in messages {
                    match message {
                        Ok(message) => self.handle(message).await,
                        Err(error) => self.send_defect(error.to_string()).await,
                    }
                }
            }
            Err(error) => self.send_defect(error.to_string()).await,
        }
    }

    async fn send(&self, message: FromServer) {
        let _ = self.shared.outgoing.send(message).await;
    }

    async fn send_defect(&self, defect: String) {
        self.send(FromServer::Defect {
            defect: Value::String(defect),
        })
        .await;
    }

    /// Handles one decoded client message.
    pub async fn handle(&self, message: FromClient) {
        match message {
            FromClient::Ping => self.send(FromServer::Pong).await,
            FromClient::Request(request) => self.handle_request(request).await,
            FromClient::Ack { request_id } => {
                let flow = self
                    .shared
                    .state
                    .lock()
                    .expect("state")
                    .requests
                    .get(&request_id.key())
                    .map(|r| r.flow.clone());
                if let Some(flow) = flow {
                    flow.ack();
                }
            }
            FromClient::Interrupt { request_id } => {
                let cancel = self
                    .shared
                    .state
                    .lock()
                    .expect("state")
                    .requests
                    .get(&request_id.key())
                    .map(|r| r.cancel.clone());
                match cancel {
                    // The request task answers with the interrupt exit itself.
                    Some(cancel) => cancel.notify_one(),
                    None => {
                        self.send(FromServer::Exit {
                            request_id,
                            exit: Exit::interrupt(),
                        })
                        .await
                    }
                }
            }
            FromClient::Eof => {
                let done = {
                    let mut state = self.shared.state.lock().expect("state");
                    state.ended = true;
                    state.requests.is_empty()
                };
                if done {
                    self.shared.finished.notify_one();
                }
            }
        }
    }

    async fn handle_request(&self, request: Request) {
        let shared = &self.shared;
        let key = request.id.key();
        {
            let state = shared.state.lock().expect("state");
            if state.ended || state.closed || state.requests.contains_key(&key) {
                return;
            }
        }
        let Some(handler) = shared.router.handlers.get(request.tag.as_str()).cloned() else {
            if request.is_notification {
                tracing::debug!(tag = %request.tag, "dropped RPC notification: unknown request tag");
            } else {
                let exit = Exit::die(format!("Unknown request tag: {}", request.tag));
                self.send(FromServer::Exit {
                    request_id: request.id,
                    exit,
                })
                .await;
            }
            return;
        };
        let cancel = Arc::new(Notify::new());
        let flow = Arc::new(StreamFlow::new(
            window_kind_for(&request.tag),
            shared.options.ack_window,
        ));
        let task_shared = shared.clone();
        let (task_cancel, task_flow, task_key) = (cancel.clone(), flow.clone(), key.clone());
        // The entry must exist before the task can finish and remove it.
        let mut state = shared.state.lock().expect("state");
        let task = tokio::spawn(async move {
            run_request(&task_shared, handler, request, &task_cancel, &task_flow).await;
            let done = {
                let mut state = task_shared.state.lock().expect("state");
                state.requests.remove(&task_key);
                state.ended && state.requests.is_empty()
            };
            if done {
                task_shared.finished.notify_one();
            }
        });
        state.requests.insert(
            key,
            ActiveRequest {
                cancel,
                flow,
                task: task.abort_handle(),
            },
        );
    }

    /// Resolves once the client sent Eof and every request has finished.
    pub async fn finished(&self) {
        loop {
            let notified = self.shared.finished.notified();
            {
                let state = self.shared.state.lock().expect("state");
                if state.ended && state.requests.is_empty() {
                    return;
                }
            }
            notified.await;
        }
    }

    /// Number of requests still running.
    pub fn active_requests(&self) -> usize {
        self.shared.state.lock().expect("state").requests.len()
    }

    /// Cancels every running request without replying, as on disconnect.
    pub fn disconnect(&self) {
        let mut state = self.shared.state.lock().expect("state");
        state.closed = true;
        for (_, request) in state.requests.drain() {
            request.task.abort();
        }
    }
}

impl<C> Drop for RpcConnection<C> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.closed = true;
            for (_, request) in state.requests.drain() {
                request.task.abort();
            }
        }
    }
}

async fn run_request<C: Send + Sync + 'static>(
    shared: &Arc<Shared<C>>,
    handler: Arc<dyn RpcHandler<C>>,
    request: Request,
    cancel: &Notify,
    flow: &StreamFlow,
) {
    let Request {
        id,
        tag,
        payload,
        headers,
        is_notification,
        discard,
    } = request;
    let silent = is_notification || discard;
    let respond = |exit: Exit| {
        let message = FromServer::Exit {
            request_id: id.clone(),
            exit,
        };
        async move {
            let _ = shared.outgoing.send(message).await;
        }
    };
    let acknowledged = std::sync::atomic::AtomicBool::new(false);

    let work = async {
        match shared.options.authorizer.authorize(&tag, &payload) {
            Ok(()) => {}
            Err(AuthorizationFailure::MissingScope(error)) => return Err(RpcError::fail(error)),
            Err(AuthorizationFailure::Undeclared(error)) => {
                return Err(RpcError::die(error.to_string()))
            }
        }
        if discard {
            // Acknowledged once authorized and about to start; nothing else is ever sent.
            respond(Exit::void()).await;
            acknowledged.store(true, Ordering::Relaxed);
        }
        let observed = shared
            .options
            .on_authorized
            .as_ref()
            .map(|_| payload.clone());
        let call = RpcCall {
            connection: shared.context.clone(),
            method: Arc::from(tag.as_str()),
            request_id: id.clone(),
            headers,
        };
        let value = match handler.call(call, payload).await? {
            RpcReply::Value(value) => Some(value),
            RpcReply::Void => None,
            RpcReply::Stream(stream) => {
                let mut chunks = stream.ready_chunks(MAX_CHUNK_VALUES);
                while let Some(batch) = chunks.next().await {
                    let mut values = Vec::with_capacity(batch.len());
                    let mut failure = None;
                    for item in batch {
                        match item {
                            Ok(value) => values.push(value),
                            Err(error) => {
                                failure = Some(error);
                                break;
                            }
                        }
                    }
                    if !values.is_empty() && !silent {
                        let wait = flow.record_chunk(&values);
                        let chunk = FromServer::Chunk {
                            request_id: id.clone(),
                            values,
                        };
                        if shared.outgoing.send(chunk).await.is_err() {
                            return Err(RpcError::die("connection closed"));
                        }
                        if wait {
                            flow.wait_open().await;
                        }
                    }
                    if let Some(error) = failure {
                        return Err(error);
                    }
                }
                None
            }
        };
        if let (Some(on_authorized), Some(payload)) = (&shared.options.on_authorized, observed) {
            on_authorized(&tag, &payload);
        }
        Ok(value)
    };

    let exit = tokio::select! {
        biased;
        _ = cancel.notified() => Exit::interrupt(),
        result = work => match result {
            Ok(Some(value)) => Exit::success(value),
            Ok(None) => Exit::void(),
            Err(RpcError::Fail(error)) => Exit::fail(error),
            Err(RpcError::Die(defect)) => {
                tracing::warn!(method = %tag, %defect, "RPC request failed with a defect");
                Exit::Failure { cause: vec![super::message::CauseEntry::Die { defect }] }
            }
        },
    };
    if !is_notification && !acknowledged.load(Ordering::Relaxed) {
        respond(exit).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use serde_json::json;
    use t3rs_contracts::AuthEnvironmentScope as Scope;

    struct Ctx;

    fn all_scopes() -> RpcAuthorizer {
        RpcAuthorizer::new(Scope::KNOWN.iter().map(|scope| Scope::from(*scope)))
    }

    fn connect(
        router: RpcRouter<Ctx>,
        authorizer: RpcAuthorizer,
        ack_window: usize,
    ) -> (RpcConnection<Ctx>, mpsc::Receiver<FromServer>) {
        let (tx, rx) = mpsc::channel(64);
        let options = RpcConnectionOptions {
            authorizer,
            ack_window,
            on_authorized: None,
        };
        (
            RpcConnection::new(Arc::new(router), Arc::new(Ctx), options, tx),
            rx,
        )
    }

    fn request(id: &str, tag: &str, payload: Value) -> String {
        json!({"_tag":"Request","id":id,"tag":tag,"payload":payload,"headers":[]}).to_string()
    }

    fn router() -> RpcRouter<Ctx> {
        let mut router = RpcRouter::new();
        router
            .register(
                "server.probe",
                |_call: RpcCall<Ctx>, payload: Value| async move {
                    Ok(RpcReply::Value(json!({"echo": payload})))
                },
            )
            .unwrap();
        router
            .register(
                "server.getConfig",
                |_call: RpcCall<Ctx>, _payload: Value| async move {
                    Err::<RpcReply, _>(RpcError::Fail(json!({"_tag":"Boom"})))
                },
            )
            .unwrap();
        router
            .register(
                "server.getNpmRelease",
                |_call: RpcCall<Ctx>, _payload: Value| async move {
                    futures::future::pending::<()>().await;
                    Ok(RpcReply::Void)
                },
            )
            .unwrap();
        router
            .register(
                "subscribeServerLifecycle",
                |_call: RpcCall<Ctx>, _payload: Value| async move {
                    let items = (0..3).map(|n| Ok(json!(n)));
                    // `then` with a yield keeps each value in its own chunk.
                    let stream = stream::iter(items).then(|item| async move {
                        tokio::task::yield_now().await;
                        item
                    });
                    Ok(RpcReply::Stream(stream.boxed()))
                },
            )
            .unwrap();
        router
    }

    #[test]
    fn rejects_undeclared_methods() {
        let mut router = RpcRouter::<Ctx>::new();
        let result = router.register("nope", |_c: RpcCall<Ctx>, _p: Value| async {
            Ok(RpcReply::Void)
        });
        assert!(result.is_err());
        assert_eq!(
            router.unserved_methods().len(),
            t3rs_contracts::WS_RPCS.len()
        );
    }

    #[tokio::test]
    async fn answers_pings_requests_and_typed_failures() {
        let (connection, mut rx) = connect(router(), all_scopes(), 1);
        connection.handle_frame(r#"{"_tag":"Ping"}"#).await;
        assert_eq!(rx.recv().await, Some(FromServer::Pong));

        connection
            .handle_frame(&request("1", "server.probe", json!({"a":1})))
            .await;
        assert_eq!(
            rx.recv().await,
            Some(FromServer::Exit {
                request_id: "1".into(),
                exit: Exit::success(json!({"echo":{"a":1}}))
            })
        );

        connection
            .handle_frame(&request("2", "server.getConfig", json!({})))
            .await;
        assert_eq!(
            rx.recv().await,
            Some(FromServer::Exit {
                request_id: "2".into(),
                exit: Exit::fail(json!({"_tag":"Boom"}))
            })
        );
    }

    #[tokio::test]
    async fn unknown_tags_die_per_request_and_bad_frames_are_defects() {
        let (connection, mut rx) = connect(router(), all_scopes(), 1);
        connection
            .handle_frame(&request("1", "nope", json!({})))
            .await;
        assert_eq!(
            rx.recv().await,
            Some(FromServer::Exit {
                request_id: "1".into(),
                exit: Exit::die("Unknown request tag: nope")
            })
        );
        connection
            .handle_frame(r#"{"_tag":"Request","id":{},"tag":"server.probe"}"#)
            .await;
        assert!(matches!(rx.recv().await, Some(FromServer::Defect { .. })));
        connection.handle_frame("not json").await;
        assert!(matches!(rx.recv().await, Some(FromServer::Defect { .. })));
    }

    #[tokio::test]
    async fn missing_scope_fails_with_the_typed_error_before_the_handler_runs() {
        let (connection, mut rx) = connect(router(), RpcAuthorizer::new([]), 1);
        connection
            .handle_frame(&request("1", "server.probe", json!({})))
            .await;
        let Some(FromServer::Exit {
            exit: Exit::Failure { cause },
            ..
        }) = rx.recv().await
        else {
            panic!()
        };
        let [super::super::message::CauseEntry::Fail { error }] = cause.as_slice() else {
            panic!()
        };
        assert_eq!(error["_tag"], "EnvironmentAuthorizationError");
        assert_eq!(error["requiredScope"], "orchestration:read");
    }

    #[tokio::test]
    async fn streams_wait_for_acks_then_exit() {
        let (connection, mut rx) = connect(router(), all_scopes(), 1);
        connection
            .handle_frame(&request("s", "subscribeServerLifecycle", json!({})))
            .await;
        for n in 0..3 {
            assert_eq!(
                rx.recv().await,
                Some(FromServer::Chunk {
                    request_id: "s".into(),
                    values: vec![json!(n)]
                })
            );
            // Nothing more arrives until the chunk is acknowledged.
            tokio::task::yield_now().await;
            assert!(rx.try_recv().is_err());
            connection
                .handle_frame(r#"{"_tag":"Ack","requestId":"s"}"#)
                .await;
        }
        assert_eq!(
            rx.recv().await,
            Some(FromServer::Exit {
                request_id: "s".into(),
                exit: Exit::void()
            })
        );
    }

    #[tokio::test]
    async fn negotiated_window_lets_streams_run_ahead() {
        let (connection, mut rx) = connect(router(), all_scopes(), 4);
        connection
            .handle_frame(&request("s", "subscribeServerLifecycle", json!({})))
            .await;
        for _ in 0..3 {
            assert!(matches!(rx.recv().await, Some(FromServer::Chunk { .. })));
        }
        assert!(matches!(rx.recv().await, Some(FromServer::Exit { .. })));
    }

    #[tokio::test]
    async fn interrupt_cancels_and_reports_an_interrupt_exit() {
        let (connection, mut rx) = connect(router(), all_scopes(), 1);
        connection
            .handle_frame(&request("1", "server.getNpmRelease", json!({})))
            .await;
        // A duplicate id for a running request is ignored.
        connection
            .handle_frame(&request("1", "server.probe", json!({})))
            .await;
        assert_eq!(connection.active_requests(), 1);
        connection
            .handle_frame(r#"{"_tag":"Interrupt","requestId":"1"}"#)
            .await;
        assert_eq!(
            rx.recv().await,
            Some(FromServer::Exit {
                request_id: "1".into(),
                exit: Exit::interrupt()
            })
        );
        connection
            .handle_frame(r#"{"_tag":"Interrupt","requestId":"gone"}"#)
            .await;
        assert_eq!(
            rx.recv().await,
            Some(FromServer::Exit {
                request_id: "gone".into(),
                exit: Exit::interrupt()
            })
        );
    }

    #[tokio::test]
    async fn notifications_get_no_reply_and_discards_are_acknowledged_once() {
        let (connection, mut rx) = connect(router(), all_scopes(), 1);
        connection
            .handle_frame(r#"{"_tag":"Request","id":"","tag":"server.probe","payload":{},"isNotification":true}"#)
            .await;
        connection
            .handle_frame(r#"{"_tag":"Request","id":"d","tag":"server.getConfig","payload":{},"discard":true}"#)
            .await;
        // Only the acknowledgement of the discarded call arrives, not its failure.
        assert_eq!(
            rx.recv().await,
            Some(FromServer::Exit {
                request_id: "d".into(),
                exit: Exit::void()
            })
        );
        connection.handle_frame(r#"{"_tag":"Eof"}"#).await;
        connection.finished().await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn eof_waits_for_running_requests_and_refuses_new_ones() {
        let (connection, mut rx) = connect(router(), all_scopes(), 1);
        connection
            .handle_frame(&request("1", "server.getNpmRelease", json!({})))
            .await;
        connection.handle_frame(r#"{"_tag":"Eof"}"#).await;
        connection
            .handle_frame(&request("2", "server.probe", json!({})))
            .await;
        assert_eq!(connection.active_requests(), 1);
        connection
            .handle_frame(r#"{"_tag":"Interrupt","requestId":"1"}"#)
            .await;
        connection.finished().await;
        assert!(matches!(rx.recv().await, Some(FromServer::Exit { .. })));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn on_authorized_runs_after_success_only() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let (tx, mut rx) = mpsc::channel(8);
        let options = RpcConnectionOptions {
            authorizer: all_scopes(),
            ack_window: 1,
            on_authorized: Some(Arc::new(move |method: &str, _payload: &Value| {
                sink.lock().unwrap().push(method.to_owned())
            })),
        };
        let connection = RpcConnection::new(Arc::new(router()), Arc::new(Ctx), options, tx);
        connection
            .handle_frame(&request("1", "server.probe", json!({})))
            .await;
        connection
            .handle_frame(&request("2", "server.getConfig", json!({})))
            .await;
        rx.recv().await;
        rx.recv().await;
        assert_eq!(*seen.lock().unwrap(), vec!["server.probe".to_owned()]);
    }

    #[tokio::test]
    async fn disconnect_cancels_without_replying() {
        let (connection, mut rx) = connect(router(), all_scopes(), 1);
        connection
            .handle_frame(&request("1", "server.getNpmRelease", json!({})))
            .await;
        connection.disconnect();
        assert_eq!(connection.active_requests(), 0);
        drop(connection);
        assert_eq!(rx.recv().await, None);
    }
}
