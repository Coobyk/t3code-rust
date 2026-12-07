//! ACP client façade: one API over ACP v1 and v2 agents.
//!
//! The generation is decided by the shape of the `initialize` response.
//! Requests are translated on the way out and responses, notifications and
//! agent requests are normalized on the way in (see [`crate::compat`]).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::oneshot;

use crate::compat::{self, methods};
use crate::errors::{AcpError, AcpRequestError, AcpResult};
use crate::protocol::{
    AcpConnection, BoxFuture, ConnectionOptions, IncomingNotification, IncomingRequest,
};

/// Notifications held for a handler that is not registered yet.
const MAX_PENDING_NOTIFICATIONS: usize = 1024;

#[derive(Debug, Clone)]
pub struct RequestContext {
    /// Collision-free identity of the JSON-RPC request.
    pub request_id: String,
    pub method: String,
}

pub type ClientRequestHandler =
    Arc<dyn Fn(Value, RequestContext) -> BoxFuture<AcpResult<Value>> + Send + Sync>;
pub type ClientNotificationHandler = Arc<dyn Fn(Value) -> BoxFuture<AcpResult<()>> + Send + Sync>;
pub type UnknownExtRequestHandler =
    Arc<dyn Fn(String, Value, RequestContext) -> BoxFuture<AcpResult<Value>> + Send + Sync>;
pub type UnknownExtNotificationHandler =
    Arc<dyn Fn(String, Value) -> BoxFuture<AcpResult<()>> + Send + Sync>;
pub type SessionUpdateTransform = Arc<dyn Fn(Value) -> Value + Send + Sync>;

/// Requests an agent may send to the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientRequest {
    RequestPermission,
    Elicitation,
    McpConnect,
    McpMessage,
    McpDisconnect,
    ReadTextFile,
    WriteTextFile,
    CreateTerminal,
    TerminalOutput,
    TerminalWaitForExit,
    TerminalKill,
    TerminalRelease,
}

impl ClientRequest {
    fn from_method(method: &str) -> Option<Self> {
        Some(match method {
            methods::SESSION_REQUEST_PERMISSION => Self::RequestPermission,
            methods::ELICITATION_CREATE
            | methods::V1_SESSION_ELICITATION
            | methods::V1_UNSTABLE_SESSION_ELICITATION => Self::Elicitation,
            methods::MCP_CONNECT => Self::McpConnect,
            methods::MCP_MESSAGE => Self::McpMessage,
            methods::MCP_DISCONNECT => Self::McpDisconnect,
            methods::V1_FS_READ_TEXT_FILE => Self::ReadTextFile,
            methods::V1_FS_WRITE_TEXT_FILE => Self::WriteTextFile,
            methods::V1_TERMINAL_CREATE => Self::CreateTerminal,
            methods::V1_TERMINAL_OUTPUT => Self::TerminalOutput,
            methods::V1_TERMINAL_WAIT_FOR_EXIT => Self::TerminalWaitForExit,
            methods::V1_TERMINAL_KILL => Self::TerminalKill,
            methods::V1_TERMINAL_RELEASE => Self::TerminalRelease,
            _ => return None,
        })
    }
}

#[derive(Default)]
struct Buffered {
    handlers: Vec<ClientNotificationHandler>,
    pending: VecDeque<Value>,
}

#[derive(Default)]
struct State {
    generation: Option<u8>,
    session_delete_supported: bool,
    prompt_completions: HashMap<String, (u64, oneshot::Sender<AcpResult<Value>>)>,
    next_prompt_token: u64,
    core_handlers: HashMap<ClientRequest, ClientRequestHandler>,
    ext_request_handlers: HashMap<String, ClientRequestHandler>,
    ext_notification_handlers: HashMap<String, ClientNotificationHandler>,
    unknown_ext_request: Option<UnknownExtRequestHandler>,
    unknown_ext_notification: Option<UnknownExtNotificationHandler>,
    session_update: Buffered,
    elicitation_complete: Buffered,
    mcp_notification: Option<ClientNotificationHandler>,
}

#[derive(Default, Clone)]
pub struct AcpClientOptions {
    pub connection: ConnectionOptions,
    pub transform_session_update: Option<SessionUpdateTransform>,
}

