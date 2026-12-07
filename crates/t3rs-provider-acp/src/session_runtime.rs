//! One ACP agent process and the session it hosts.
//!
//! The runtime owns the agent subprocess (in its own process group), drives
//! `initialize` → authenticate → `session/load` | `session/resume` |
//! `session/new`, serializes prompts, orders cancels behind the prompt they
//! target, and turns `session/update` notifications into an event stream.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::AbortHandle;

use crate::client::{AcpClient, AcpClientOptions, SessionUpdateTransform};
use crate::compat::present;
use crate::errors::{AcpError, AcpRequestError, AcpResult, INVALID_PARAMS, METHOD_NOT_FOUND};
use crate::protocol::ConnectionOptions;
use crate::runtime_model::{
    collect_session_config_option_values, decide_tool_call_update_emission,
    extract_model_config_id, find_model_config_option, find_session_config_option,
    is_synthetic_replay_idle_response, merge_tool_call_state, parse_session_mode_state,
    parse_session_update_event, session_update_counts_as_load_replay_activity,
    session_update_is_replay, synthetic_load_session_response_from_initialize,
    tool_call_progress_length, update_mode_state, AcpParsedSessionEvent, AcpSessionModeState,
    AcpToolCallState,
};
use crate::stderr::{append_stderr_tail, host_home_directories, sanitize_stderr_excerpt};