struct Inner {
    connection: AcpConnection,
    state: Mutex<State>,
    transform_session_update: Option<SessionUpdateTransform>,
    /// Keeps notification delivery and late handler registration in order.
    delivery: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct AcpClient {
    inner: Arc<Inner>,
}

impl AcpClient {
    /// Connects over the agent's stdout (`reader`) and stdin (`writer`).
    pub async fn connect<R, W>(reader: R, writer: W, options: AcpClientOptions) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let connection = AcpConnection::spawn(reader, writer, options.connection);
        let inner = Arc::new(Inner {
            connection: connection.clone(),
            state: Mutex::new(State::default()),
            transform_session_update: options.transform_session_update,
            delivery: tokio::sync::Mutex::new(()),
        });
        let weak = Arc::downgrade(&inner);
        connection.set_request_handler(Arc::new({
            let weak = weak.clone();
            move |request| {
                let weak = weak.clone();
                Box::pin(async move {
                    match weak.upgrade() {
                        Some(inner) => inner.handle_request(request).await,
                        None => Err(AcpRequestError::method_not_found(&request.method).into()),
                    }
                })
            }
        }));
        connection
            .set_notification_handler(Arc::new({
                let weak = weak.clone();
                move |notification| {
                    let weak = weak.clone();
                    Box::pin(async move {
                        if let Some(inner) = weak.upgrade() {
                            inner.handle_notification(notification).await;
                        }
                    })
                }
            }))
            .await;
        // A prompt waiting for its idle update must not outlive the connection.
        tokio::spawn({
            let connection = connection.clone();
            async move {
                let error = connection.terminated().await;
                if let Some(inner) = weak.upgrade() {
                    let completions =
                        std::mem::take(&mut inner.state.lock().unwrap().prompt_completions);
                    for (_, (_, sender)) in completions {
                        let _ = sender.send(Err(error.clone()));
                    }
                }
            }
        });
        Self { inner }
    }

    pub fn connection(&self) -> &AcpConnection {
        &self.inner.connection
    }

    /// 1 or 2 once `initialize` has answered.
    pub fn protocol_generation(&self) -> Option<u8> {
        self.inner.state.lock().unwrap().generation
    }

    fn is_v1(&self) -> bool {
        self.protocol_generation() == Some(1)
    }

    async fn call(&self, method: &str, params: Value) -> AcpResult<Value> {
        self.inner.connection.request(method, params).await
    }

    // --- agent methods -------------------------------------------------

    pub async fn initialize(&self, payload: Value) -> AcpResult<Value> {
        let request = compat::to_negotiating_initialize_request(&payload);
        let response = self.call(methods::INITIALIZE, request).await?;
        let is_v2 = compat::is_v2_initialize_response(&response);
        let normalized = if is_v2 {
            compat::normalize_initialize_response(&response)
        } else {
            response
        };
        let mut state = self.inner.state.lock().unwrap();
        state.generation = Some(if is_v2 { 2 } else { 1 });
        state.session_delete_supported =
            compat::present(normalized.pointer("/agentCapabilities/sessionCapabilities/delete"));
        Ok(normalized)
    }

    pub async fn authenticate(&self, payload: Value) -> AcpResult<Value> {
        let method = if self.is_v1() {
            methods::V1_AUTHENTICATE
        } else {
            methods::AUTH_LOGIN
        };
        self.call(method, payload).await
    }

    pub async fn logout(&self, payload: Value) -> AcpResult<Value> {
        let method = if self.is_v1() {
            methods::V1_LOGOUT
        } else {
            methods::AUTH_LOGOUT
        };
        self.call(method, payload).await
    }

    pub async fn create_session(&self, payload: Value) -> AcpResult<Value> {
        if self.is_v1() {
            return self.call(methods::SESSION_NEW, payload).await;
        }
        let response = self
            .call(
                methods::SESSION_NEW,
                compat::to_v2_session_request(&payload),
            )
            .await?;
        Ok(compat::normalize_v2_session_setup_response(&response))
    }

    /// `session/load` on v1. v2 removed it and expresses replay with
    /// `session/resume` and `replayFrom`.
    pub async fn load_session(&self, payload: Value) -> AcpResult<Value> {
        if self.is_v1() {
            return self.call(methods::V1_SESSION_LOAD, payload).await;
        }
        let request = compat::to_v2_resume_request(&payload, Some(json!({ "type": "start" })));
        let response = self.call(methods::SESSION_RESUME, request).await?;
        Ok(compat::normalize_v2_session_setup_response(&response))
    }