const MAX_SHOWN_TOOL_CALL_IDS: usize = 256;
const MAX_STARTUP_METADATA_UPDATES: usize = 32;
/// Antigravity can emit an accepted 16 KiB Google authorization URL on stderr.
const MAX_STDERR_CHUNK_LENGTH: usize = 32_768;
const REPLAY_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Debug, Clone, Default)]
pub struct AcpSpawnInput {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    /// Inherit this process's environment under `env`. Defaults to true.
    pub extend_env: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResumeMethod {
    /// `session/load` when advertised, else `session/resume`.
    #[default]
    Load,
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CancelBehavior {
    /// Stop waiting for the prompt at once and tell the agent to cancel.
    #[default]
    Interrupt,
    /// Send the cancel and wait for the agent to end the prompt itself.
    WaitForPrompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestLogStatus {
    Started,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone)]
pub struct AcpSessionRequestLogEvent {
    pub method: String,
    pub payload: Value,
    pub status: RequestLogStatus,
    pub result: Option<Value>,
    pub error: Option<AcpError>,
}

pub type StderrListener = Arc<dyn Fn(&str) + Send + Sync>;
pub type InitializedListener = Arc<dyn Fn(&Value) + Send + Sync>;
pub type TerminationListener = Arc<dyn Fn(&AcpError) + Send + Sync>;
pub type RequestLogger = Arc<dyn Fn(&AcpSessionRequestLogEvent) + Send + Sync>;
pub type SessionMetaFn = Arc<dyn Fn(&Value) -> Option<Value> + Send + Sync>;

#[derive(Clone)]
pub struct AcpSessionRuntimeOptions {
    pub cwd: String,
    pub resume_session_id: Option<String>,
    pub resume_method: ResumeMethod,
    pub session_load_timeout: Duration,
    pub session_load_replay_idle_gap: Duration,
    /// Treat a quiet gap in replayed history as the end of `session/load`.
    pub session_load_replay_idle_readiness: bool,
    /// A live child that never answers the handshake would otherwise hold the start open forever.
    pub startup_request_timeout: Duration,
    pub interrupt_prompt_on_cancel: bool,
    pub cancel_meta: Option<Value>,
    pub initialize_meta: Option<Value>,
    pub process_group_termination_grace: Duration,
    pub cancel_behavior: CancelBehavior,
    pub cancel_timeout: Duration,
    pub client_capabilities: Option<Value>,
    /// `{ name, version, title? }`.
    pub client_info: Value,
    pub auth_method_id: Option<String>,
    pub authenticate_eagerly: bool,
    pub authenticate_on_auth_required: bool,
    pub mcp_servers: Vec<Value>,
    pub acp_mcp_servers: Vec<Value>,
    pub http_mcp_servers: Vec<Value>,
    pub accepts_unadvertised_http_mcp: bool,
    pub additional_directories: Vec<String>,
    /// The thread's other folders; sent only to agents that advertise `additionalDirectories`.
    pub extra_roots: Vec<String>,
    pub session_meta: Option<SessionMetaFn>,
    pub transform_session_update: Option<SessionUpdateTransform>,
    pub on_stderr: Option<StderrListener>,
    pub on_initialized: Option<InitializedListener>,
    pub on_termination: Option<TerminationListener>,
    pub request_logger: Option<RequestLogger>,
    pub connection: ConnectionOptions,
    /// Model ids the user added that the agent does not list.
    pub custom_models: Vec<String>,
}

impl AcpSessionRuntimeOptions {
    pub fn new(cwd: impl Into<String>, client_info: Value) -> Self {
        Self {
            cwd: cwd.into(),
            resume_session_id: None,
            resume_method: ResumeMethod::Load,
            session_load_timeout: Duration::from_secs(90),
            session_load_replay_idle_gap: Duration::from_secs(2),
            session_load_replay_idle_readiness: false,
            startup_request_timeout: Duration::from_secs(90),
            interrupt_prompt_on_cancel: true,
            cancel_meta: None,
            initialize_meta: None,
            process_group_termination_grace: Duration::from_secs(1),
            cancel_behavior: CancelBehavior::Interrupt,
            cancel_timeout: Duration::from_secs(15),
            client_capabilities: None,
            client_info,
            auth_method_id: None,
            authenticate_eagerly: false,
            authenticate_on_auth_required: true,
            mcp_servers: Vec::new(),
            acp_mcp_servers: Vec::new(),
            http_mcp_servers: Vec::new(),
            accepts_unadvertised_http_mcp: false,
            additional_directories: Vec::new(),
            extra_roots: Vec::new(),
            session_meta: None,
            transform_session_update: None,
            on_stderr: None,
            on_initialized: None,
            on_termination: None,
            request_logger: None,
            connection: ConnectionOptions::default(),
            custom_models: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AcpSessionActivationOptions {
    pub mcp_servers: Option<Vec<Value>>,
    pub acp_mcp_servers: Option<Vec<Value>>,
    pub http_mcp_servers: Option<Vec<Value>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcpSessionRuntimeStartResult {
    pub session_id: String,
    pub initialize_result: Value,
    pub session_setup_result: Value,
    pub model_config_id: Option<String>,
}

#[derive(Debug)]
pub enum AcpSessionRuntimeEvent {
    Session(AcpParsedSessionEvent),
    /// Everything emitted before this has been delivered; acknowledge to release `drain_events`.
    EventStreamBarrier(oneshot::Sender<()>),
    ConnectionTerminated(AcpError),
    /// A `session/load` response that arrived after replay idle replaced the
    /// provisional setup; its config/mode events were emitted just before.
    SessionSetupAdopted(Arc<AcpSessionRuntimeStartResult>),
}

/// The agent's `agent`-type auth method, or the configured one.
pub fn select_agent_auth_method<'a>(
    auth_methods: Option<&'a Value>,
    preferred_method_id: Option<&str>,
) -> Option<&'a Value> {
    let methods = auth_methods?.as_array()?;
    let id = |method: &Value| method.get("id").and_then(Value::as_str).map(str::to_owned);
    match preferred_method_id
        .map(str::trim)
        .filter(|preferred| !preferred.is_empty())
    {
        Some(preferred) => methods
            .iter()
            .find(|method| id(method).as_deref() == Some(preferred)),
        None => methods.iter().find(|method| {
            method.get("type").is_none()
                || method.get("type").and_then(Value::as_str) == Some("agent")
        }),
    }
}

struct TrackedToolCall {
    state: AcpToolCallState,
    last_emitted_detail_length: Option<usize>,
    skipped_since_emit: u32,
}

#[derive(Default)]
struct AssistantSegment {
    next_segment_index: u64,
    active_item_id: Option<String>,
}

struct SessionLoadGate {
    session_id: String,
    last_activity_at: Option<Instant>,
    idle_gap: Duration,
    candidate_config_options: Option<Value>,
}

struct ActivePrompt {
    token: u64,
    abort: AbortHandle,
    /// True once the prompt was handed to the agent (or can no longer be).
    queued: watch::Receiver<bool>,
    /// The prompt's outcome once `prompt` has let go of it.
    completed: watch::Receiver<Option<Result<(), AcpError>>>,
}

struct LateSessionLoad {
    token: u64,
    abort: AbortHandle,
}

struct State {
    stopping: bool,
    termination: Option<AcpError>,
    initialize_result: Option<Value>,
    starting: bool,
    started: Option<Arc<AcpSessionRuntimeStartResult>>,
    startup_metadata: Vec<Value>,
    mode_state: Option<AcpSessionModeState>,
    mode_revision: u64,
    config_options: Arc<Vec<Value>>,
    /// Config notifications the agent pushed; a write result older than one stays out.
    config_option_updates: u64,
    /// Counts mode, config, and model writes sent to the agent and the mode
    /// and config notifications it sent back. A late session/load response
    /// predates all of them.
    session_change_count: u64,
    tool_calls: HashMap<String, TrackedToolCall>,
    shown_tool_call_ids: VecDeque<String>,
    segment: AssistantSegment,
    assistant_updates_open: bool,
    gate: Option<SessionLoadGate>,
    late_load: Option<LateSessionLoad>,
    late_baseline: Option<LateBaseline>,
    next_token: u64,
    active_prompt: Option<ActivePrompt>,
    stderr_tail: String,
}

struct Inner {
    options: AcpSessionRuntimeOptions,
    client: AcpClient,
    state: Mutex<State>,
    events: mpsc::UnboundedSender<AcpSessionRuntimeEvent>,
    config_options_watch: watch::Sender<Arc<Vec<Value>>>,
    /// Segment ids stay unique across runtimes of one ACP session.
    assistant_item_runtime_id: String,
    initialize_lock: tokio::sync::Mutex<()>,
    start_lock: tokio::sync::Mutex<()>,
    session_load_lock: tokio::sync::Mutex<()>,
    prompt_serialization: tokio::sync::Mutex<()>,
    /// Held while a prompt is handed over and by a cancel that waits for its
    /// prompt, so a next prompt cannot take the cancel meant for the one before.
    prompt_dispatch: tokio::sync::Mutex<()>,
    kill: watch::Sender<bool>,
    closed: watch::Sender<bool>,
    home_directories: Vec<String>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn emit(&self, event: AcpParsedSessionEvent) {
        let _ = self.events.send(AcpSessionRuntimeEvent::Session(event));
    }

    fn set_config_options(&self, state: &mut State, options: Vec<Value>) {
        state.config_options = Arc::new(options);
        self.config_options_watch
            .send_replace(state.config_options.clone());
    }

    fn set_mode_state(&self, state: &mut State, mode_state: Option<AcpSessionModeState>) {
        if state.mode_state != mode_state {
            state.mode_state = mode_state;
            state.mode_revision += 1;
        }
    }

    fn close_active_assistant_segment(&self, state: &mut State) {
        if let Some(item_id) = state.segment.active_item_id.take() {
            self.emit(AcpParsedSessionEvent::AssistantItemCompleted { item_id });
        }
    }

    fn ensure_active_assistant_segment(&self, state: &mut State, session_id: &str) -> String {
        if let Some(item_id) = &state.segment.active_item_id {
            return item_id.clone();
        }
        let item_id = format!(
            "assistant:{session_id}:runtime:{}:segment:{}",
            self.assistant_item_runtime_id, state.segment.next_segment_index
        );
        state.segment.next_segment_index += 1;
        state.segment.active_item_id = Some(item_id.clone());
        self.emit(AcpParsedSessionEvent::AssistantItemStarted {
            item_id: item_id.clone(),
        });
        item_id
    }

    fn ensure_connected(&self, state: &State) -> AcpResult<()> {
        if let Some(error) = &state.termination {
            return Err(error.clone());
        }
        if state.stopping {
            return Err(AcpError::transport("The ACP session runtime is closed."));
        }
        Ok(())
    }

    fn started(&self) -> AcpResult<Arc<AcpSessionRuntimeStartResult>> {
        let state = self.lock();
        self.ensure_connected(&state)?;
        state
            .started
            .clone()
            .ok_or_else(|| AcpError::transport("ACP session runtime has not been started"))
    }

    /// Records the first reason the agent went away; later ones are ignored.
    fn record_termination(&self, error: AcpError) {
        let mut state = self.lock();
        if state.stopping || state.termination.is_some() {
            return;
        }
        let error = match error {
            AcpError::ProcessExited {
                code,
                signal,
                pid,
                stderr,
            } if stderr
                .as_deref()
                .is_none_or(|stderr| stderr.trim().is_empty()) =>
            {
                let excerpt = sanitize_stderr_excerpt(&state.stderr_tail, &self.home_directories);
                AcpError::ProcessExited {
                    code,
                    signal,
                    pid,
                    stderr: if excerpt.is_empty() {
                        stderr
                    } else {
                        Some(excerpt)
                    },
                }
            }
            other => other,
        };
        state.termination = Some(error.clone());
        self.close_active_assistant_segment(&mut state);
        let _ = self
            .events
            .send(AcpSessionRuntimeEvent::ConnectionTerminated(error.clone()));
        drop(state);
        self.client.connection().close(error.clone());
        if let Some(on_termination) = &self.options.on_termination {
            on_termination(&error);
        }
    }

    fn retire(&self, error: AcpError) {
        self.record_termination(error);
        let _ = self.kill.send(true);
    }

    fn log(
        &self,
        method: &str,
        payload: &Value,
        status: RequestLogStatus,
        result: Option<&Value>,
        error: Option<&AcpError>,
    ) {
        if let Some(logger) = &self.options.request_logger {
            logger(&AcpSessionRequestLogEvent {
                method: method.to_owned(),
                payload: payload.clone(),
                status,
                result: result.cloned(),
                error: error.cloned(),
            });
        }
    }

    async fn logged<F>(&self, method: &str, payload: &Value, request: F) -> AcpResult<Value>
    where
        F: Future<Output = AcpResult<Value>>,
    {
        self.log(method, payload, RequestLogStatus::Started, None, None);
        let result = request.await;
        match &result {
            Ok(value) => self.log(
                method,
                payload,
                RequestLogStatus::Succeeded,
                Some(value),
                None,
            ),
            Err(error) => self.log(method, payload, RequestLogStatus::Failed, None, Some(error)),
        }
        result
    }

    async fn logged_session_write<F>(
        &self,
        method: &str,
        payload: &Value,
        request: F,
    ) -> AcpResult<Value>
    where
        F: Future<Output = AcpResult<Value>>,
    {
        self.lock().session_change_count += 1;
        self.logged(method, payload, request).await
    }

    async fn with_startup_timeout<F>(&self, method: &str, request: F) -> AcpResult<Value>
    where
        F: Future<Output = AcpResult<Value>>,
    {
        match tokio::time::timeout(self.options.startup_request_timeout, request).await {
            Ok(result) => result,
            Err(_) => Err(AcpError::call_rpc(
                method,
                format!("{method} timed out waiting for RPC response"),
            )),
        }
    }

    // --- session updates -------------------------------------------------

    fn on_session_update(&self, notification: Value) {
        let mut state = self.lock();
        if state.termination.is_some() {
            return;
        }
        let session_id = notification
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let kind = notification
            .pointer("/update/sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        // A different session can still have an in-flight prompt while this
        // load replays history, so quarantine only the loading session.
        let loading_this_session = state
            .gate
            .as_ref()
            .is_some_and(|gate| gate.session_id == session_id);
        if loading_this_session
            && session_update_counts_as_load_replay_activity(&notification, Some(&session_id))
        {
            if let Some(gate) = &mut state.gate {
                gate.last_activity_at = Some(Instant::now());
            }
        }
        if session_update_is_replay(&notification) {
            return;
        }
        if state.starting {
            if matches!(
                kind.as_str(),
                "current_mode_update" | "config_option_update" | "available_commands_update"
            ) {
                state.startup_metadata.retain(|previous| {
                    previous.get("sessionId").and_then(Value::as_str) != Some(&session_id)
                        || previous
                            .pointer("/update/sessionUpdate")
                            .and_then(Value::as_str)
                            != Some(&kind)
                });
                state.startup_metadata.push(notification);
                let excess = state
                    .startup_metadata
                    .len()
                    .saturating_sub(MAX_STARTUP_METADATA_UPDATES);
                state.startup_metadata.drain(..excess);
            }
            return;
        }
        if loading_this_session {
            if kind == "config_option_update" {
                if let Some(gate) = &mut state.gate {
                    gate.candidate_config_options =
                        notification.pointer("/update/configOptions").cloned();
                }
            }
            return;
        }
        // One runtime projects one root ACP session. Child-session updates need
        // explicit lineage routing and must never be flattened into this stream.
        if !state
            .started
            .as_ref()
            .is_some_and(|started| started.session_id == session_id)
        {
            return;
        }
        if !state.assistant_updates_open
            && matches!(kind.as_str(), "agent_message_chunk" | "agent_thought_chunk")
        {
            return;
        }
        self.process_session_update(&mut state, &notification);
    }

    fn process_session_update(&self, state: &mut State, notification: &Value) {
        let update = notification.get("update").unwrap_or(&Value::Null);
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("config_option_update") => {
                state.config_option_updates += 1;
                state.session_change_count += 1;
                let config_options = update
                    .get("configOptions")
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                self.set_config_options(
                    state,
                    config_options.as_array().cloned().unwrap_or_default(),
                );
                if let Some(modes) =
                    parse_session_mode_state(&json!({ "configOptions": config_options }))
                {
                    self.set_mode_state(state, Some(modes));
                }
            }
            Some("current_mode_update") => state.session_change_count += 1,
            _ => {}
        }
        let parsed = parse_session_update_event(notification);
        if let Some(mode_id) = &parsed.mode_id {
            if let Some(current) = &state.mode_state {
                let next = update_mode_state(current, mode_id);
                self.set_mode_state(state, Some(next));
            }
            // A mode-only update would otherwise leave the mode option showing the old mode.
            let is_stale_mode = |option: &Value| {
                option.get("category").and_then(Value::as_str) == Some("mode")
                    && option.get("type").and_then(Value::as_str) == Some("select")
                    && option.get("currentValue").and_then(Value::as_str) != Some(mode_id)
                    && (!mode_id.is_empty()
                        || collect_session_config_option_values(option)
                            .iter()
                            .any(String::is_empty))
            };
            if state.config_options.iter().any(is_stale_mode) {
                let updated = state
                    .config_options
                    .iter()
                    .map(|option| {
                        let mut option = option.clone();
                        if is_stale_mode(&option) {
                            option["currentValue"] = json!(mode_id);
                        }
                        option
                    })
                    .collect();
                self.set_config_options(state, updated);
            }
        }
        let session_id = notification
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("");
        for event in parsed.events {
            match event {
                AcpParsedSessionEvent::ToolCallUpdated {
                    tool_call,
                    raw_payload,
                } => {
                    let tracked = state.tool_calls.remove(&tool_call.tool_call_id);
                    let active = tracked.is_some();
                    let previous = tracked.as_ref().map(|tracked| &tracked.state);
                    let merged = merge_tool_call_state(previous, &tool_call);
                    let decision = decide_tool_call_update_emission(
                        previous,
                        &merged,
                        tracked
                            .as_ref()
                            .and_then(|tracked| tracked.last_emitted_detail_length),
                        tracked
                            .as_ref()
                            .map_or(0, |tracked| tracked.skipped_since_emit),
                    );
                    if !merged.status.is_some_and(|status| status.is_terminal()) {
                        state.tool_calls.insert(
                            merged.tool_call_id.clone(),
                            TrackedToolCall {
                                last_emitted_detail_length: if decision.emit {
                                    Some(tool_call_progress_length(&merged))
                                } else {
                                    tracked
                                        .as_ref()
                                        .and_then(|tracked| tracked.last_emitted_detail_length)
                                },
                                skipped_since_emit: decision.skipped_since_emit,
                                state: merged.clone(),
                            },
                        );
                    }
                    if !decision.emit {
                        continue;
                    }
                    if !state.shown_tool_call_ids.contains(&merged.tool_call_id) {
                        state
                            .shown_tool_call_ids
                            .push_back(merged.tool_call_id.clone());
                        if state.shown_tool_call_ids.len() > MAX_SHOWN_TOOL_CALL_IDS {
                            state.shown_tool_call_ids.pop_front();
                        }
                        if !active {
                            self.close_active_assistant_segment(state);
                        }
                    }
                    self.emit(AcpParsedSessionEvent::ToolCallUpdated {
                        tool_call: merged,
                        raw_payload,
                    });
                }
                AcpParsedSessionEvent::ContentDelta {
                    message_id,
                    text,
                    raw_payload,
                    ..
                } => {
                    if text.trim().is_empty() && state.segment.active_item_id.is_none() {
                        continue;
                    }
                    let item_id = self.ensure_active_assistant_segment(state, session_id);
                    self.emit(AcpParsedSessionEvent::ContentDelta {
                        item_id: Some(item_id),
                        message_id,
                        text,
                        raw_payload,
                    });
                }
                other => self.emit(other),
            }
        }
    }

    fn update_config_options_from_response(&self, state: &mut State, response: &Value) {
        let config_options = response
            .get("configOptions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        self.set_config_options(state, config_options.clone());
        self.emit(AcpParsedSessionEvent::ConfigOptionsUpdated {
            config_options: Value::Array(config_options),
            raw_payload: response.clone(),
        });
    }

    // --- session setup ---------------------------------------------------

    fn session_mcp_servers(
        &self,
        initialize_result: &Value,
        activation: Option<&AcpSessionActivationOptions>,
    ) -> Value {
        let capability = |name: &str| {
            initialize_result
                .pointer(&format!("/agentCapabilities/mcpCapabilities/{name}"))
                .and_then(Value::as_bool)
                == Some(true)
        };
        let options = &self.options;
        let acp = activation
            .and_then(|a| a.acp_mcp_servers.as_ref())
            .unwrap_or(&options.acp_mcp_servers);
        let http = activation
            .and_then(|a| a.http_mcp_servers.as_ref())
            .unwrap_or(&options.http_mcp_servers);
        let selected = if capability("acp") && !acp.is_empty() {
            acp
        } else if capability("http") && !http.is_empty() {
            http
        } else {
            activation
                .and_then(|a| a.mcp_servers.as_ref())
                .unwrap_or(&options.mcp_servers)
        };
        // Stdio is the only transport every agent must accept; an agent that
        // does not advertise http rejects the whole session over one entry.
        let keep_http = capability("http") || options.accepts_unadvertised_http_mcp;
        Value::Array(
            selected
                .iter()
                .filter(|server| {
                    keep_http || server.get("type").and_then(Value::as_str) != Some("http")
                })
                .cloned()
                .collect(),
        )
    }

    fn session_request(
        &self,
        initialize_result: &Value,
        activation: Option<&AcpSessionActivationOptions>,
        session_id: Option<&str>,
    ) -> Value {
        let mut request = Map::new();
        if let Some(session_id) = session_id {
            request.insert("sessionId".to_owned(), json!(session_id));
        }
        request.insert("cwd".to_owned(), json!(self.options.cwd));
        let mut directories = self.options.additional_directories.clone();
        if present(
            initialize_result
                .pointer("/agentCapabilities/sessionCapabilities/additionalDirectories"),
        ) {
            directories.extend(self.options.extra_roots.iter().cloned());
        }
        if !directories.is_empty() {
            request.insert("additionalDirectories".to_owned(), json!(directories));
        }
        if let Some(meta) = self
            .options
            .session_meta
            .as_ref()
            .and_then(|meta| meta(initialize_result))
        {
            if !meta.is_null() {
                request.insert("_meta".to_owned(), meta);
            }
        }
        request.insert(
            "mcpServers".to_owned(),
            self.session_mcp_servers(initialize_result, activation),
        );
        Value::Object(request)
    }

    fn cancel_late_session_load(&self, state: &mut State) {
        if let Some(late) = state.late_load.take() {
            late.abort.abort();
        }
    }

    /// Runs `session/load`, optionally accepting a quiet gap in the replay as
    /// readiness. Returns the response and, when it is provisional, the token
    /// of the still-running request.
    async fn run_load_session(self: &Arc<Self>, payload: Value) -> AcpResult<(Value, Option<u64>)> {
        let _permit = self.session_load_lock.lock().await;
        let session_id = payload
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let initialize_result = {
            let mut state = self.lock();
            state.gate = Some(SessionLoadGate {
                session_id,
                last_activity_at: None,
                idle_gap: self.options.session_load_replay_idle_gap,
                candidate_config_options: None,
            });
            self.cancel_late_session_load(&mut state);
            state.initialize_result.clone().unwrap_or(Value::Null)
        };
        self.log(
            "session/load",
            &payload,
            RequestLogStatus::Started,
            None,
            None,
        );
        let timeout = self.options.session_load_timeout;
        // Spawned so a replay-idle win leaves the request running; the timeout still bounds it.
        let mut response_task = tokio::spawn({
            let client = self.client.clone();
            let payload = payload.clone();
            async move {
                tokio::time::timeout(timeout, client.load_session(payload))
                    .await
                    .ok()
            }
        });
        let idle = async {
            if !self.options.session_load_replay_idle_readiness {
                return std::future::pending::<()>().await;
            }
            loop {
                {
                    let state = self.lock();
                    let idle = state
                        .gate
                        .as_ref()
                        .and_then(|gate| Some(gate.last_activity_at?.elapsed() >= gate.idle_gap));
                    if idle == Some(true) {
                        return;
                    }
                }
                tokio::time::sleep(REPLAY_IDLE_POLL_INTERVAL).await;
            }
        };
        let timed_out = || {
            AcpError::call_rpc(
                "session/load",
                "session/load timed out waiting for RPC response or replay idle gap",
            )
        };
        let outcome: AcpResult<(Value, bool)> = tokio::select! {
            joined = &mut response_task => match joined {
                Ok(Some(result)) => result.map(|response| (response, false)),
                _ => Err(timed_out()),
            },
            () = idle => Ok((synthetic_load_session_response_from_initialize(&initialize_result), true)),
            () = tokio::time::sleep(timeout) => Err(timed_out()),
        };
        let mut state = self.lock();
        let gate = state.gate.take();
        match outcome {
            Err(error) => {
                response_task.abort();
                drop(state);
                self.log(
                    "session/load",
                    &payload,
                    RequestLogStatus::Failed,
                    None,
                    Some(&error),
                );
                Err(error)
            }
            Ok((mut response, provisional)) => {
                let candidate = gate.and_then(|gate| gate.candidate_config_options);
                if !present(response.get("configOptions")) {
                    if let Some(candidate) = candidate {
                        response["configOptions"] = candidate;
                    }
                }
                let token = provisional.then(|| {
                    state.next_token += 1;
                    let token = state.next_token;
                    state.late_load = Some(LateSessionLoad {
                        token,
                        abort: response_task.abort_handle(),
                    });
                    token
                });
                drop(state);
                self.log(
                    "session/load",
                    &payload,
                    RequestLogStatus::Succeeded,
                    Some(&response),
                    None,
                );
                if let Some(token) = token {
                    self.follow_late_session_load(token, payload, response_task);
                }
                Ok((response, token))
            }
        }
    }

    /// Adopts the agent's real session/load response after a replay-idle
    /// start. Anything that changed the session or its configuration in
    /// between is newer than this response, so the response is dropped.
    fn follow_late_session_load(
        self: &Arc<Self>,
        token: u64,
        payload: Value,
        response_task: tokio::task::JoinHandle<Option<AcpResult<Value>>>,
    ) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let joined = response_task.await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            match joined {
                // Supersession and shutdown abort the request.
                Err(_) => {}
                Ok(None) => {
                    let error = AcpError::call_rpc(
                        "session/load",
                        "session/load timed out after replay idle",
                    );
                    inner.log(
                        "session/load",
                        &payload,
                        RequestLogStatus::Failed,
                        None,
                        Some(&error),
                    );
                }
                Ok(Some(Err(error))) => inner.log(
                    "session/load",
                    &payload,
                    RequestLogStatus::Failed,
                    None,
                    Some(&error),
                ),
                Ok(Some(Ok(response))) => {
                    inner.adopt_late_session_load(token, &response);
                    inner.log(
                        "session/load",
                        &payload,
                        RequestLogStatus::Succeeded,
                        Some(&response),
                        None,
                    );
                }
            }
        });
    }

    fn adopt_late_session_load(&self, token: u64, response: &Value) {
        let mut state = self.lock();
        let Some(baseline) = state
            .late_baseline
            .clone()
            .filter(|baseline| baseline.token == token)
        else {
            return;
        };
        if !state
            .late_load
            .as_ref()
            .is_some_and(|late| late.token == token)
        {
            return;
        }
        let Some(started) = state.started.clone() else {
            return;
        };
        if state.stopping
            || !Arc::ptr_eq(&started, &baseline.started)
            || !Arc::ptr_eq(&state.config_options, &baseline.config_options)
            || state.mode_revision != baseline.mode_revision
            || state.session_change_count != baseline.session_change_count
        {
            return;
        }
        state.late_load = None;
        state.late_baseline = None;
        let result = Arc::new(AcpSessionRuntimeStartResult {
            session_id: started.session_id.clone(),
            initialize_result: started.initialize_result.clone(),
            session_setup_result: response.clone(),
            model_config_id: extract_model_config_id(response)
                .or_else(|| started.model_config_id.clone()),
        });
        state.started = Some(result.clone());
        let mode_state = parse_session_mode_state(response);
        if mode_state.is_some() {
            self.set_mode_state(&mut state, mode_state.clone());
        }
        if present(response.get("configOptions")) {
            let notification = json!({
                "sessionId": started.session_id,
                "update": { "sessionUpdate": "config_option_update", "configOptions": response["configOptions"] },
            });
            self.process_session_update(&mut state, &notification);
        } else if let Some(mode_state) = mode_state {
            let notification = json!({
                "sessionId": started.session_id,
                "update": { "sessionUpdate": "current_mode_update", "currentModeId": mode_state.current_mode_id },
            });
            self.process_session_update(&mut state, &notification);
        }
        let _ = self
            .events
            .send(AcpSessionRuntimeEvent::SessionSetupAdopted(result));
    }
}

/// What the session looked like when a provisional load was accepted.
#[derive(Clone)]
struct LateBaseline {
    token: u64,
    started: Arc<AcpSessionRuntimeStartResult>,
    config_options: Arc<Vec<Value>>,
    mode_revision: u64,
    session_change_count: u64,
}

impl Inner {
    fn set_late_baseline(
        &self,
        state: &mut State,
        token: u64,
        started: &Arc<AcpSessionRuntimeStartResult>,
        change_count: u64,
    ) {
        if state
            .late_load
            .as_ref()
            .is_some_and(|late| late.token == token)
        {
            state.late_baseline = Some(LateBaseline {
                token,
                started: started.clone(),
                config_options: state.config_options.clone(),
                mode_revision: state.mode_revision,
                session_change_count: change_count,
            });
        }
    }

    async fn initialize(&self) -> AcpResult<Value> {
        self.ensure_connected(&self.lock())?;
        let _permit = self.initialize_lock.lock().await;
        if let Some(result) = self.lock().initialize_result.clone() {
            return Ok(result);
        }
        let given = self.options.client_capabilities.as_ref();
        let mut fs = json!({ "readTextFile": false, "writeTextFile": false });
        if let Some(given_fs) = given
            .and_then(|given| given.get("fs"))
            .and_then(Value::as_object)
        {
            for (key, value) in given_fs {
                fs[key] = value.clone();
            }
        }
        // ACP v1 agents send session notices and compaction updates only to
        // clients that advertise them; v2 needs no capability.
        let mut session = given
            .and_then(|given| given.get("session"))
            .filter(|session| session.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        session["notices"] = json!({});
        session["compaction"] = json!({});
        let mut capabilities = json!({
            "fs": fs,
            "terminal": given.and_then(|given| given.get("terminal")).cloned().unwrap_or(json!(false)),
            "session": session,
        });
        for key in ["auth", "elicitation", "_meta"] {
            if let Some(value) = given
                .and_then(|given| given.get(key))
                .filter(|value| !value.is_null())
            {
                capabilities[key] = value.clone();
            }
        }
        let mut payload = json!({
            "protocolVersion": 2,
            "clientCapabilities": capabilities,
            "clientInfo": self.options.client_info,
        });
        if let Some(meta) = &self.options.initialize_meta {
            payload["_meta"] = meta.clone();
        }
        let request =
            self.with_startup_timeout("initialize", self.client.initialize(payload.clone()));
        let result = self.logged("initialize", &payload, request).await?;
        if let Some(on_initialized) = &self.options.on_initialized {
            on_initialized(&result);
        }
        self.lock().initialize_result = Some(result.clone());
        Ok(result)
    }

    async fn authenticate(&self, method_id: &str) -> AcpResult<()> {
        let payload = json!({ "methodId": method_id });
        self.logged(
            "authenticate",
            &payload,
            self.client.authenticate(payload.clone()),
        )
        .await
        .map(|_| ())
    }

    async fn authenticate_after_required(
        &self,
        initialize_result: &Value,
        auth_required: AcpError,
    ) -> AcpResult<()> {
        let configured = self
            .options
            .auth_method_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let auth_methods = initialize_result
            .get("authMethods")
            .filter(|methods| !methods.is_null());
        let method = select_agent_auth_method(auth_methods, configured);
        if let (Some(configured), Some(_), None) = (configured, auth_methods, method) {
            return Err(AcpError::transport(format!(
                "ACP agent did not advertise configured authentication method \"{configured}\""
            )));
        }
        let method_id = method
            .and_then(|method| method.get("id"))
            .and_then(Value::as_str);
        if let Some(kind) = method
            .and_then(|method| method.get("type"))
            .and_then(Value::as_str)
        {
            if kind != "agent" {
                return Err(AcpError::transport(format!(
                    "ACP authentication method \"{}\" requires {kind} authentication, which cannot run inside a headless provider session",
                    method_id.unwrap_or("")
                )));
            }
        }
        match method_id.or(configured) {
            Some(method_id) => self.authenticate(method_id).await,
            None => Err(auth_required),
        }
    }

    async fn setup_session(
        self: &Arc<Self>,
        initialize_result: &Value,
    ) -> AcpResult<(String, Value, Option<u64>)> {
        let capabilities = initialize_result.get("agentCapabilities");
        let Some(session_id) = self.options.resume_session_id.clone() else {
            let payload = self.session_request(initialize_result, None, None);
            let request = self
                .with_startup_timeout("session/new", self.client.create_session(payload.clone()));
            let created = self.logged("session/new", &payload, request).await?;
            let session_id = created
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            return Ok((session_id, created, None));
        };
        let payload = self.session_request(initialize_result, None, Some(&session_id));
        let can_load = capabilities
            .and_then(|c| c.get("loadSession"))
            .and_then(Value::as_bool)
            == Some(true);
        if can_load && self.options.resume_method != ResumeMethod::Resume {
            let (response, token) = self.run_load_session(payload).await?;
            return Ok((session_id, response, token));
        }
        if present(capabilities.and_then(|c| c.pointer("/sessionCapabilities/resume"))) {
            let request = self.with_startup_timeout(
                "session/resume",
                self.client.resume_session(payload.clone()),
            );
            let response = self.logged("session/resume", &payload, request).await?;
            return Ok((session_id, response, None));
        }
        Err(AcpError::request(
            METHOD_NOT_FOUND,
            "ACP agent does not advertise session/load or session/resume support",
        ))
    }

    async fn start_once(
        self: &Arc<Self>,
    ) -> AcpResult<(Arc<AcpSessionRuntimeStartResult>, Option<u64>)> {
        let initialize_result = self.initialize().await?;
        if self.options.authenticate_eagerly {
            // The configured method is authoritative here: Antigravity accepts
            // methods (API key, Vertex) it does not list in `initialize`.
            self.authenticate(self.options.auth_method_id.as_deref().unwrap_or(""))
                .await?;
        }
        let (session_id, setup, token) = match self.setup_session(&initialize_result).await {
            Err(error)
                if error.is_auth_required() && self.options.authenticate_on_auth_required =>
            {
                self.authenticate_after_required(&initialize_result, error)
                    .await?;
                self.setup_session(&initialize_result).await?
            }
            other => other?,
        };
        let mut state = self.lock();
        let mode_state = parse_session_mode_state(&setup);
        self.set_mode_state(&mut state, mode_state);
        self.set_config_options(
            &mut state,
            setup
                .get("configOptions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        );
        let result = Arc::new(AcpSessionRuntimeStartResult {
            model_config_id: extract_model_config_id(&setup),
            session_id,
            initialize_result,
            session_setup_result: setup,
        });
        Ok((result, token))
    }

    async fn start(self: &Arc<Self>) -> AcpResult<Arc<AcpSessionRuntimeStartResult>> {
        self.ensure_connected(&self.lock())?;
        let _permit = self.start_lock.lock().await;
        {
            let mut state = self.lock();
            if let Some(started) = &state.started {
                return Ok(started.clone());
            }
            state.starting = true;
        }
        let outcome = self.start_once().await;
        let mut state = self.lock();
        state.starting = false;
        let outcome = match (outcome, &state.termination) {
            (Ok(_), Some(error)) => Err(error.clone()),
            (outcome, _) => outcome,
        };
        match outcome {
            Err(error) => {
                state.startup_metadata.clear();
                Err(error)
            }
            Ok((result, token)) => {
                state.started = Some(result.clone());
                let change_count_before_metadata = state.session_change_count;
                for notification in std::mem::take(&mut state.startup_metadata) {
                    if notification.get("sessionId").and_then(Value::as_str)
                        == Some(&result.session_id)
                    {
                        self.process_session_update(&mut state, &notification);
                    }
                }
                if let Some(token) = token {
                    self.set_late_baseline(
                        &mut state,
                        token,
                        &result,
                        change_count_before_metadata,
                    );
                }
                Ok(result)
            }
        }
    }

    fn adopt_session(
        &self,
        session_id: &str,
        setup: Value,
    ) -> AcpResult<Arc<AcpSessionRuntimeStartResult>> {
        let mut state = self.lock();
        self.ensure_connected(&state)?;
        let current = state
            .started
            .clone()
            .ok_or_else(|| AcpError::transport("ACP session runtime has not been started"))?;
        let synthetic = is_synthetic_replay_idle_response(&setup);
        let model_config_id = extract_model_config_id(&setup).or_else(|| {
            if synthetic {
                current.model_config_id.clone()
            } else {
                None
            }
        });
        match parse_session_mode_state(&setup) {
            Some(mode_state) => self.set_mode_state(&mut state, Some(mode_state)),
            None if !synthetic => self.set_mode_state(&mut state, None),
            None => {}
        }
        if !synthetic || present(setup.get("configOptions")) {
            self.set_config_options(
                &mut state,
                setup
                    .get("configOptions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        let next = Arc::new(AcpSessionRuntimeStartResult {
            session_id: session_id.to_owned(),
            initialize_result: current.initialize_result.clone(),
            session_setup_result: setup,
            model_config_id,
        });
        state.tool_calls.clear();
        state.segment = AssistantSegment::default();
        state.started = Some(next.clone());
        Ok(next)
    }

    fn validate_config_option_value(
        &self,
        config_id: &str,
        value: &Value,
        allow_unlisted: bool,
    ) -> AcpResult<()> {
        let config_options = self.lock().config_options.clone();
        let options_value = Value::Array(config_options.to_vec());
        let Some(option) = find_session_config_option(Some(&options_value), config_id) else {
            return Ok(());
        };
        let id = option.get("id").and_then(Value::as_str).unwrap_or("");
        let invalid = |expected: String, data: Value| {
            Err(AcpRequestError::new(
                INVALID_PARAMS,
                format!(
                    "Invalid value {value} for session config option \"{id}\": expected {expected}"
                ),
            )
            .with_data(data)
            .into())
        };
        if option.get("type").and_then(Value::as_str) == Some("boolean") {
            if value.is_boolean() {
                return Ok(());
            }
            return invalid(
                "boolean".to_owned(),
                json!({ "configId": id, "expectedType": "boolean", "receivedValue": value }),
            );
        }
        let Some(text) = value.as_str() else {
            return invalid(
                "string".to_owned(),
                json!({ "configId": id, "expectedType": "string", "receivedValue": value }),
            );
        };
        let allowed = collect_session_config_option_values(option);
        if allow_unlisted || allowed.iter().any(|allowed| allowed == text) {
            return Ok(());
        }
        let is_model_option = find_model_config_option(Some(&options_value))
            .is_some_and(|model| std::ptr::eq(model, option));
        if is_model_option && self.options.custom_models.iter().any(|model| model == text) {
            return Ok(());
        }
        invalid(
            format!("one of {}", allowed.join(", ")),
            json!({ "configId": id, "allowedValues": allowed, "receivedValue": value }),
        )
    }

    async fn set_config_option(
        &self,
        config_id: &str,
        value: Value,
        allow_unlisted: bool,
        resend_current: bool,
    ) -> AcpResult<Value> {
        self.validate_config_option_value(config_id, &value, allow_unlisted)?;
        let started = self.started()?;
        let (config_options, updates_before) = {
            let state = self.lock();
            (state.config_options.clone(), state.config_option_updates)
        };
        let options_value = Value::Array(config_options.to_vec());
        if let Some(existing) = find_session_config_option(Some(&options_value), config_id) {
            let current = existing.get("currentValue");
            let matches = if existing.get("type").and_then(Value::as_str) == Some("boolean") {
                current == Some(&value)
            } else {
                match (current.and_then(Value::as_str), value.as_str()) {
                    (Some(current), Some(value)) => current.trim() == value.trim(),
                    (Some(current), None) => current.trim() == value.to_string().trim(),
                    _ => false,
                }
            };
            if matches && !resend_current {
                return Ok(json!({ "configOptions": options_value }));
            }
        }
        let payload = match &value {
            Value::Bool(flag) => {
                json!({ "sessionId": started.session_id, "configId": config_id, "type": "boolean", "value": flag })
            }
            Value::String(text) => {
                json!({ "sessionId": started.session_id, "configId": config_id, "value": text })
            }
            other => {
                json!({ "sessionId": started.session_id, "configId": config_id, "value": other.to_string() })
            }
        };
        let request = self.client.set_session_config_option(payload.clone());
        let response = self
            .logged_session_write("session/set_config_option", &payload, request)
            .await?;
        // An update the agent pushed while the write was in flight is newer
        // than its result: Kiro 2.32 answers a `model` write without `model`,
        // then advertises it. The result then stays out.
        let mut state = self.lock();
        if state.config_option_updates == updates_before {
            self.update_config_options_from_response(&mut state, &response);
        }
        Ok(response)
    }

    fn update_current_mode_id(&self, mode_id: &str) {
        let mut state = self.lock();
        if let Some(mut mode_state) = state.mode_state.clone() {
            mode_state.current_mode_id = mode_id.to_owned();
            self.set_mode_state(&mut state, Some(mode_state));
        }
    }

    fn require_capability(initialize_result: &Value, pointer: &str, what: &str) -> AcpResult<()> {
        if present(initialize_result.pointer(pointer)) {
            Ok(())
        } else {
            Err(AcpError::request(
                METHOD_NOT_FOUND,
                format!("ACP agent does not advertise {what} support"),
            ))
        }
    }

    fn drain_barrier(&self) -> Option<oneshot::Receiver<()>> {
        let mut state = self.lock();
        if state.stopping {
            return None;
        }
        if state.active_prompt.is_none() {
            state.assistant_updates_open = false;
            self.close_active_assistant_segment(&mut state);
        }
        let (acknowledge, acknowledged) = oneshot::channel();
        self.events
            .send(AcpSessionRuntimeEvent::EventStreamBarrier(acknowledge))
            .ok()?;
        Some(acknowledged)
    }

    async fn drain_events(&self) {
        let Some(acknowledged) = self.drain_barrier() else {
            return;
        };
        let mut closed = self.closed.subscribe();
        tokio::select! {
            _ = acknowledged => {}
            () = async { let _ = closed.wait_for(|closed| *closed).await; } => {}
        }
    }
}

/// Clears the active prompt however `prompt` ends, including when its caller goes away.
struct PromptGuard<'a> {
    inner: &'a Inner,
    token: u64,
    abort: AbortHandle,
    completed: watch::Sender<Option<Result<(), AcpError>>>,
    outcome: Option<Result<(), AcpError>>,
    released: bool,
}

impl Drop for PromptGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            if self.outcome.is_none()
                && self.inner.options.cancel_behavior == CancelBehavior::WaitForPrompt
            {
                self.inner.retire(AcpError::Transport {
                    operation: None,
                    method: Some("session/prompt".to_owned()),
                    detail: "The ACP prompt stopped before the agent confirmed completion."
                        .to_owned(),
                });
            }
            self.abort.abort();
        }
        let mut state = self.inner.lock();
        if state
            .active_prompt
            .as_ref()
            .is_some_and(|active| active.token == self.token)
        {
            state.active_prompt = None;
        }
        drop(state);
        self.completed
            .send_replace(Some(self.outcome.take().unwrap_or(Ok(()))));
    }
}

#[derive(Default)]
pub struct PromptOptions {
    /// Settles when cancel can target this prompt.
    pub dispatched: Option<oneshot::Sender<()>>,
    /// Lets the next prompt go out while this one's response is still held; it still resolves this call.
    pub released: Option<oneshot::Receiver<()>>,
}

pub struct SetConfigOptionOptions {
    /// Accept a select value the option does not list, for agents that judge it themselves.
    pub allow_unlisted_value: bool,
    /// Send the write even when the cached value already matches it.
    pub resend_current_value: bool,
}

/// Handle to a running ACP agent. Dropping the last handle stops the agent.
#[derive(Clone)]
pub struct AcpSessionRuntime {
    inner: Arc<Inner>,
    _shutdown: Arc<Shutdown>,
}

struct Shutdown {
    inner: Arc<Inner>,
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        self.inner.shutdown();
    }
}

impl Inner {
    fn shutdown(&self) {
        let mut state = self.lock();
        if state.stopping {
            return;
        }
        state.stopping = true;
        self.cancel_late_session_load(&mut state);
        if let Some(active) = state.active_prompt.take() {
            active.abort.abort();
        }
        drop(state);
        self.closed.send_replace(true);
        self.kill.send_replace(true);
        self.client
            .connection()
            .close(AcpError::transport("The ACP session runtime is closed."));
    }
}

fn join_prompt_result(
    joined: Result<AcpResult<Value>, tokio::task::JoinError>,
    behavior: CancelBehavior,
) -> AcpResult<Value> {
    match joined {
        Ok(result) => result,
        Err(_) if behavior != CancelBehavior::WaitForPrompt => {
            Ok(json!({ "stopReason": "cancelled" }))
        }
        Err(_) => Err(AcpError::call_rpc(
            "session/prompt",
            "The ACP prompt was interrupted.",
        )),
    }
}

impl AcpSessionRuntime {
    /// Spawns the agent and connects to it over its stdio.
    pub async fn spawn(
        spawn: AcpSpawnInput,
        options: AcpSessionRuntimeOptions,
    ) -> AcpResult<(Self, mpsc::UnboundedReceiver<AcpSessionRuntimeEvent>)> {
        let mut command = tokio::process::Command::new(&spawn.command);
        command
            .args(&spawn.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &spawn.cwd {
            command.current_dir(cwd);
        }
        if spawn.extend_env == Some(false) {
            command.env_clear();
        }
        command.envs(spawn.env.iter().map(|(name, value)| (name, value)));
        // The agent leads its own process group so its children can be stopped with it.
        #[cfg(unix)]
        command.process_group(0);
        let spawn_error = |cause: String| AcpError::Spawn {
            command: Some(spawn.command.clone()),
            cause,
        };
        let mut child = command
            .spawn()
            .map_err(|error| spawn_error(error.to_string()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| spawn_error("stdin unavailable".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| spawn_error("stdout unavailable".to_owned()))?;
        let stderr = child.stderr.take();
        let (runtime, events) = Self::connect(stdout, stdin, options).await;
        let inner = runtime.inner.clone();
        let stderr_drained = tokio::spawn(drain_stderr(Arc::downgrade(&inner), stderr));
        tokio::spawn(supervise_child(
            Arc::downgrade(&inner),
            child,
            stderr_drained,
            inner.kill.subscribe(),
        ));
        Ok((runtime, events))
    }

    /// Connects to an agent over existing streams (its stdout and stdin).
    pub async fn connect<R, W>(
        reader: R,
        writer: W,
        options: AcpSessionRuntimeOptions,
    ) -> (Self, mpsc::UnboundedReceiver<AcpSessionRuntimeEvent>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let client = AcpClient::connect(
            reader,
            writer,
            AcpClientOptions {
                connection: options.connection.clone(),
                transform_session_update: options.transform_session_update.clone(),
            },
        )
        .await;
        let (events, receiver) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            options,
            client: client.clone(),
            state: Mutex::new(State {
                stopping: false,
                termination: None,
                initialize_result: None,
                starting: false,
                started: None,
                startup_metadata: Vec::new(),
                mode_state: None,
                mode_revision: 0,
                config_options: Arc::new(Vec::new()),
                config_option_updates: 0,
                session_change_count: 0,
                tool_calls: HashMap::new(),
                shown_tool_call_ids: VecDeque::new(),
                segment: AssistantSegment::default(),
                assistant_updates_open: true,
                gate: None,
                late_load: None,
                late_baseline: None,
                next_token: 0,
                active_prompt: None,
                stderr_tail: String::new(),
            }),
            events,
            config_options_watch: watch::channel(Arc::new(Vec::new())).0,
            assistant_item_runtime_id: uuid::Uuid::new_v4().to_string(),
            initialize_lock: tokio::sync::Mutex::new(()),
            start_lock: tokio::sync::Mutex::new(()),
            session_load_lock: tokio::sync::Mutex::new(()),
            prompt_serialization: tokio::sync::Mutex::new(()),
            prompt_dispatch: tokio::sync::Mutex::new(()),
            kill: watch::channel(false).0,
            closed: watch::channel(false).0,
            home_directories: host_home_directories(),
        });
        let weak = Arc::downgrade(&inner);
        client
            .handle_session_update(Arc::new({
                let weak = weak.clone();
                move |notification| {
                    if let Some(inner) = weak.upgrade() {
                        inner.on_session_update(notification);
                    }
                    Box::pin(async { Ok(()) })
                }
            }))
            .await;
        tokio::spawn({
            let connection = client.connection().clone();
            async move {
                let error = connection.terminated().await;
                // Give a dying process the chance to report its exit and stderr first.
                tokio::time::sleep(Duration::from_millis(300)).await;
                if let Some(inner) = weak.upgrade() {
                    inner.record_termination(error);
                }
            }
        });
        (
            Self {
                _shutdown: Arc::new(Shutdown {
                    inner: inner.clone(),
                }),
                inner,
            },
            receiver,
        )
    }

    /// The ACP client, for registering request and extension handlers.
    pub fn client(&self) -> &AcpClient {
        &self.inner.client
    }

    /// Stops the agent and fails everything still waiting on it.
    pub fn close(&self) {
        self.inner.shutdown();
    }

    /// Reads capabilities without authentication, session creation, or MCP startup.
    pub async fn initialize(&self) -> AcpResult<Value> {
        self.inner.initialize().await
    }

    pub async fn authenticate(&self, method_id: &str) -> AcpResult<()> {
        self.inner.initialize().await?;
        self.inner.authenticate(method_id).await
    }

    pub async fn start(&self) -> AcpResult<Arc<AcpSessionRuntimeStartResult>> {
        self.inner.start().await
    }

    /// Waits until every event emitted so far has been consumed.
    pub async fn drain_events(&self) {
        self.inner.drain_events().await;
    }

    pub fn mode_state(&self) -> Option<AcpSessionModeState> {
        self.inner.lock().mode_state.clone()
    }

    pub fn config_options(&self) -> Arc<Vec<Value>> {
        self.inner.lock().config_options.clone()
    }

    /// The current configuration options, then each later change.
    pub fn config_option_changes(&self) -> watch::Receiver<Arc<Vec<Value>>> {
        self.inner.config_options_watch.subscribe()
    }

    pub async fn load_session(
        &self,
        session_id: &str,
        activation: Option<&AcpSessionActivationOptions>,
    ) -> AcpResult<Arc<AcpSessionRuntimeStartResult>> {
        let inner = &self.inner;
        let started = inner.start().await?;
        let payload =
            inner.session_request(&started.initialize_result, activation, Some(session_id));
        let (response, token) = inner.run_load_session(payload).await?;
        let adopted = inner.adopt_session(session_id, response)?;
        if let Some(token) = token {
            let mut state = inner.lock();
            let change_count = state.session_change_count;
            inner.set_late_baseline(&mut state, token, &adopted, change_count);
        }
        Ok(adopted)
    }

    pub async fn resume_session(
        &self,
        session_id: &str,
        activation: Option<&AcpSessionActivationOptions>,
    ) -> AcpResult<Arc<AcpSessionRuntimeStartResult>> {
        let inner = &self.inner;
        let started = inner.start().await?;
        inner.cancel_late_session_load(&mut inner.lock());
        let payload =
            inner.session_request(&started.initialize_result, activation, Some(session_id));
        let response = inner
            .logged(
                "session/resume",
                &payload,
                inner.client.resume_session(payload.clone()),
            )
            .await?;
        inner.adopt_session(session_id, response)
    }

    pub async fn fork_session(
        &self,
        session_id: &str,
        activation: Option<&AcpSessionActivationOptions>,
        meta: Option<Value>,
    ) -> AcpResult<Arc<AcpSessionRuntimeStartResult>> {
        let inner = &self.inner;
        let started = inner.start().await?;
        inner.cancel_late_session_load(&mut inner.lock());
        let mut payload =
            inner.session_request(&started.initialize_result, activation, Some(session_id));
        if let Some(meta) = meta {
            payload["_meta"] = meta;
        }
        let response = inner
            .logged(
                "session/fork",
                &payload,
                inner.client.fork_session(payload.clone()),
            )
            .await?;
        let forked_id = response
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        inner.adopt_session(&forked_id, response)
    }

    pub async fn list_sessions(&self, cursor: Option<&str>) -> AcpResult<Value> {
        let inner = &self.inner;
        let mut payload = json!({ "cwd": inner.options.cwd });
        if let Some(cursor) = cursor {
            payload["cursor"] = json!(cursor);
        }
        let initialized = inner.initialize().await?;
        Inner::require_capability(
            &initialized,
            "/agentCapabilities/sessionCapabilities/list",
            "session/list",
        )?;
        inner
            .logged(
                "session/list",
                &payload,
                inner.client.list_sessions(payload.clone()),
            )
            .await
    }

    pub async fn close_session(&self, session_id: Option<&str>) -> AcpResult<Value> {
        let inner = &self.inner;
        let started = inner.start().await?;
        let payload = json!({ "sessionId": session_id.unwrap_or(&started.session_id) });
        inner
            .logged(
                "session/close",
                &payload,
                inner.client.close_session(payload.clone()),
            )
            .await
    }

    pub async fn delete_session(&self, session_id: &str) -> AcpResult<Value> {
        let inner = &self.inner;
        let initialized = inner.initialize().await?;
        Inner::require_capability(
            &initialized,
            "/agentCapabilities/sessionCapabilities/delete",
            "session/delete",
        )?;
        let payload = json!({ "sessionId": session_id });
        inner
            .logged(
                "session/delete",
                &payload,
                inner.client.delete_session(payload.clone()),
            )
            .await
    }

    pub async fn list_providers(&self) -> AcpResult<Value> {
        let inner = &self.inner;
        let initialized = inner.initialize().await?;
        Inner::require_capability(
            &initialized,
            "/agentCapabilities/providers",
            "provider configuration",
        )?;
        inner
            .logged(
                "providers/list",
                &json!({}),
                inner.client.list_providers(json!({})),
            )
            .await
    }

    pub async fn set_provider(&self, provider: Value) -> AcpResult<Value> {
        let inner = &self.inner;
        let initialized = inner.initialize().await?;
        Inner::require_capability(
            &initialized,
            "/agentCapabilities/providers",
            "provider configuration",
        )?;
        // Header values are credentials; only their names are logged.
        let mut logged = provider.clone();
        if let Some(headers) = logged.get_mut("headers").and_then(Value::as_object_mut) {
            for value in headers.values_mut() {
                *value = json!("[redacted]");
            }
        }
        inner
            .logged(
                "providers/set",
                &logged,
                inner.client.set_provider(provider),
            )
            .await
    }

    pub async fn disable_provider(&self, provider_id: &str) -> AcpResult<Value> {
        let inner = &self.inner;
        let initialized = inner.initialize().await?;
        Inner::require_capability(
            &initialized,
            "/agentCapabilities/providers",
            "provider configuration",
        )?;
        let payload = json!({ "providerId": provider_id });
        inner
            .logged(
                "providers/disable",
                &payload,
                inner.client.disable_provider(payload.clone()),
            )
            .await
    }

    pub async fn logout(&self) -> AcpResult<Value> {
        let inner = &self.inner;
        let initialized = inner.initialize().await?;
        Inner::require_capability(&initialized, "/agentCapabilities/auth/logout", "logout")?;
        inner
            .logged("logout", &json!({}), inner.client.logout(json!({})))
            .await
    }

    /// Sends a prompt (without `sessionId`) and waits for the turn to end.
    pub async fn prompt(&self, payload: Value, options: PromptOptions) -> AcpResult<Value> {
        let inner = &self.inner;
        let _serial = inner.prompt_serialization.lock().await;
        let (task, mut guard) = {
            let _dispatch = inner.prompt_dispatch.lock().await;
            let mut state = inner.lock();
            inner.ensure_connected(&state)?;
            let started = state
                .started
                .clone()
                .ok_or_else(|| AcpError::transport("ACP session runtime has not been started"))?;
            inner.close_active_assistant_segment(&mut state);
            state.assistant_updates_open = true;
            let mut request = payload;
            request["sessionId"] = json!(started.session_id);
            let (queued_sender, queued) = watch::channel(false);
            let (completed_sender, completed) = watch::channel(None);
            let task = tokio::spawn({
                let inner = inner.clone();
                async move {
                    let (handed_over, handed_over_signal) = oneshot::channel();
                    let mark_queued = async {
                        let _ = handed_over_signal.await;
                        queued_sender.send_replace(true);
                    };
                    let prompt = inner.logged(
                        "session/prompt",
                        &request,
                        inner.client.prompt(request.clone(), Some(handed_over)),
                    );
                    tokio::join!(prompt, mark_queued).0
                }
            });
            state.next_token += 1;
            let token = state.next_token;
            let abort = task.abort_handle();
            state.active_prompt = Some(ActivePrompt {
                token,
                abort: abort.clone(),
                queued,
                completed,
            });
            let guard = PromptGuard {
                inner,
                token,
                abort,
                completed: completed_sender,
                outcome: None,
                released: false,
            };
            (task, guard)
        };
        if let Some(dispatched) = options.dispatched {
            let _ = dispatched.send(());
        }
        let behavior = inner.options.cancel_behavior;
        let mut task = task;
        let released = async {
            let released = match options.released {
                Some(released) => released.await.is_ok(),
                None => false,
            };
            if !released {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            joined = &mut task => {
                let result = join_prompt_result(joined, behavior);
                if result.is_ok() {
                    inner.close_active_assistant_segment(&mut inner.lock());
                }
                guard.outcome = Some(result.as_ref().map(|_| ()).map_err(Clone::clone));
                drop(guard);
                result
            }
            () = released => {
                guard.released = true;
                guard.outcome = Some(Ok(()));
                drop(guard);
                drop(_serial);
                join_prompt_result(task.await, behavior)
            }
        }
    }

    pub async fn cancel(&self) -> AcpResult<()> {
        let inner = &self.inner;
        let waits = inner.options.cancel_behavior == CancelBehavior::WaitForPrompt;
        // A cancel that waits for its prompt holds the dispatch permit, so a next prompt cannot
        // reach the agent ahead of it and take the cancel meant for the prompt before.
        let _dispatch = if waits || !inner.options.interrupt_prompt_on_cancel {
            Some(inner.prompt_dispatch.lock().await)
        } else {
            None
        };
        let started = inner.started()?;
        let active = {
            let state = inner.lock();
            state.active_prompt.as_ref().map(|active| {
                (
                    active.abort.clone(),
                    active.queued.clone(),
                    active.completed.clone(),
                )
            })
        };
        let mut payload = json!({ "sessionId": started.session_id });
        if let Some(meta) = &inner.options.cancel_meta {
            payload["_meta"] = meta.clone();
        }
        let timeout = inner.options.cancel_timeout;
        // An agent drops a cancel that reaches it before the prompt it targets, so the cancel
        // waits until the prompt is queued, for at most the cancel timeout.
        let prompt_queued = async {
            if let Some((_, queued, completed)) = &active {
                let (mut queued, mut completed) = (queued.clone(), completed.clone());
                let _ = tokio::time::timeout(timeout, async {
                    tokio::select! {
                        () = async { let _ = queued.wait_for(|queued| *queued).await; } => {}
                        () = async { let _ = completed.wait_for(Option::is_some).await; } => {}
                    }
                })
                .await;
            }
        };
        if !waits {
            if !inner.options.interrupt_prompt_on_cancel {
                prompt_queued.await;
                return inner.client.cancel(payload).await;
            }
            if let Some((abort, _, _)) = &active {
                abort.abort();
            }
            // Write cancel before a replacement prompt can reach the agent.
            let _ = inner.client.cancel(payload).await;
            return Ok(());
        }
        prompt_queued.await;
        inner.client.cancel(payload).await?;
        let Some((_, _, mut completed)) = active else {
            return Ok(());
        };
        let finished = tokio::time::timeout(timeout, async {
            let outcome = match completed.wait_for(Option::is_some).await {
                Ok(outcome) => outcome.clone().unwrap_or(Ok(())),
                Err(_) => Ok(()),
            };
            let outcome: Result<(), AcpError> = outcome;
            if inner.lock().termination.is_none() {
                inner.drain_events().await;
            }
            outcome
        })
        .await;
        match finished {
            Ok(outcome) => outcome,
            Err(_) => {
                let error = AcpError::call_rpc(
                    "session/cancel",
                    "The ACP agent did not finish cancellation. Its process was stopped.",
                );
                inner.retire(error.clone());
                Err(error)
            }
        }
    }

    /// A session's mode is its `category: "mode"` config option. ACP v1 agents
    /// that only advertise `modes` take `session/set_mode` instead, which ACP v2 removed.
    pub async fn set_mode(&self, mode_id: &str) -> AcpResult<()> {
        let inner = &self.inner;
        let (mode_state, mode_option_id) = {
            let state = inner.lock();
            let mode_option = state.config_options.iter().find(|option| {
                option.get("category").and_then(Value::as_str) == Some("mode")
                    && option.get("type").and_then(Value::as_str) == Some("select")
            });
            (
                state.mode_state.clone(),
                mode_option.map(|option| {
                    option
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned()
                }),
            )
        };
        if mode_state
            .as_ref()
            .is_some_and(|mode_state| mode_state.current_mode_id == mode_id)
        {
            return Ok(());
        }
        if mode_option_id.is_none() && mode_state.is_some() {
            let started = inner.started()?;
            let payload = json!({ "sessionId": started.session_id, "modeId": mode_id });
            inner
                .logged_session_write(
                    "session/set_mode",
                    &payload,
                    inner.client.set_session_mode(payload.clone()),
                )
                .await?;
            inner.update_current_mode_id(mode_id);
            return Ok(());
        }
        let config_id = mode_option_id.unwrap_or_else(|| "mode".to_owned());
        let response = inner
            .set_config_option(&config_id, json!(mode_id), false, false)
            .await?;
        match parse_session_mode_state(&response) {
            Some(reported) => inner.update_current_mode_id(&reported.current_mode_id),
            None => inner.update_current_mode_id(mode_id),
        }
        Ok(())
    }

    /// ACP v1 `session/set_model`.
    pub async fn set_session_model(&self, model_id: &str, meta: Option<Value>) -> AcpResult<Value> {
        let inner = &self.inner;
        let started = inner.started()?;
        let mut payload = json!({ "sessionId": started.session_id, "modelId": model_id });
        if let Some(meta) = meta {
            payload["_meta"] = meta;
        }
        inner
            .logged_session_write(
                "session/set_model",
                &payload,
                inner.client.set_session_model(payload.clone()),
            )
            .await
    }

    /// Writes a session configuration option (`value` is a string or a boolean).
    pub async fn set_config_option(
        &self,
        config_id: &str,
        value: Value,
        options: Option<SetConfigOptionOptions>,
    ) -> AcpResult<Value> {
        let (allow_unlisted, resend) = options.map_or((false, false), |options| {
            (options.allow_unlisted_value, options.resend_current_value)
        });
        self.inner
            .set_config_option(config_id, value, allow_unlisted, resend)
            .await
    }

    /// Selects a model through the session's model config option.
    pub async fn set_model(&self, model: &str) -> AcpResult<()> {
        let started = self.inner.started()?;
        let config_id = started.model_config_id.as_deref().unwrap_or("model");
        self.inner
            .set_config_option(config_id, json!(model), false, false)
            .await
            .map(|_| ())
    }

    pub async fn request(&self, method: &str, payload: Value) -> AcpResult<Value> {
        let inner = &self.inner;
        inner.ensure_connected(&inner.lock())?;
        inner
            .logged(
                method,
                &payload,
                inner.client.request(method, payload.clone()),
            )
            .await
    }

    pub async fn notify(&self, method: &str, payload: Value) -> AcpResult<()> {
        self.inner.ensure_connected(&self.inner.lock())?;
        self.inner.client.notify(method, payload).await
    }

    /// Stops the agent's whole process group.
    pub fn terminate_process_group(&self) {
        self.inner.kill.send_replace(true);
    }
}

async fn drain_stderr(inner: std::sync::Weak<Inner>, stderr: Option<tokio::process::ChildStderr>) {
    let Some(mut stderr) = stderr else {
        return;
    };
    let mut buffer = vec![0_u8; 8_192];
    loop {
        let read = match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let text = String::from_utf8_lossy(&buffer[..read]).into_owned();
        {
            let mut state = inner.lock();
            state.stderr_tail = append_stderr_tail(&state.stderr_tail, &text);
        }
        if let Some(on_stderr) = &inner.options.on_stderr {
            let count = text.chars().count();
            if count > MAX_STDERR_CHUNK_LENGTH {
                on_stderr(
                    &text
                        .chars()
                        .skip(count - MAX_STDERR_CHUNK_LENGTH)
                        .collect::<String>(),
                );
            } else {
                on_stderr(&text);
            }
        }
    }
}

#[cfg(unix)]
fn signal_process_group(pid: Option<u32>, signal: libc::c_int) {
    if let Some(pid) = pid
        .and_then(|pid| libc::pid_t::try_from(pid).ok())
        .filter(|pid| *pid > 1)
    {
        // SAFETY: `kill` has no memory-safety preconditions; the group id is the child this runtime spawned as a group leader.
        unsafe {
            libc::kill(-pid, signal);
        }
    }
}

async fn stop_child(
    child: &mut tokio::process::Child,
    grace: Duration,
) -> Option<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        // The id is only read while the leader is unreaped, so the group id cannot have been reused.
        let pid = child.id();
        signal_process_group(pid, libc::SIGTERM);
        if let Ok(status) = tokio::time::timeout(grace, child.wait()).await {
            // Descendants that ignored SIGTERM are still in the group.
            signal_process_group(pid, libc::SIGKILL);
            return status.ok();
        }
        signal_process_group(pid, libc::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = grace;
    let _ = child.start_kill();
    child.wait().await.ok()
}

async fn supervise_child(
    inner: std::sync::Weak<Inner>,
    mut child: tokio::process::Child,
    stderr_drained: tokio::task::JoinHandle<()>,
    mut kill: watch::Receiver<bool>,
) {
    let pid = child.id();
    let grace = inner.upgrade().map_or(Duration::from_secs(1), |inner| {
        inner.options.process_group_termination_grace
    });
    let status = tokio::select! {
        status = child.wait() => {
            // The leader is gone; whatever it left in its group goes with it.
            #[cfg(unix)]
            signal_process_group(pid, libc::SIGKILL);
            status.ok()
        }
        () = async { let _ = kill.wait_for(|kill| *kill).await; } => stop_child(&mut child, grace).await,
    };
    let _ = tokio::time::timeout(Duration::from_millis(250), stderr_drained).await;
    let Some(inner) = inner.upgrade() else {
        return;
    };
    #[cfg(unix)]
    let signal = status
        .and_then(|status| std::os::unix::process::ExitStatusExt::signal(&status))
        .map(|signal| signal.to_string());
    #[cfg(not(unix))]
    let signal = None;
    inner.record_termination(AcpError::ProcessExited {
        code: status.and_then(|status| status.code()),
        signal,
        pid,
        stderr: None,
    });
}