    pub async fn resume_session(&self, payload: Value) -> AcpResult<Value> {
        if self.is_v1() {
            return self.call(methods::SESSION_RESUME, payload).await;
        }
        let replay_from = payload.get("replayFrom").cloned();
        let request = compat::to_v2_resume_request(&payload, replay_from);
        let response = self.call(methods::SESSION_RESUME, request).await?;
        Ok(compat::normalize_v2_session_setup_response(&response))
    }

    pub async fn fork_session(&self, payload: Value) -> AcpResult<Value> {
        if self.is_v1() {
            return self.call(methods::SESSION_FORK, payload).await;
        }
        let response = self
            .call(
                methods::SESSION_FORK,
                compat::to_v2_session_request(&payload),
            )
            .await?;
        Ok(compat::normalize_v2_session_setup_response(&response))
    }

    pub async fn list_sessions(&self, payload: Value) -> AcpResult<Value> {
        self.call(methods::SESSION_LIST, payload).await
    }

    pub async fn close_session(&self, payload: Value) -> AcpResult<Value> {
        self.call(methods::SESSION_CLOSE, payload).await
    }

    pub async fn delete_session(&self, payload: Value) -> AcpResult<Value> {
        if !self.inner.state.lock().unwrap().session_delete_supported {
            return Err(AcpRequestError::method_not_found(methods::SESSION_DELETE).into());
        }
        self.call(methods::SESSION_DELETE, payload).await
    }

    async fn v2_only(&self, method: &str, payload: Value) -> AcpResult<Value> {
        if self.is_v1() {
            return Err(AcpRequestError::method_not_found(method).into());
        }
        self.call(method, payload).await
    }

    async fn v1_only(&self, method: &str, payload: Value) -> AcpResult<Value> {
        if !self.is_v1() {
            return Err(AcpRequestError::method_not_found(method).into());
        }
        self.call(method, payload).await
    }

    pub async fn list_providers(&self, payload: Value) -> AcpResult<Value> {
        self.v2_only(methods::PROVIDERS_LIST, payload).await
    }

    pub async fn set_provider(&self, payload: Value) -> AcpResult<Value> {
        self.v2_only(methods::PROVIDERS_SET, payload).await
    }

    pub async fn disable_provider(&self, payload: Value) -> AcpResult<Value> {
        self.v2_only(methods::PROVIDERS_DISABLE, payload).await
    }

    pub async fn set_session_model(&self, payload: Value) -> AcpResult<Value> {
        self.v1_only(methods::V1_SESSION_SET_MODEL, payload).await
    }

    /// ACP v1 only: v2 selects modes through `set_session_config_option`.
    pub async fn set_session_mode(&self, payload: Value) -> AcpResult<Value> {
        self.v1_only(methods::V1_SESSION_SET_MODE, payload).await
    }

    pub async fn set_session_config_option(&self, payload: Value) -> AcpResult<Value> {
        if self.is_v1() {
            return self.call(methods::SESSION_SET_CONFIG_OPTION, payload).await;
        }
        let mut request = payload;
        let kind = if request.get("type").and_then(Value::as_str) == Some("boolean") {
            "boolean"
        } else {
            "id"
        };
        request["type"] = json!(kind);
        let response = self
            .call(methods::SESSION_SET_CONFIG_OPTION, request)
            .await?;
        Ok(json!({
            "configOptions": compat::normalize_config_options(response.get("configOptions")).unwrap_or(json!([])),
        }))
    }

    /// Sends a prompt and waits for the turn to end. On v2 the RPC only
    /// acknowledges the prompt; the turn ends with an idle `state_update`.
    /// `queued` settles when the prompt has been handed to the agent.
    pub async fn prompt(
        &self,
        payload: Value,
        queued: Option<oneshot::Sender<()>>,
    ) -> AcpResult<Value> {
        if self.is_v1() {
            return self
                .inner
                .connection
                .request_with_queued(methods::SESSION_PROMPT, payload, queued)
                .await;
        }
        let session_id = payload
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let (sender, receiver) = oneshot::channel();
        let token = {
            let mut state = self.inner.state.lock().unwrap();
            if state.prompt_completions.contains_key(&session_id) {
                return Err(AcpRequestError::internal_error(Some(&format!(
                    "ACP session '{session_id}' already has an active prompt."
                )))
                .into());
            }
            state.next_prompt_token += 1;
            let token = state.next_prompt_token;
            state
                .prompt_completions
                .insert(session_id.clone(), (token, sender));
            token
        };
        let _cleanup = PromptCleanup {
            inner: &self.inner,
            session_id: &session_id,
            token,
        };
        self.inner
            .connection
            .request_with_queued(methods::SESSION_PROMPT, payload, queued)
            .await?;
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(self
                .inner
                .connection
                .termination()
                .unwrap_or_else(|| AcpError::transport("The ACP prompt was abandoned."))),
        }
    }

    pub async fn cancel(&self, payload: Value) -> AcpResult<()> {
        self.inner
            .connection
            .notify(methods::SESSION_CANCEL, payload)
            .await
    }

    // --- raw access ----------------------------------------------------

    pub async fn request(&self, method: &str, payload: Value) -> AcpResult<Value> {
        self.call(method, payload).await
    }

    pub async fn notify(&self, method: &str, payload: Value) -> AcpResult<()> {
        self.inner.connection.notify(method, payload).await
    }

    // --- handler registration ------------------------------------------

    pub fn handle(&self, request: ClientRequest, handler: ClientRequestHandler) {
        self.inner
            .state
            .lock()
            .unwrap()
            .core_handlers
            .insert(request, handler);
    }

    pub async fn handle_session_update(&self, handler: ClientNotificationHandler) {
        self.register_buffered(handler, |state| &mut state.session_update)
            .await;
    }

    pub async fn handle_elicitation_complete(&self, handler: ClientNotificationHandler) {
        self.register_buffered(handler, |state| &mut state.elicitation_complete)
            .await;
    }

    async fn register_buffered(
        &self,
        handler: ClientNotificationHandler,
        select: impl Fn(&mut State) -> &mut Buffered,
    ) {
        let _delivery = self.inner.delivery.lock().await;
        let (handlers, pending) = {
            let mut state = self.inner.state.lock().unwrap();
            let buffered = select(&mut state);
            buffered.handlers.push(handler);
            (
                buffered.handlers.clone(),
                buffered.pending.drain(..).collect::<Vec<_>>(),
            )
        };
        for notification in pending {
            run_notification_handlers(&handlers, notification).await;
        }
    }

    pub fn handle_mcp_notification(&self, handler: ClientNotificationHandler) {
        self.inner.state.lock().unwrap().mcp_notification = Some(handler);
    }

    pub fn handle_ext_request(&self, method: &str, handler: ClientRequestHandler) {
        self.inner
            .state
            .lock()
            .unwrap()
            .ext_request_handlers
            .insert(method.to_owned(), handler);
    }

    pub fn handle_ext_notification(&self, method: &str, handler: ClientNotificationHandler) {
        self.inner
            .state
            .lock()
            .unwrap()
            .ext_notification_handlers
            .insert(method.to_owned(), handler);
    }

    pub fn handle_unknown_ext_request(&self, handler: UnknownExtRequestHandler) {
        self.inner.state.lock().unwrap().unknown_ext_request = Some(handler);
    }

    pub fn handle_unknown_ext_notification(&self, handler: UnknownExtNotificationHandler) {
        self.inner.state.lock().unwrap().unknown_ext_notification = Some(handler);
    }
}

struct PromptCleanup<'a> {
    inner: &'a Inner,
    session_id: &'a str,
    token: u64,
}

impl Drop for PromptCleanup<'_> {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap();
        if state
            .prompt_completions
            .get(self.session_id)
            .is_some_and(|(token, _)| *token == self.token)
        {
            state.prompt_completions.remove(self.session_id);
        }
    }
}

/// One failing handler must not stop the others or the connection.
async fn run_notification_handlers(handlers: &[ClientNotificationHandler], notification: Value) {
    for handler in handlers {
        if let Err(error) = handler(notification.clone()).await {
            tracing::warn!(%error, "ACP notification handler failed");
        }
    }
}

impl Inner {
    async fn handle_request(&self, request: IncomingRequest) -> AcpResult<Value> {
        let context = RequestContext {
            request_id: request.id.identity(),
            method: request.method.clone(),
        };
        let Some(kind) = ClientRequest::from_method(&request.method) else {
            let (handler, unknown) = {
                let state = self.state.lock().unwrap();
                (
                    state.ext_request_handlers.get(&request.method).cloned(),
                    state.unknown_ext_request.clone(),
                )
            };
            return match (handler, unknown) {
                (Some(handler), _) => handler(request.params, context).await,
                (None, Some(unknown)) => unknown(request.method, request.params, context).await,
                (None, None) => Err(AcpRequestError::method_not_found(&request.method).into()),
            };
        };
        let handler = self.state.lock().unwrap().core_handlers.get(&kind).cloned();
        let Some(handler) = handler else {
            return Err(AcpRequestError::method_not_found(&request.method).into());
        };
        let params = match kind {
            ClientRequest::RequestPermission if request.params.get("toolCall").is_none() => {
                compat::normalize_permission_request(&request.params, &context.request_id)
            }
            _ => request.params,
        };
        let result = handler(params, context).await?;
        Ok(match kind {
            // Native ACP v1 agents expect the older nested elicitation response.
            ClientRequest::Elicitation if request.method != methods::ELICITATION_CREATE => {
                let mut action = match result {
                    Value::Object(action) => action,
                    _ => Map::new(),
                };
                let meta = action.remove("_meta");
                let mut response = json!({ "action": action });
                if let Some(meta) = meta {
                    response["_meta"] = meta;
                }
                response
            }
            ClientRequest::WriteTextFile
            | ClientRequest::TerminalKill
            | ClientRequest::TerminalRelease
                if result.is_null() =>
            {
                json!({})
            }
            _ => result,
        })
    }

    async fn handle_notification(&self, notification: IncomingNotification) {
        let _delivery = self.delivery.lock().await;
        match notification.method.as_str() {
            methods::SESSION_UPDATE => self.handle_session_update(notification.params).await,
            methods::ELICITATION_COMPLETE | methods::V1_SESSION_ELICITATION_COMPLETE => {
                let handlers = {
                    let mut state = self.state.lock().unwrap();
                    if state.elicitation_complete.handlers.is_empty() {
                        push_pending(&mut state.elicitation_complete.pending, notification.params);
                        return;
                    }
                    state.elicitation_complete.handlers.clone()
                };
                run_notification_handlers(&handlers, notification.params).await;
            }
            methods::MCP_MESSAGE => {
                let handler = self.state.lock().unwrap().mcp_notification.clone();
                if let Some(handler) = handler {
                    if let Err(error) = handler(notification.params).await {
                        tracing::warn!(%error, "ACP MCP notification handler failed");
                    }
                }
            }
            method => {
                let (handler, unknown) = {
                    let state = self.state.lock().unwrap();
                    (
                        state.ext_notification_handlers.get(method).cloned(),
                        state.unknown_ext_notification.clone(),
                    )
                };
                let result = match (handler, unknown) {
                    (Some(handler), _) => handler(notification.params).await,
                    (None, Some(unknown)) => {
                        unknown(notification.method.clone(), notification.params).await
                    }
                    (None, None) => Ok(()),
                };
                if let Err(error) = result {
                    tracing::warn!(%error, method = %notification.method, "ACP extension notification handler failed");
                }
            }
        }
    }

    async fn handle_session_update(&self, params: Value) {
        if !params.is_object() || !params.get("update").is_some_and(Value::is_object) {
            tracing::warn!("Undecodable ACP session/update notification was dropped");
            return;
        }
        let generation = self.state.lock().unwrap().generation;
        let mut normalized = if generation == Some(1) {
            compat::normalize_v1_session_update(&params)
        } else {
            compat::normalize_session_update(&params)
        };
        if let Some(transform) = &self.transform_session_update {
            normalized = transform(normalized);
        }
        let update = &normalized["update"];
        let is_idle = update.get("sessionUpdate").and_then(Value::as_str) == Some("state_update")
            && update.get("state").and_then(Value::as_str) == Some("idle");
        let handlers = {
            let mut state = self.state.lock().unwrap();
            if is_idle {
                let session_id = normalized
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some((_, completion)) = state.prompt_completions.remove(session_id) {
                    let stop_reason = update.get("stopReason").filter(|reason| !reason.is_null());
                    let mut response =
                        json!({ "stopReason": stop_reason.cloned().unwrap_or(json!("end_turn")) });
                    for key in ["usage", "error", "_meta"] {
                        if let Some(value) = update.get(key) {
                            response[key] = value.clone();
                        }
                    }
                    let _ = completion.send(Ok(response));
                }
            }
            if state.session_update.handlers.is_empty() {
                push_pending(&mut state.session_update.pending, normalized);
                return;
            }
            state.session_update.handlers.clone()
        };
        run_notification_handlers(&handlers, normalized).await;
    }
}

fn push_pending(pending: &mut VecDeque<Value>, notification: Value) {
    pending.push_back(notification);
    while pending.len() > MAX_PENDING_NOTIFICATIONS {
        pending.pop_front();
    }
}
