//! One Pi process and the single native session it hosts.
//!
//! All state lives behind one async mutex, which plays the role of the
//! upstream session-event permit: the pump holds it per event, and runtime
//! calls hold it only for their install/send step so dialogs raised during
//! correlated setup requests can still be delivered.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Map, Value};
use t3rs_contracts::{
    DateTimeUtc, MessageId, OrchestrationV2ProviderFailure, OrchestrationV2ProviderFailureClass,
    OrchestrationV2ProviderSession, OrchestrationV2ProviderSessionStatus,
    OrchestrationV2ProviderThread, OrchestrationV2ProviderThreadStatus, ProviderDriverKind,
    ProviderInstanceId, ProviderSessionId, ProviderTurnId, ThreadId,
};
use tokio::sync::{broadcast, mpsc, Mutex};

use super::content::{
    approval_request_kind, content_text, extension_display_name, message_token_usage,
    parse_compact_command, question, tool_output, ui_response, CompactCommand,
};
use super::rpc::{
    field, find_reported_model, non_negative_integer, number, record, resolve_model_slug, string,
    PiEvent, PiModelRef, PiRpc, PiRpcError, Record, DEFAULT_REQUEST_TIMEOUT,
};
use super::tree::{session_listing, walk_branch, SessionListing};
use super::{PI_CAPABILITIES, PI_DRIVER};
use crate::runtime::adapter::{
    AdapterResult, EnsureThreadInput, EventBus, EventStreamItem, InterruptInput, ResumeThreadInput,
    RuntimeRequestResponseInput, SessionRuntime, SteerInput, ThreadSnapshot, TurnInput,
};
use crate::runtime::clock::{format_iso_millis, parse_iso_millis, Clock};
use crate::runtime::error::{Cause, ProviderAdapterError, ProviderAdapterFailureReason};
use crate::runtime::events::ProviderAdapterEvent;
use crate::runtime::failure::{
    make_provider_failure, make_provider_retry_turn_item, FailureTurnItemInput,
    ProviderFailureInput, RetryItemStatus,
};
use crate::runtime::ids::{self, IdSource};
use crate::runtime::model::ModelSelection;
use crate::runtime::wire::{self, provider_ref, ThreadRow};

/// Inherit Pi's configured default provider and model without calling `set_model`.
const INHERIT_MODEL_SLUG: &str = "default";
const STREAM_FLUSH: Duration = Duration::from_millis(50);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const SESSION_TIMEOUT: Duration = Duration::from_secs(60);
const SHORT_TIMEOUT: Duration = Duration::from_secs(2);
const SETTLE_PROBE_MAX_ATTEMPTS: u64 = 3;
const SETTLE_PROBE_RETRY_DELAY: Duration = Duration::from_millis(100);
const UNSOLICITED_ACTIVITY_ERROR: &str = "Pi started agent work outside an active T3 turn. The session was stopped to prevent invisible tool execution.";
/// Pi 1.4.0 rejects prompts with this when they race a compaction it already started.
const COMPACTING_PROMPT_REJECTION: &str = "Cannot submit a prompt while compaction is in progress";
const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

fn driver() -> ProviderDriverKind {
    ProviderDriverKind::new(PI_DRIVER)
}

fn pi_ref(native_id: &str, strength: &str) -> Value {
    json!(provider_ref(&driver(), native_id, strength))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamKind {
    AssistantMessage,
    Reasoning,
}

struct StreamItem {
    native_item_id: String,
    kind: StreamKind,
    text: String,
    completed: bool,
    flush_scheduled: bool,
    published: bool,
    started_at: DateTimeUtc,
}

struct RetryState {
    retry: Value,
    failure: OrchestrationV2ProviderFailure,
    started_at: DateTimeUtc,
    item_ordinal: u64,
}

struct TreeRefs {
    /// `None` keeps the synthetic ref; `Some(None)` means the turn left nothing on the active branch.
    native_turn_ref: Option<Option<String>>,
    leaf_id: Option<String>,
    retained_native_turn_ids: Option<Vec<String>>,
}

struct ActiveTurn {
    input: TurnInput,
    provider_turn: Value,
    provider_turn_id: ProviderTurnId,
    item_ordinals: HashMap<String, u64>,
    next_item_ordinal: u64,
    message_ordinal: u64,
    stream_items: Vec<StreamItem>,
    tool_args: HashMap<String, Value>,
    tool_started_at: HashMap<String, DateTimeUtc>,
    command_output_bytes: HashMap<String, u64>,
    interrupted: bool,
    native_aborted: bool,
    saw_agent_activity: bool,
    prompt_may_be_command_only: bool,
    latest_compaction_after_tokens: Option<u64>,
    last_live_used_tokens: Option<u64>,
    last_message_usage: Map<String, Value>,
    settle_probe_generation: u64,
    /// An extension may start compaction immediately after Pi emits `agent_settled`.
    settle_when_idle: bool,
    /// Pi fails a cancelled compact's response too; that is a stop, not a turn failure.
    compaction_cancelled: bool,
    manual_compact_in_flight: bool,
    active_compaction: Option<(String, DateTimeUtc)>,
    active_retry: Option<RetryState>,
    failure: Option<OrchestrationV2ProviderFailure>,
    /// Steers Pi queued in send order; it reads them at a step boundary.
    unread_steers: VecDeque<MessageId>,
    /// Captured by Stop while Pi could still answer.
    stop_tree_refs: Option<Option<TreeRefs>>,
    reported_model: Option<String>,
}

impl ActiveTurn {
    fn item_ordinal(&mut self, native_item_id: &str) -> u64 {
        if let Some(existing) = self.item_ordinals.get(native_item_id) {
            return *existing;
        }
        let ordinal = self.next_item_ordinal;
        self.next_item_ordinal += 1;
        self.item_ordinals
            .insert(native_item_id.to_owned(), ordinal);
        ordinal
    }

    fn stream_item_id(&self, content_index: u64) -> String {
        format!(
            "{}:m{}:c{}",
            self.provider_turn_id, self.message_ordinal, content_index
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptKind {
    TurnStart,
    Steer,
}

#[derive(Clone)]
struct PromptSend {
    id: Option<String>,
    provider_turn_id: ProviderTurnId,
    kind: PromptKind,
    record: Record,
    message_id: Option<MessageId>,
}

struct PendingPrompt {
    native_request_id: String,
    method: String,
    approval_key: String,
    expires_at: Option<i64>,
    /// Distinguishes this dialog from a later one reusing the runtime request id.
    token: u64,
    runtime_request: Value,
    node: Value,
    turn_item: Value,
    thread_id: ThreadId,
}

struct ThreadState {
    provider_thread: OrchestrationV2ProviderThread,
    active_turn: Option<ActiveTurn>,
    /// Files an extension moved this thread off; queued turns may still name them.
    superseded_session_files: HashSet<String>,
}

impl ThreadState {
    fn native_id(&self) -> Option<&str> {
        self.provider_thread
            .native_thread_ref
            .as_ref()
            .and_then(|r| r.native_id.as_deref())
    }

    fn is_live_session_of(&self, native_id: Option<&str>) -> bool {
        native_id == self.native_id()
            || native_id.is_some_and(|id| self.superseded_session_files.contains(id))
    }
}

#[derive(Default)]
struct State {
    thread: Option<ThreadState>,
    pending_prompts: HashMap<String, PendingPrompt>,
    pending_prompt_responses: Vec<PromptSend>,
    pending_compact_responses: VecDeque<(ProviderTurnId, PromptKind)>,
    held_prompts: Vec<PromptSend>,
    rejected_held_count: usize,
    native_compacting: bool,
    released_prompt_turn_id: Option<ProviderTurnId>,
    session_approvals: HashSet<String>,
    out_of_turn_extension_errors: Vec<Value>,
    closed: bool,
    stop_requested: bool,
    unsolicited_activity: bool,
    registration_attempted: bool,
    last_native_thread_id: Option<String>,
    applied_model: Option<String>,
    applied_thinking: Option<String>,
    applied_session_name: Option<String>,
    baseline_model: Option<PiModelRef>,
    baseline_thinking: Option<String>,
    context_window: Option<u64>,
    discovered_models: Option<Vec<Value>>,
    model_context_windows: HashMap<String, u64>,
    last_known_leaf: Option<String>,
    leaf_cursor_stale: bool,
    next_prompt_id: u64,
    next_prompt_token: u64,
}

pub struct PiSessionConfig {
    pub instance_id: ProviderInstanceId,
    pub provider_session_id: ProviderSessionId,
    pub thread_id: ThreadId,
    pub cwd: String,
    pub model_selection: ModelSelection,
    pub clock: Arc<dyn Clock>,
    pub ids: Arc<dyn IdSource>,
}

struct Inner {
    driver: ProviderDriverKind,
    instance_id: ProviderInstanceId,
    provider_session_id: ProviderSessionId,
    thread_id: ThreadId,
    rpc: PiRpc,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdSource>,
    bus: EventBus,
    session: StdMutex<OrchestrationV2ProviderSession>,
    state: Mutex<State>,
    /// Serialises thread registration.
    registration: Mutex<()>,
    model_context_windows: StdMutex<HashMap<String, u64>>,
}

/// The session runtime for one `pi --mode rpc` process.
#[derive(Clone)]
pub struct PiSession {
    inner: Arc<Inner>,
}

fn protocol_error(detail: impl Into<String>) -> ProviderAdapterError {
    ProviderAdapterError::protocol(&driver(), detail)
}

fn rpc_cause(error: PiRpcError) -> Cause {
    match &error {
        PiRpcError::Timeout { timeout_ms, .. } => Cause::Timeout(*timeout_ms),
        PiRpcError::Failed {
            exit: Some(exit), ..
        } => Cause::ProcessExited {
            code: exit.code,
            signal: None,
            stderr: None,
        },
        PiRpcError::Failed { .. } => Cause::opaque(error),
    }
}

fn rpc_protocol_error(error: PiRpcError) -> ProviderAdapterError {
    ProviderAdapterError::Protocol {
        driver: driver(),
        detail: "Pi RPC request failed".to_owned(),
        reason: None,
        cause: Some(rpc_cause(error)),
    }
}

fn provider_failure(message: &str, retryable: Option<bool>) -> OrchestrationV2ProviderFailure {
    make_provider_failure(ProviderFailureInput {
        message: Some(message.to_owned()),
        class: Some(OrchestrationV2ProviderFailureClass::ProviderError),
        retryable,
        ..Default::default()
    })
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

impl PiSession {
    /// Wraps a connected Pi process and starts its event pump.
    pub fn start(
        config: PiSessionConfig,
        rpc: PiRpc,
        events: mpsc::UnboundedReceiver<PiEvent>,
    ) -> Self {
        let now = config.clock.now();
        let driver = driver();
        let session = wire::provider_session(wire::SessionRow {
            id: &config.provider_session_id,
            driver: &driver,
            instance_id: &config.instance_id,
            status: OrchestrationV2ProviderSessionStatus::Starting,
            cwd: &config.cwd,
            model: Some(&config.model_selection.model),
            capabilities: &PI_CAPABILITIES,
            created_at: &now,
            updated_at: &now,
            last_error: None,
        });
        let inner = Arc::new(Inner {
            driver,
            instance_id: config.instance_id,
            provider_session_id: config.provider_session_id,
            thread_id: config.thread_id,
            rpc,
            clock: config.clock,
            ids: config.ids,
            bus: EventBus::default(),
            session: StdMutex::new(session),
            state: Mutex::new(State::default()),
            registration: Mutex::new(()),
            model_context_windows: StdMutex::new(HashMap::new()),
        });
        tokio::spawn(Arc::clone(&inner).pump(events));
        Self { inner }
    }

    /// Marks the session ready once the process answered its first request.
    pub fn mark_ready(&self) {
        self.inner
            .update_session(OrchestrationV2ProviderSessionStatus::Ready, Some(None));
    }

    pub fn rpc(&self) -> &PiRpc {
        &self.inner.rpc
    }
}

impl Inner {
    fn emit(&self, value: Value) {
        match serde_json::from_value::<ProviderAdapterEvent>(value) {
            Ok(event) => self.bus.emit(event),
            Err(error) => {
                debug_assert!(false, "pi event did not match the contract: {error}");
                tracing::error!(%error, "dropping pi event that does not match the contract");
            }
        }
    }

    async fn request(&self, value: Value, timeout: Duration) -> Result<Value, PiRpcError> {
        self.rpc.request(record(value), timeout).await
    }

    fn update_session(
        &self,
        status: OrchestrationV2ProviderSessionStatus,
        last_error: Option<Option<String>>,
    ) {
        let snapshot = {
            let mut session = self.session.lock().expect("pi session lock");
            session.status = status.clone();
            if let Some(last_error) = last_error {
                session.last_error = last_error;
            }
            session.updated_at = self.clock.now();
            if status == OrchestrationV2ProviderSessionStatus::Stopped {
                session.extension_statuses = None;
            }
            session.clone()
        };
        self.emit(json!({
            "type": "provider_session.updated",
            "driver": self.driver,
            "providerSession": snapshot,
        }));
    }

    fn set_session_model(&self, model: &str) {
        let snapshot = {
            let mut session = self.session.lock().expect("pi session lock");
            session.model = Some(model.to_owned());
            session.updated_at = self.clock.now();
            session.clone()
        };
        self.emit(json!({
            "type": "provider_session.updated",
            "driver": self.driver,
            "providerSession": snapshot,
        }));
    }

    fn emit_thread(&self, thread: &mut ThreadState, retained: Option<&[String]>) {
        thread.provider_thread.updated_at = self.clock.now();
        let mut event = json!({
            "type": "provider_thread.updated",
            "driver": self.driver,
            "providerThread": thread.provider_thread,
        });
        if let Some(retained) = retained {
            event["retainedNativeTurnIds"] = json!(retained);
        }
        self.emit(event);
    }

    fn emit_steer(&self, turn: &ActiveTurn, message_id: &MessageId, status: &str) {
        self.emit(json!({
            "type": "steer.updated",
            "driver": self.driver,
            "threadId": turn.input.thread_id,
            "runId": turn.input.run_id,
            "messageId": message_id,
            "status": status,
        }));
    }

    fn base_item(
        &self,
        turn: &mut ActiveTurn,
        native_item_id: &str,
        started_at: &str,
        updated_at: &str,
        parent_native_item_id: Option<&str>,
    ) -> Value {
        json!({
            "id": ids::turn_item_from_provider_item(&self.driver, native_item_id),
            "threadId": turn.input.thread_id,
            "runId": turn.input.run_id,
            "nodeId": ids::node_from_provider_item(&self.driver, native_item_id),
            "providerThreadId": turn.input.provider_thread.id,
            "providerTurnId": turn.provider_turn_id,
            "nativeItemRef": pi_ref(native_item_id, "strong"),
            "parentItemId": parent_native_item_id
                .map(|parent| ids::turn_item_from_provider_item(&self.driver, parent)),
            "ordinal": turn.item_ordinal(native_item_id),
            "startedAt": started_at,
            "updatedAt": updated_at,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_item_node(
        &self,
        turn: &ActiveTurn,
        native_item_id: &str,
        kind: &str,
        status: &str,
        started_at: &str,
        completed_at: Option<&str>,
        parent_native_item_id: Option<&str>,
    ) {
        self.emit(json!({
            "type": "node.updated",
            "driver": self.driver,
            "node": {
                "id": ids::node_from_provider_item(&self.driver, native_item_id),
                "threadId": turn.input.thread_id,
                "runId": turn.input.run_id,
                "parentNodeId": match parent_native_item_id {
                    Some(parent) => json!(ids::node_from_provider_item(&self.driver, parent)),
                    None => json!(turn.input.root_node_id),
                },
                "rootNodeId": turn.input.root_node_id,
                "kind": kind,
                "status": status,
                "countsForRun": false,
                "providerThreadId": turn.input.provider_thread.id,
                "providerTurnId": turn.provider_turn_id,
                "nativeItemRef": pi_ref(native_item_id, "strong"),
                "runtimeRequestId": null,
                "checkpointScopeId": null,
                "startedAt": started_at,
                "completedAt": completed_at,
            },
        }));
    }

    fn emit_turn_item(&self, base: Value, extra: Value) {
        let mut item = base;
        if let (Value::Object(item), Value::Object(extra)) = (&mut item, extra) {
            item.extend(extra);
        }
        self.emit(json!({
            "type": "turn_item.updated",
            "driver": self.driver,
            "turnItem": item,
        }));
    }

    fn emit_stream_item(&self, turn: &mut ActiveTurn, index: usize, streaming: bool) {
        turn.stream_items[index].published = true;
        let now = self.clock.now();
        let (native_item_id, kind, text, started_at) = {
            let item = &turn.stream_items[index];
            (
                item.native_item_id.clone(),
                item.kind,
                item.text.clone(),
                item.started_at.clone(),
            )
        };
        let base = self.base_item(turn, &native_item_id, &started_at, &now, None);
        let status = if streaming { "running" } else { "completed" };
        let completed_at = (!streaming).then_some(now.as_str());
        self.emit_item_node(
            turn,
            &native_item_id,
            match kind {
                StreamKind::AssistantMessage => "assistant_message",
                StreamKind::Reasoning => "reasoning",
            },
            status,
            &started_at,
            completed_at,
            None,
        );
        match kind {
            StreamKind::AssistantMessage => {
                let message_id = ids::message_from_provider_item(&self.driver, &native_item_id);
                self.emit_turn_item(
                    base,
                    json!({
                        "status": status,
                        "title": null,
                        "completedAt": completed_at,
                        "type": "assistant_message",
                        "messageId": message_id,
                        "text": text,
                        "streaming": streaming,
                    }),
                );
                self.emit(json!({
                    "type": "message.updated",
                    "driver": self.driver,
                    "message": {
                        "id": message_id,
                        "threadId": turn.input.thread_id,
                        "runId": turn.input.run_id,
                        "nodeId": ids::node_from_provider_item(&self.driver, &native_item_id),
                        "role": "assistant",
                        "text": text,
                        "attachments": [],
                        "streaming": streaming,
                        "createdBy": "agent",
                        "creationSource": "provider",
                        "createdAt": started_at,
                        "updatedAt": now,
                    },
                }));
            }
            StreamKind::Reasoning => self.emit_turn_item(
                base,
                json!({
                    "status": status,
                    "title": null,
                    "completedAt": completed_at,
                    "type": "reasoning",
                    "text": text,
                    "streaming": streaming,
                }),
            ),
        }
    }

    fn stream_item_for(
        &self,
        turn: &mut ActiveTurn,
        kind: StreamKind,
        content_index: u64,
    ) -> usize {
        let native_item_id = turn.stream_item_id(content_index);
        if let Some(index) = turn
            .stream_items
            .iter()
            .position(|item| item.native_item_id == native_item_id)
        {
            return index;
        }
        turn.item_ordinal(&native_item_id);
        turn.stream_items.push(StreamItem {
            native_item_id,
            kind,
            text: String::new(),
            completed: false,
            flush_scheduled: false,
            published: false,
            started_at: self.clock.now(),
        });
        turn.stream_items.len() - 1
    }

    fn complete_stream_item(&self, turn: &mut ActiveTurn, index: usize, text: Option<&str>) {
        let item = &mut turn.stream_items[index];
        if item.completed {
            return;
        }
        item.completed = true;
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            item.text = text.to_owned();
        }
        // A block that was shown and then started again empty still replaces what it showed.
        if item.text.is_empty() && !item.published {
            return;
        }
        self.emit_stream_item(turn, index, false);
    }

    fn complete_open_stream_items(&self, turn: &mut ActiveTurn) {
        for index in 0..turn.stream_items.len() {
            self.complete_stream_item(turn, index, None);
        }
    }

    fn schedule_stream_flush(&self, turn: &mut ActiveTurn, index: usize) {
        let item = &mut turn.stream_items[index];
        if item.flush_scheduled || item.completed {
            return;
        }
        item.flush_scheduled = true;
        let rpc = self.rpc.clone();
        let internal = record(json!({
            "type": "t3.stream_flush",
            "providerTurnId": turn.provider_turn_id,
            "nativeItemId": item.native_item_id,
        }));
        tokio::spawn(async move {
            tokio::time::sleep(STREAM_FLUSH).await;
            rpc.post_internal(internal);
        });
    }

    /// Pi resends the whole output tail on every update; emit only the unseen suffix.
    fn emit_command_output_delta(&self, turn: &mut ActiveTurn, tool_call_id: &str, result: &Value) {
        let text = content_text(field(result, "content"));
        let tail = text.as_bytes();
        let total = field(result, "details")
            .and_then(|details| field(details, "truncation"))
            .and_then(|truncation| non_negative_integer(truncation, "totalBytes"))
            .unwrap_or(tail.len() as u64);
        let previous = turn
            .command_output_bytes
            .insert(tool_call_id.to_owned(), total)
            .unwrap_or(0);
        if total <= previous {
            return;
        }
        let mut start = tail.len().saturating_sub((total - previous) as usize);
        while start < tail.len() && (tail[start] & 0xc0) == 0x80 {
            start += 1;
        }
        let chunk = String::from_utf8_lossy(&tail[start..]);
        if chunk.is_empty() {
            return;
        }
        self.emit(json!({
            "type": "command_output.delta",
            "driver": self.driver,
            "threadId": turn.input.thread_id,
            "itemId": ids::turn_item_from_provider_item(&self.driver, tool_call_id),
            "chunk": chunk,
        }));
    }

    fn emit_tool_item(&self, turn: &mut ActiveTurn, event: &Value, phase: &str) {
        let Some(tool_call_id) = string(event, "toolCallId") else {
            return;
        };
        let tool_name = string(event, "toolName").unwrap_or("tool");
        let parent = string(event, "parentToolCallId");
        let is_shell = tool_name == "bash" || tool_name == "powershell";
        if phase == "update" && is_shell {
            if let Some(partial) = field(event, "partialResult") {
                self.emit_command_output_delta(turn, tool_call_id, partial);
            }
            return;
        }
        if phase == "start" {
            turn.tool_args.insert(
                tool_call_id.to_owned(),
                field(event, "args").cloned().unwrap_or(Value::Null),
            );
        }
        let args = field(event, "args")
            .filter(|args| !args.is_null())
            .cloned()
            .or_else(|| turn.tool_args.get(tool_call_id).cloned())
            .unwrap_or(Value::Null);
        let now = self.clock.now();
        let started_at = turn
            .tool_started_at
            .entry(tool_call_id.to_owned())
            .or_insert_with(|| now.clone())
            .clone();
        let completed = phase == "end";
        let is_error = field(event, "isError") == Some(&Value::Bool(true));
        let result = field(event, if completed { "result" } else { "partialResult" });
        let output_text = content_text(result.and_then(|r| field(r, "content")));
        let status = match (completed, is_error, turn.interrupted) {
            (false, _, _) => "running",
            (true, false, _) => "completed",
            (true, true, true) => "interrupted",
            (true, true, false) => "failed",
        };
        let completed_at = completed.then_some(now.as_str());
        let mut base = self.base_item(turn, tool_call_id, &started_at, &now, parent);
        self.emit_item_node(
            turn,
            tool_call_id,
            "tool_call",
            status,
            &started_at,
            completed_at,
            parent,
        );
        base["status"] = json!(status);
        base["completedAt"] = json!(completed_at);
        base["title"] = json!(tool_name);
        if is_shell {
            let exit_code = result
                .and_then(|r| field(r, "structuredContent"))
                .and_then(|s| number(s, "exit_code"))
                .or_else(|| {
                    result
                        .and_then(|r| field(r, "details"))
                        .and_then(|d| number(d, "exitCode"))
                })
                .filter(|code| code.fract() == 0.0);
            let mut extra = json!({
                "type": "command_execution",
                "input": string(&args, "command").unwrap_or(""),
            });
            if !output_text.is_empty() {
                extra["output"] = json!(output_text);
            }
            if let Some(code) = exit_code {
                extra["exitCode"] = json!(code as i64);
            }
            self.emit_turn_item(base, extra);
            return;
        }
        if tool_name == "edit" || tool_name == "write" {
            let file_name = string(&args, "path")
                .or_else(|| string(&args, "file_path"))
                .map(str::trim)
                .filter(|name| !name.is_empty());
            if let Some(file_name) = file_name {
                let mut extra = json!({"type": "file_change", "fileName": file_name});
                let patch = result
                    .and_then(|r| field(r, "details"))
                    .and_then(|d| string(d, "patch"))
                    .map(str::to_owned)
                    .or_else(|| {
                        (is_error && !output_text.trim().is_empty()).then(|| output_text.clone())
                    });
                if let Some(patch) = patch {
                    extra["diffStr"] = json!(patch);
                }
                if tool_name == "write" {
                    if let Some(content) = string(&args, "content") {
                        extra["newStr"] = json!(content);
                    }
                }
                self.emit_turn_item(base, extra);
                return;
            }
        }
        let mut extra = json!({
            "type": "dynamic_tool",
            "toolName": tool_name,
            "input": if args.is_null() { json!({}) } else { args },
        });
        if let Some(output) = tool_output(result, tool_name) {
            extra["output"] = output;
        }
        self.emit_turn_item(base, extra);
    }

    fn emit_compaction(
        &self,
        turn: &mut ActiveTurn,
        compaction: &(String, DateTimeUtc),
        status: &str,
        details: Value,
    ) {
        let now = self.clock.now();
        let completed_at = (status != "running").then_some(now.as_str());
        self.emit_item_node(
            turn,
            &compaction.0,
            "system",
            status,
            &compaction.1,
            completed_at,
            None,
        );
        let mut base = self.base_item(turn, &compaction.0, &compaction.1, &now, None);
        base["status"] = json!(status);
        base["completedAt"] = json!(completed_at);
        base["title"] = json!(match status {
            "running" => "Compacting context...",
            "completed" => "Context compacted",
            "failed" => "Context compaction failed",
            _ => "Context compaction stopped",
        });
        let mut extra = json!({"type": "compaction", "driver": self.driver});
        if let (Value::Object(extra), Value::Object(details)) = (&mut extra, details) {
            extra.extend(details);
        }
        self.emit_turn_item(base, extra);
    }

    fn emit_retry(
        &self,
        turn: &ActiveTurn,
        retry: &RetryState,
        failure: &OrchestrationV2ProviderFailure,
        status: RetryItemStatus,
        updated_at: &DateTimeUtc,
    ) {
        let Ok(retry_value) = serde_json::from_value(retry.retry.clone()) else {
            return;
        };
        let item = make_provider_retry_turn_item(
            FailureTurnItemInput {
                id: None,
                driver: &self.driver,
                thread_id: &turn.input.thread_id,
                run_id: Some(&turn.input.run_id),
                node_id: Some(&turn.input.root_node_id),
                provider_thread_id: &turn.input.provider_thread.id,
                provider_turn_id: &turn.provider_turn_id,
                item_ordinal: retry.item_ordinal,
                failure,
                retry: Some(&retry_value),
            },
            status,
            &retry.started_at,
            updated_at,
        );
        self.emit(json!({
            "type": "turn_item.updated",
            "driver": self.driver,
            "turnItem": item,
        }));
    }

    fn emit_system_notice(
        &self,
        turn: &mut ActiveTurn,
        native_item_id: &str,
        message: &str,
        level: Option<&str>,
    ) {
        if message.trim().is_empty() {
            return;
        }
        let now = self.clock.now();
        self.emit_item_node(
            turn,
            native_item_id,
            "system",
            "completed",
            &now,
            Some(&now),
            None,
        );
        let mut base = self.base_item(turn, native_item_id, &now, &now, None);
        base["status"] = json!("completed");
        base["completedAt"] = json!(now);
        base["title"] = json!(message);
        let mut extra = json!({"type": "system_notice", "message": message});
        if let Some(level) = level {
            extra["level"] = json!(level);
        }
        self.emit_turn_item(base, extra);
    }

    fn emit_extension_error(&self, st: &mut State, turn: Option<&mut ActiveTurn>, event: &Value) {
        let Some(turn) = turn else {
            st.out_of_turn_extension_errors.push(event.clone());
            return;
        };
        let now = self.clock.now();
        let native_item_id = format!(
            "extension-error:{}:{}",
            turn.provider_turn_id, turn.next_item_ordinal
        );
        let name = extension_display_name(string(event, "extensionPath"));
        let mut message = match string(event, "event") {
            Some(during) => format!("{name} failed during {during}."),
            None => format!("{name} failed."),
        };
        if let Some(detail) = string(event, "error")
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            message.push_str("\n\n");
            message.push_str(&truncate_chars(detail, 2_000));
        }
        let failure = provider_failure(&message, Some(false));
        self.emit_item_node(
            turn,
            &native_item_id,
            "system",
            "failed",
            &now,
            Some(&now),
            None,
        );
        let mut base = self.base_item(turn, &native_item_id, &now, &now, None);
        base["status"] = json!("failed");
        base["completedAt"] = json!(now);
        base["title"] = json!(name);
        self.emit_turn_item(base, json!({"type": "error", "failure": failure}));
    }

    fn settle_prompt(&self, pending: &PendingPrompt, status: &str, resolved_at: &str) {
        let mut request = pending.runtime_request.clone();
        request["status"] = json!(if status == "completed" {
            "resolved"
        } else {
            status
        });
        request["resolvedAt"] = json!(resolved_at);
        self.emit(json!({
            "type": "runtime_request.updated",
            "driver": self.driver,
            "threadId": pending.thread_id,
            "runtimeRequest": request,
        }));
        let mut node = pending.node.clone();
        node["status"] = json!(status);
        node["completedAt"] = json!(resolved_at);
        self.emit(json!({"type": "node.updated", "driver": self.driver, "node": node}));
        let mut item = pending.turn_item.clone();
        item["status"] = json!(status);
        item["completedAt"] = json!(resolved_at);
        item["updatedAt"] = json!(resolved_at);
        self.emit(json!({"type": "turn_item.updated", "driver": self.driver, "turnItem": item}));
    }

    fn cancel_prompt(&self, pending: &PendingPrompt, resolved_at: &str) {
        let _ = self.rpc.send(record(json!({
            "type": "extension_ui_response",
            "id": pending.native_request_id,
            "cancelled": true,
        })));
        self.settle_prompt(pending, "cancelled", resolved_at);
    }

    fn cancel_pending_prompts(&self, st: &mut State, resolved_at: &str) {
        let mut pending: Vec<PendingPrompt> = st.pending_prompts.drain().map(|(_, p)| p).collect();
        pending.sort_by_key(|p| p.token);
        for prompt in &pending {
            self.cancel_prompt(prompt, resolved_at);
        }
    }

    fn handle_ui_request(&self, st: &mut State, mut turn: Option<&mut ActiveTurn>, event: &Value) {
        let Some(method) = string(event, "method") else {
            return;
        };
        let native_request_id = string(event, "id");
        if method == "notify" {
            if let Some(turn) = turn {
                let level = string(event, "notifyType")
                    .filter(|level| matches!(*level, "warning" | "error"))
                    .unwrap_or("info");
                let id = format!(
                    "notify:{}:{}",
                    turn.provider_turn_id, turn.next_item_ordinal
                );
                self.emit_system_notice(
                    turn,
                    &id,
                    string(event, "message").unwrap_or(""),
                    Some(level),
                );
            }
            return;
        }
        if !matches!(method, "select" | "confirm" | "input" | "editor") {
            tracing::debug!(method, "ignoring pi extension UI update");
            return;
        }
        let Some(native_request_id) = native_request_id else {
            return;
        };
        let approval_title = string(event, "title").unwrap_or("");
        let approval_key = format!(
            "{}:{}{}",
            approval_title.encode_utf16().count(),
            approval_title,
            string(event, "message").unwrap_or("")
        );
        if method == "confirm" && st.session_approvals.contains(&approval_key) {
            let _ = self.rpc.send(record(json!({
                "type": "extension_ui_response",
                "id": native_request_id,
                "confirmed": true,
            })));
            return;
        }
        let created_at = self.clock.now();
        // Pi treats zero as no timeout and negative durations as immediate expiry.
        let expires_at = number(event, "timeout")
            .filter(|timeout| *timeout != 0.0)
            .map(|timeout| parse_iso_millis(&created_at).unwrap_or(0) + timeout.max(0.0) as i64);
        let provider_turn_id = turn.as_ref().map(|t| t.provider_turn_id.clone());
        let request_id = ids::runtime_request(
            self.ids.as_ref(),
            &self.driver,
            provider_turn_id.as_ref(),
            Some(native_request_id),
        );
        let node_id = ids::approval_node(&request_id);
        let title = string(event, "title").unwrap_or(method);
        let thread = st.thread.as_ref();
        let thread_id = turn
            .as_ref()
            .map(|t| t.input.thread_id.clone())
            .or_else(|| thread.and_then(|t| t.provider_thread.app_thread_id.clone()))
            .unwrap_or_else(|| self.thread_id.clone());
        let provider_thread_id = thread.map(|t| t.provider_thread.id.clone());
        let run_id = turn.as_ref().map(|t| t.input.run_id.clone());
        let root_node_id = turn.as_ref().map(|t| t.input.root_node_id.clone());
        let runtime_request = json!({
            "id": request_id,
            "nodeId": node_id,
            "providerTurnId": provider_turn_id,
            "nativeRequestRef": pi_ref(native_request_id, "strong"),
            "kind": if method == "confirm" { "command" } else { "user_input" },
            "status": "pending",
            "responseCapability": {"type": "live", "providerSessionId": self.provider_session_id},
            "createdAt": created_at,
            "resolvedAt": null,
        });
        let node = json!({
            "id": node_id,
            "threadId": thread_id,
            "runId": run_id,
            "parentNodeId": root_node_id,
            "rootNodeId": root_node_id.clone().unwrap_or_else(|| node_id.clone()),
            "kind": if method == "confirm" { "approval_request" } else { "user_input_request" },
            "status": "waiting",
            "countsForRun": false,
            "providerThreadId": provider_thread_id,
            "providerTurnId": provider_turn_id,
            "nativeItemRef": pi_ref(native_request_id, "strong"),
            "runtimeRequestId": request_id,
            "checkpointScopeId": null,
            "startedAt": created_at,
            "completedAt": null,
        });
        let ordinal = turn
            .as_mut()
            .map_or(0, |t| t.item_ordinal(native_request_id));
        let mut turn_item = json!({
            "id": ids::approval_turn_item(&request_id),
            "threadId": thread_id,
            "runId": run_id,
            "nodeId": node_id,
            "providerThreadId": provider_thread_id,
            "providerTurnId": provider_turn_id,
            "nativeItemRef": pi_ref(native_request_id, "strong"),
            "parentItemId": null,
            "ordinal": ordinal,
            "status": "waiting",
            "title": title,
            "startedAt": created_at,
            "completedAt": null,
            "updatedAt": created_at,
            "requestId": request_id,
        });
        if method == "confirm" {
            turn_item["type"] = json!("approval_request");
            turn_item["requestKind"] = json!(approval_request_kind(title));
            turn_item["prompt"] = json!(string(event, "message").unwrap_or(title));
        } else {
            turn_item["type"] = json!("user_input_request");
            turn_item["questions"] = json!([question(native_request_id, method, title, event)]);
        }
        self.emit(json!({
            "type": "runtime_request.updated",
            "driver": self.driver,
            "threadId": thread_id,
            "runtimeRequest": runtime_request,
        }));
        self.emit(json!({"type": "node.updated", "driver": self.driver, "node": node}));
        self.emit(
            json!({"type": "turn_item.updated", "driver": self.driver, "turnItem": turn_item}),
        );
        let token = st.next_prompt_token;
        st.next_prompt_token += 1;
        if let Some(expires_at) = expires_at {
            let rpc = self.rpc.clone();
            let delay = (expires_at - parse_iso_millis(&created_at).unwrap_or(expires_at)).max(0);
            let internal = record(json!({
                "type": "t3.ui_request_expired",
                "requestId": request_id,
                "token": token,
            }));
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay as u64)).await;
                rpc.post_internal(internal);
            });
        }
        st.pending_prompts.insert(
            request_id.to_string(),
            PendingPrompt {
                native_request_id: native_request_id.to_owned(),
                method: method.to_owned(),
                approval_key,
                expires_at,
                token,
                runtime_request,
                node,
                turn_item,
                thread_id,
            },
        );
    }

    async fn list_entries(&self, since: Option<&str>, timeout: Duration) -> Option<SessionListing> {
        let mut request = json!({"type": "get_entries"});
        if let Some(since) = since {
            request["since"] = json!(since);
        }
        let data = self.request(request, timeout).await.ok()?;
        session_listing(&data)
    }

    /// Finds the entry that started this turn and the branch head it ended on.
    async fn capture_tree_refs(&self, st: &mut State, timeout: Duration) -> Option<TreeRefs> {
        let cursor_was_stale = st.leaf_cursor_stale;
        let previous_leaf = st.last_known_leaf.clone();
        let full_listing = cursor_was_stale || previous_leaf.is_none();
        let listing = self
            .list_entries(
                if full_listing {
                    None
                } else {
                    previous_leaf.as_deref()
                },
                timeout,
            )
            .await;
        let turn_walk = listing.as_ref().and_then(|listing| {
            walk_branch(
                &listing.entries,
                listing.leaf_id.as_deref(),
                previous_leaf.as_deref(),
            )
        });
        let rewound =
            previous_leaf.is_some() && turn_walk.as_ref().is_some_and(|w| !w.reached_stop);
        // `since` ends at the previous leaf; rewound ancestry needs the whole tree.
        let tree = if rewound && !full_listing {
            self.list_entries(None, timeout).await
        } else {
            listing.clone()
        };
        let (Some(listing), Some(turn_walk), Some(tree)) = (listing, turn_walk, tree) else {
            st.leaf_cursor_stale = true;
            return None;
        };
        st.last_known_leaf = listing.leaf_id.clone();
        st.leaf_cursor_stale = false;
        // Only a complete acyclic root walk proves all survivors, and the old leaf must remain in
        // this tree to prove a rewind rather than a session replacement.
        let branch = match previous_leaf.as_deref() {
            Some(previous) if rewound && tree.entries.contains_key(previous) => {
                walk_branch(&tree.entries, listing.leaf_id.as_deref(), None)
            }
            _ => None,
        };
        Some(TreeRefs {
            // A stale cursor spans earlier turns; keep the synthetic ref to avoid rolling back too far.
            native_turn_ref: if cursor_was_stale {
                None
            } else if let Some(start) = turn_walk.user_entry_ids.last() {
                Some(Some(start.clone()))
            } else if turn_walk.entry_count == 0 {
                Some(None)
            } else {
                None
            },
            leaf_id: listing.leaf_id,
            retained_native_turn_ids: branch
                .filter(|walk| walk.reached_stop)
                .map(|walk| walk.user_entry_ids),
        })
    }

    async fn read_token_usage(&self, turn: &ActiveTurn, updated_at: &str) -> Option<Value> {
        let stats = self
            .request(json!({"type": "get_session_stats"}), SHORT_TIMEOUT)
            .await
            .ok()?;
        let usage = field(&stats, "contextUsage")?;
        let max_tokens = non_negative_integer(usage, "contextWindow").filter(|max| *max > 0)?;
        let used_tokens =
            non_negative_integer(usage, "tokens").or(turn.latest_compaction_after_tokens)?;
        // Stats tokens are whole-session totals; the breakdown is the turn's last message.
        let mut value =
            json!({"usedTokens": used_tokens, "maxTokens": max_tokens, "updatedAt": updated_at});
        if let Value::Object(map) = &mut value {
            map.extend(turn.last_message_usage.clone());
        }
        Some(value)
    }

    fn report_live_usage(&self, st: &State, turn: &mut ActiveTurn, usage: Option<&Value>) {
        let Some(usage) = usage else { return };
        let Some(used) = non_negative_integer(usage, "totalTokens").filter(|used| *used > 0) else {
            return;
        };
        turn.last_message_usage = message_token_usage(usage);
        let Some(window) = st.context_window.filter(|window| *window > 0) else {
            return;
        };
        if turn.last_live_used_tokens == Some(used) {
            return;
        }
        turn.last_live_used_tokens = Some(used);
        let mut usage =
            json!({"usedTokens": used, "maxTokens": window, "updatedAt": self.clock.now()});
        if let Value::Object(map) = &mut usage {
            map.extend(turn.last_message_usage.clone());
        }
        let mut provider_turn = turn.provider_turn.clone();
        provider_turn["tokenUsage"] = usage;
        self.emit(json!({
            "type": "provider_turn.updated",
            "driver": self.driver,
            "threadId": turn.input.thread_id,
            "providerTurn": provider_turn,
        }));
    }

    /// Extensions can move Pi to another session file; later resumes must use that one.
    fn adopt_live_session_file(&self, st: &mut State, state_data: Option<&Value>) {
        let Some(session_file) = state_data.and_then(|data| string(data, "sessionFile")) else {
            return;
        };
        let Some(thread) = st.thread.as_mut() else {
            return;
        };
        let previous = thread.native_id().map(str::to_owned);
        if previous.as_deref() == Some(session_file) {
            return;
        }
        if let Some(previous) = previous {
            thread.superseded_session_files.insert(previous);
        }
        thread.superseded_session_files.remove(session_file);
        thread.provider_thread.native_thread_ref =
            Some(provider_ref(&self.driver, session_file, "strong"));
        st.last_native_thread_id = Some(session_file.to_owned());
    }

    async fn finalize_turn(&self, st: &mut State, mut turn: ActiveTurn, read_usage: bool) {
        let interrupted = turn.interrupted || turn.native_aborted;
        let completed_at = self.clock.now();
        self.complete_open_stream_items(&mut turn);
        if let Some(compaction) = turn.active_compaction.take() {
            let status = if interrupted {
                "cancelled"
            } else if turn.failure.is_none() {
                "completed"
            } else {
                "failed"
            };
            self.emit_compaction(&mut turn, &compaction, status, json!({}));
        }
        if let Some(retry) = turn.active_retry.take() {
            if interrupted {
                self.emit_retry(
                    &turn,
                    &retry,
                    &retry.failure,
                    RetryItemStatus::Interrupted,
                    &completed_at,
                );
            } else if turn.failure.is_none() {
                self.emit_retry(
                    &turn,
                    &retry,
                    &retry.failure,
                    RetryItemStatus::Completed,
                    &completed_at,
                );
            } else {
                turn.active_retry = Some(retry);
            }
        }
        self.cancel_pending_prompts(st, &completed_at);
        // Stop clears Pi's queue, so an unread steer was dropped; otherwise Pi read it before settling.
        while let Some(message_id) = turn.unread_steers.pop_front() {
            self.emit_steer(
                &turn,
                &message_id,
                if interrupted {
                    "cancelled"
                } else {
                    "completed"
                },
            );
        }
        let tree_refs = match turn.stop_tree_refs.take() {
            Some(refs) => refs,
            None => self.capture_tree_refs(st, REQUEST_TIMEOUT).await,
        };
        let token_usage = if read_usage {
            self.read_token_usage(&turn, &completed_at).await
        } else {
            None
        };
        let failure = if interrupted {
            None
        } else {
            turn.failure.clone()
        };
        let mut provider_turn = turn.provider_turn.clone();
        if let Some(Some(native_turn_ref)) =
            tree_refs.as_ref().map(|refs| refs.native_turn_ref.as_ref())
        {
            provider_turn["nativeTurnRef"] = match native_turn_ref {
                Some(id) => pi_ref(id, "strong"),
                None => Value::Null,
            };
        }
        let Some(thread) = st.thread.as_mut() else {
            return;
        };
        if let Some(native_thread_ref) = &thread.provider_thread.native_thread_ref {
            provider_turn["nativeThreadRef"] = json!(native_thread_ref);
        }
        provider_turn["status"] = json!(if interrupted {
            "interrupted"
        } else if failure.is_some() {
            "failed"
        } else {
            "completed"
        });
        provider_turn["completedAt"] = json!(completed_at);
        if let Some(token_usage) = token_usage {
            provider_turn["tokenUsage"] = token_usage;
        }
        if let Some(model) = &turn.reported_model {
            provider_turn["model"] = json!(model);
        }
        self.emit(json!({
            "type": "provider_turn.updated",
            "driver": self.driver,
            "threadId": turn.input.thread_id,
            "providerTurn": provider_turn,
        }));
        thread.provider_thread.status = OrchestrationV2ProviderThreadStatus::Idle;
        if let Some(refs) = &tree_refs {
            thread.provider_thread.native_conversation_head_ref = refs
                .leaf_id
                .as_deref()
                .map(|leaf| provider_ref(&self.driver, leaf, "strong"));
        }
        self.emit_thread(
            thread,
            tree_refs
                .as_ref()
                .and_then(|refs| refs.retained_native_turn_ids.as_deref()),
        );
        let provider_thread_id = thread.provider_thread.id.clone();
        self.update_session(
            if failure.is_some() {
                OrchestrationV2ProviderSessionStatus::Error
            } else {
                OrchestrationV2ProviderSessionStatus::Ready
            },
            Some(failure.as_ref().map(|f| f.message.clone())),
        );
        let mut terminal = json!({
            "type": "turn.terminal",
            "driver": self.driver,
            "providerThreadId": provider_thread_id,
            "providerTurnId": turn.provider_turn_id,
            "runOrdinal": turn.input.run_ordinal,
            "status": if interrupted { "interrupted" } else { "completed" },
            "failure": null,
            "threadDisposition": "reusable",
        });
        if let Some(failure) = failure {
            let failure_item_id = format!("terminal-failure:{}", turn.provider_turn_id);
            if let Some(retry) = &turn.active_retry {
                self.emit_retry(
                    &turn,
                    retry,
                    &failure,
                    RetryItemStatus::Failed,
                    &completed_at,
                );
                terminal["retry"] = retry.retry.clone();
                terminal["retryStartedAt"] = json!(retry.started_at);
            } else {
                let mut base = self.base_item(
                    &mut turn,
                    &failure_item_id,
                    &completed_at,
                    &completed_at,
                    None,
                );
                base["status"] = json!("failed");
                base["title"] = Value::Null;
                base["completedAt"] = json!(completed_at);
                self.emit_turn_item(base, json!({"type": "error", "failure": failure}));
            }
            terminal["status"] = json!("failed");
            terminal["failure"] = json!(failure);
            terminal["failureItemOrdinal"] = json!(turn.item_ordinal(&failure_item_id));
        }
        self.emit(terminal);
    }

    fn schedule_settle_probe(
        self: &Arc<Self>,
        turn: &ActiveTurn,
        settle_after_agent_activity: bool,
        attempt: u64,
        delay: Option<Duration>,
    ) {
        let inner = Arc::clone(self);
        let provider_turn_id = turn.provider_turn_id.clone();
        let generation = turn.settle_probe_generation;
        tokio::spawn(async move {
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            let result = inner
                .request(json!({"type": "get_state"}), SHORT_TIMEOUT)
                .await;
            let mut probe = json!({
                "type": "t3.settle_probe",
                "providerTurnId": provider_turn_id,
                "settleAfterAgentActivity": settle_after_agent_activity,
                "settleProbeGeneration": generation,
                "attempt": attempt,
            });
            // A failed probe must still reach the pump: command-only turns emit no agent events.
            match result {
                Ok(data) => probe["data"] = data,
                Err(_) => probe["probeFailed"] = json!(true),
            }
            inner.rpc.post_internal(record(probe));
        });
    }

    fn send_prompt(&self, st: &mut State, mut prompt: PromptSend) -> Result<(), PiRpcError> {
        if st.native_compacting {
            st.held_prompts.push(prompt);
            return Ok(());
        }
        let id = format!("t3-prompt-{}", st.next_prompt_id);
        st.next_prompt_id += 1;
        let mut outgoing = prompt.record.clone();
        outgoing.insert("id".to_owned(), json!(id));
        self.rpc.send(outgoing)?;
        prompt.id = Some(id);
        st.pending_prompt_responses.push(prompt);
        Ok(())
    }

    fn has_pending_prompt_for(st: &State, turn: &ActiveTurn) -> bool {
        st.pending_prompt_responses
            .iter()
            .any(|pending| pending.provider_turn_id == turn.provider_turn_id)
    }

    fn settle_candidate(turn: &ActiveTurn) -> bool {
        turn.settle_when_idle || (turn.prompt_may_be_command_only && !turn.saw_agent_activity)
    }

    async fn handle_event(self: &Arc<Self>, st: &mut State, event: Value) {
        let kind = string(&event, "type").unwrap_or("").to_owned();
        let mut turn = st
            .thread
            .as_mut()
            .and_then(|thread| thread.active_turn.take());
        let finished = self
            .handle_event_with_turn(st, &mut turn, &kind, &event)
            .await;
        if let Some(turn) = turn {
            if finished {
                self.finalize_turn(st, turn, true).await;
            } else if let Some(thread) = st.thread.as_mut() {
                thread.active_turn = Some(turn);
            }
        }
    }

    /// Returns `true` when the active turn must be finalized.
    async fn handle_event_with_turn(
        self: &Arc<Self>,
        st: &mut State,
        turn_slot: &mut Option<ActiveTurn>,
        kind: &str,
        event: &Value,
    ) -> bool {
        match kind {
            "agent_start" => {
                let Some(turn) = turn_slot else {
                    st.unsolicited_activity = true;
                    self.update_session(
                        OrchestrationV2ProviderSessionStatus::Error,
                        Some(Some(UNSOLICITED_ACTIVITY_ERROR.to_owned())),
                    );
                    self.rpc.terminate().await;
                    return false;
                };
                turn.saw_agent_activity = true;
                turn.native_aborted = false;
                turn.settle_probe_generation += 1;
            }
            "message_start" => {
                let Some(turn) = turn_slot else { return false };
                let role = field(event, "message").and_then(|m| string(m, "role"));
                if role == Some("assistant") {
                    turn.saw_agent_activity = true;
                    turn.message_ordinal += 1;
                }
                if role == Some("user") {
                    if let Some(read) = turn.unread_steers.pop_front() {
                        self.emit_steer(turn, &read, "completed");
                    }
                }
            }
            "message_update" => {
                let Some(turn) = turn_slot else { return false };
                turn.saw_agent_activity = true;
                // Pi sends auto_retry_end only after the message ends; streamed output is recovery.
                if let Some(retry) = turn.active_retry.take() {
                    self.emit_retry(
                        turn,
                        &retry,
                        &retry.failure,
                        RetryItemStatus::Completed,
                        &self.clock.now(),
                    );
                }
                self.report_live_usage(st, turn, field(event, "usage"));
                let Some(delta) = field(event, "assistantMessageEvent") else {
                    return false;
                };
                let delta_type = string(delta, "type").unwrap_or("");
                let content_index = non_negative_integer(delta, "contentIndex").unwrap_or(0);
                match delta_type {
                    "text_start" | "thinking_start" => {
                        // A provider that reconnects mid-block starts it again; its earlier text is abandoned.
                        let id = turn.stream_item_id(content_index);
                        if let Some(item) = turn
                            .stream_items
                            .iter_mut()
                            .find(|item| item.native_item_id == id && !item.completed)
                        {
                            item.text.clear();
                        }
                    }
                    "text_delta" | "thinking_delta" => {
                        let kind = if delta_type == "text_delta" {
                            StreamKind::AssistantMessage
                        } else {
                            StreamKind::Reasoning
                        };
                        let index = self.stream_item_for(turn, kind, content_index);
                        turn.stream_items[index]
                            .text
                            .push_str(string(delta, "delta").unwrap_or(""));
                        self.schedule_stream_flush(turn, index);
                    }
                    "text_end" | "thinking_end" => {
                        let kind = if delta_type == "text_end" {
                            StreamKind::AssistantMessage
                        } else {
                            StreamKind::Reasoning
                        };
                        let index = self.stream_item_for(turn, kind, content_index);
                        let text = string(delta, "content").or_else(|| string(delta, "thinking"));
                        self.complete_stream_item(turn, index, text);
                    }
                    _ => {}
                }
            }
            "message_end" => {
                let Some(turn) = turn_slot else { return false };
                let Some(message) = field(event, "message") else {
                    return false;
                };
                if string(message, "role") != Some("assistant") {
                    return false;
                }
                self.complete_open_stream_items(turn);
                if let (Some(provider), Some(model)) =
                    (string(message, "provider"), string(message, "model"))
                {
                    if !provider.is_empty() && !model.is_empty() {
                        turn.reported_model = Some(format!("{provider}/{model}"));
                    }
                }
                if string(message, "stopReason") == Some("error") && turn.failure.is_none() {
                    turn.failure = Some(provider_failure(
                        string(message, "errorMessage").unwrap_or("Pi reported a model error."),
                        None,
                    ));
                }
            }
            "tool_execution_start" => {
                if let Some(turn) = turn_slot {
                    turn.saw_agent_activity = true;
                    self.emit_tool_item(turn, event, "start");
                }
            }
            "tool_execution_update" => {
                if let Some(turn) = turn_slot {
                    self.emit_tool_item(turn, event, "update");
                }
            }
            "tool_execution_end" => {
                if let Some(turn) = turn_slot {
                    self.emit_tool_item(turn, event, "end");
                }
            }
            "compaction_start" => {
                let Some(turn) = turn_slot else { return false };
                turn.settle_probe_generation += 1;
                if let Some(previous) = turn.active_compaction.take() {
                    self.emit_compaction(turn, &previous, "cancelled", json!({}));
                }
                let compaction = (
                    format!(
                        "compaction:{}:{}",
                        turn.provider_turn_id, turn.next_item_ordinal
                    ),
                    self.clock.now(),
                );
                self.emit_compaction(turn, &compaction, "running", json!({}));
                turn.active_compaction = Some(compaction);
            }
            "compaction_end" => {
                let Some(turn) = turn_slot else { return false };
                let compaction = turn.active_compaction.take().unwrap_or_else(|| {
                    (
                        format!(
                            "compaction:{}:{}",
                            turn.provider_turn_id, turn.next_item_ordinal
                        ),
                        self.clock.now(),
                    )
                });
                let aborted = field(event, "aborted") == Some(&Value::Bool(true));
                turn.compaction_cancelled = aborted;
                match field(event, "result").filter(|result| !result.is_null()) {
                    None if aborted => {
                        self.emit_compaction(turn, &compaction, "cancelled", json!({}))
                    }
                    None => {
                        let message = string(event, "errorMessage")
                            .unwrap_or("Pi context compaction failed.");
                        self.emit_compaction(
                            turn,
                            &compaction,
                            "failed",
                            json!({"summary": truncate_chars(message, 1_000)}),
                        );
                    }
                    Some(result) => {
                        // Clear overflow failures only when compaction will retry.
                        if field(event, "willRetry") == Some(&Value::Bool(true)) {
                            turn.failure = None;
                        }
                        let after = non_negative_integer(result, "estimatedTokensAfter");
                        turn.latest_compaction_after_tokens = after;
                        let mut details = Map::new();
                        if let Some(summary) = string(result, "summary") {
                            details.insert("summary".into(), json!(summary));
                        }
                        if let Some(before) = non_negative_integer(result, "tokensBefore") {
                            details.insert("beforeTokenCount".into(), json!(before));
                        }
                        if let Some(after) = after {
                            details.insert("afterTokenCount".into(), json!(after));
                        }
                        self.emit_compaction(
                            turn,
                            &compaction,
                            "completed",
                            Value::Object(details),
                        );
                    }
                }
                if (turn.settle_when_idle || !turn.saw_agent_activity)
                    && st.released_prompt_turn_id.as_ref() != Some(&turn.provider_turn_id)
                {
                    self.schedule_settle_probe(turn, turn.settle_when_idle, 1, None);
                }
            }
            "auto_retry_start" => {
                let Some(turn) = turn_slot else { return false };
                let now = self.clock.now();
                let attempt = number(event, "attempt").map_or(1, |n| n.trunc().max(1.0) as u64);
                let max_attempts = number(event, "maxAttempts")
                    .map_or(attempt, |n| (n.trunc() as u64).max(attempt));
                let delay = number(event, "delayMs").map_or(0, |n| n.trunc().max(0.0) as u64);
                let failure = provider_failure(
                    string(event, "errorMessage").unwrap_or("Pi provider request failed."),
                    Some(true),
                );
                let current = turn.active_retry.take();
                let item_ordinal = match &current {
                    Some(current) => current.item_ordinal,
                    None => {
                        turn.item_ordinal(&format!("terminal-failure:{}", turn.provider_turn_id))
                    }
                };
                let retry = RetryState {
                    retry: json!({"attempt": attempt, "maxAttempts": max_attempts, "retryDelayMs": delay}),
                    failure,
                    started_at: current.map_or_else(|| now.clone(), |c| c.started_at),
                    item_ordinal,
                };
                self.emit_retry(turn, &retry, &retry.failure, RetryItemStatus::Running, &now);
                turn.active_retry = Some(retry);
            }
            "auto_retry_end" => {
                let Some(turn) = turn_slot else { return false };
                let now = self.clock.now();
                if field(event, "success") == Some(&Value::Bool(true)) {
                    // A successful retry supersedes the failure agent_settled would reuse.
                    if let Some(mut retry) = turn.active_retry.take() {
                        if let Some(attempt) = number(event, "attempt") {
                            retry.retry["attempt"] = json!(attempt.trunc().max(1.0) as u64);
                        }
                        self.emit_retry(
                            turn,
                            &retry,
                            &retry.failure,
                            RetryItemStatus::Completed,
                            &now,
                        );
                    }
                    turn.failure = None;
                    return false;
                }
                let failure = provider_failure(
                    string(event, "finalError").unwrap_or("Pi auto-retry failed."),
                    Some(false),
                );
                let attempt = number(event, "attempt").map_or(1, |n| n.trunc().max(1.0) as u64);
                let current = turn.active_retry.take();
                let item_ordinal = match &current {
                    Some(current) => current.item_ordinal,
                    None => {
                        turn.item_ordinal(&format!("terminal-failure:{}", turn.provider_turn_id))
                    }
                };
                let retry = RetryState {
                    retry: json!({
                        "attempt": attempt,
                        "maxAttempts": current.as_ref().map_or(json!(attempt), |c| c.retry["maxAttempts"].clone()),
                        "retryDelayMs": current.as_ref().map_or(Value::Null, |c| c.retry["retryDelayMs"].clone()),
                    }),
                    failure: failure.clone(),
                    started_at: current.map_or_else(|| now.clone(), |c| c.started_at),
                    item_ordinal,
                };
                self.emit_retry(turn, &retry, &retry.failure, RetryItemStatus::Failed, &now);
                turn.active_retry = Some(retry);
                turn.failure = Some(failure);
            }
            "extension_ui_request" => self.handle_ui_request(st, turn_slot.as_mut(), event),
            "extension_error" => self.emit_extension_error(st, turn_slot.as_mut(), event),
            "agent_settled" => {
                let Some(turn) = turn_slot else { return false };
                if turn.interrupted {
                    let live = self
                        .request(json!({"type": "get_state"}), SHORT_TIMEOUT)
                        .await
                        .ok();
                    self.adopt_live_session_file(st, live.as_ref());
                    return true;
                }
                turn.native_aborted = field(event, "aborted") == Some(&Value::Bool(true));
                turn.settle_when_idle = true;
                turn.settle_probe_generation += 1;
                self.schedule_settle_probe(turn, true, 1, None);
            }
            "response" => return self.handle_response(st, turn_slot, event),
            "t3.stream_flush" => {
                let Some(turn) = turn_slot else { return false };
                if string(event, "providerTurnId") != Some(turn.provider_turn_id.as_str()) {
                    return false;
                }
                let Some(index) = turn.stream_items.iter().position(|item| {
                    Some(item.native_item_id.as_str()) == string(event, "nativeItemId")
                }) else {
                    return false;
                };
                turn.stream_items[index].flush_scheduled = false;
                // Some models send an empty text part on tool-use steps; publishing it would leave an empty message.
                if !turn.stream_items[index].completed && !turn.stream_items[index].text.is_empty()
                {
                    self.emit_stream_item(turn, index, true);
                }
            }
            "t3.ui_request_expired" => {
                let Some(request_id) = string(event, "requestId") else {
                    return false;
                };
                let token = non_negative_integer(event, "token");
                if st.pending_prompts.get(request_id).map(|p| p.token) != token {
                    return false;
                }
                if let Some(pending) = st.pending_prompts.remove(request_id) {
                    self.cancel_prompt(&pending, &self.clock.now());
                }
            }
            "t3.settle_probe" => {
                let Some(turn) = turn_slot else { return false };
                let settle_after_activity =
                    field(event, "settleAfterAgentActivity") == Some(&Value::Bool(true));
                if string(event, "providerTurnId") != Some(turn.provider_turn_id.as_str())
                    || non_negative_integer(event, "settleProbeGeneration")
                        != Some(turn.settle_probe_generation)
                    || (!settle_after_activity && turn.saw_agent_activity)
                    || turn.active_compaction.is_some()
                {
                    return false;
                }
                if turn.manual_compact_in_flight
                    || st
                        .pending_compact_responses
                        .iter()
                        .any(|(id, _)| *id == turn.provider_turn_id)
                    || Self::has_pending_prompt_for(st, turn)
                {
                    turn.settle_when_idle = true;
                    return false;
                }
                if field(event, "probeFailed") == Some(&Value::Bool(true)) {
                    if !settle_after_activity {
                        return true;
                    }
                    let attempt = non_negative_integer(event, "attempt").unwrap_or(1).max(1);
                    if attempt < SETTLE_PROBE_MAX_ATTEMPTS {
                        self.schedule_settle_probe(
                            turn,
                            true,
                            attempt + 1,
                            Some(SETTLE_PROBE_RETRY_DELAY),
                        );
                        return false;
                    }
                    st.stop_requested = true;
                    self.rpc.terminate().await;
                    return false;
                }
                let data = field(event, "data").cloned().unwrap_or(Value::Null);
                if field(&data, "isStreaming") != Some(&Value::Bool(true))
                    && field(&data, "isCompacting") != Some(&Value::Bool(true))
                    && number(&data, "pendingMessageCount").unwrap_or(0.0) == 0.0
                {
                    turn.settle_when_idle = false;
                    self.adopt_live_session_file(st, Some(&data));
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    fn handle_response(
        self: &Arc<Self>,
        st: &mut State,
        turn_slot: &mut Option<ActiveTurn>,
        event: &Value,
    ) -> bool {
        let command = string(event, "command");
        let success = field(event, "success").and_then(Value::as_bool);
        let turn_id = turn_slot.as_ref().map(|t| t.provider_turn_id.clone());
        if command == Some("compact") {
            let pending = st.pending_compact_responses.pop_front();
            let owns = pending.as_ref().map(|(id, _)| id) == turn_id.as_ref();
            let Some(turn) = turn_slot.as_mut().filter(|_| owns && turn_id.is_some()) else {
                return false;
            };
            turn.manual_compact_in_flight = false;
            if success == Some(true) {
                if Self::settle_candidate(turn) {
                    self.schedule_settle_probe(turn, turn.settle_when_idle, 1, None);
                }
                return false;
            }
            if success != Some(false) || turn.active_compaction.is_some() {
                return false;
            }
            if pending.map(|(_, kind)| kind) == Some(PromptKind::Steer) {
                tracing::warn!("pi rejected a compact steer");
                if Self::settle_candidate(turn) {
                    self.schedule_settle_probe(turn, turn.settle_when_idle, 1, None);
                }
                return false;
            }
            if !turn.compaction_cancelled {
                turn.failure = Some(provider_failure(
                    string(event, "error").unwrap_or("Pi compact failed."),
                    None,
                ));
                return true;
            }
            if !turn.saw_agent_activity {
                self.schedule_settle_probe(turn, false, 1, None);
            }
            return false;
        }
        let pending_prompt = if command == Some("prompt") {
            let index = match string(event, "id") {
                None => (!st.pending_prompt_responses.is_empty()).then_some(0),
                Some(id) => st
                    .pending_prompt_responses
                    .iter()
                    .position(|pending| pending.id.as_deref() == Some(id)),
            };
            index.map(|index| st.pending_prompt_responses.remove(index))
        } else {
            None
        };
        let owns = pending_prompt
            .as_ref()
            .is_some_and(|pending| Some(&pending.provider_turn_id) == turn_id.as_ref());
        let error = string(event, "error");
        if success == Some(false)
            && st.native_compacting
            && error.is_some_and(|e| e.starts_with(COMPACTING_PROMPT_REJECTION))
            && owns
        {
            if let Some(pending) = pending_prompt {
                let at = st.rejected_held_count.min(st.held_prompts.len());
                st.held_prompts.insert(at, pending);
                st.rejected_held_count += 1;
            }
            return false;
        }
        let kind = pending_prompt.as_ref().map(|pending| pending.kind);
        let disposition = field(event, "data").and_then(|data| string(data, "disposition"));
        let Some(turn) = turn_slot.as_mut().filter(|_| owns) else {
            return false;
        };
        if success == Some(true)
            && kind == Some(PromptKind::TurnStart)
            && disposition == Some("handled")
        {
            turn.prompt_may_be_command_only = true;
        }
        let idle_candidate =
            Self::settle_candidate(turn) && !Self::has_pending_prompt_for(st, turn);
        match success {
            Some(true) => {
                if let (Some(message_id), Some("queued")) = (
                    pending_prompt.as_ref().and_then(|p| p.message_id.clone()),
                    disposition,
                ) {
                    self.emit_steer(turn, &message_id, "pending");
                    turn.unread_steers.push_back(message_id);
                }
                // Consumed input may emit no agent_settled; probe idle behind preceding native events.
                if idle_candidate {
                    self.schedule_settle_probe(turn, turn.settle_when_idle, 1, None);
                }
                false
            }
            Some(false) => {
                if command == Some("steer") || kind == Some(PromptKind::Steer) {
                    // A rejected steer refuses only that message; its target turn keeps running.
                    tracing::warn!("pi rejected a steer message");
                    if idle_candidate {
                        self.schedule_settle_probe(turn, turn.settle_when_idle, 1, None);
                    }
                    return false;
                }
                if kind == Some(PromptKind::TurnStart) {
                    turn.failure = Some(provider_failure(
                        error.unwrap_or("Pi rejected the prompt."),
                        None,
                    ));
                    return true;
                }
                false
            }
            None => false,
        }
    }

    async fn pump(self: Arc<Self>, mut events: mpsc::UnboundedReceiver<PiEvent>) {
        let down = loop {
            let Some(event) = events.recv().await else {
                break PiRpcError::Failed {
                    operation: "read".to_owned(),
                    detail: None,
                    exit: None,
                };
            };
            let record = match event {
                PiEvent::Record(record) => Value::Object(record),
                PiEvent::Down(error) => break error,
            };
            let mut st = self.state.lock().await;
            match string(&record, "type") {
                Some("compaction_start") => st.native_compacting = true,
                Some("compaction_end") => {
                    st.native_compacting = false;
                    // Send before the handler can probe settlement, so Pi sees the prompt first.
                    st.rejected_held_count = 0;
                    let held = std::mem::take(&mut st.held_prompts);
                    for prompt in held {
                        let current = st
                            .thread
                            .as_ref()
                            .and_then(|t| t.active_turn.as_ref())
                            .filter(|turn| !turn.interrupted)
                            .map(|turn| turn.provider_turn_id.clone());
                        if current.as_ref() != Some(&prompt.provider_turn_id) || st.stop_requested {
                            continue;
                        }
                        let turn_id = prompt.provider_turn_id.clone();
                        if self.send_prompt(&mut st, prompt).is_ok() {
                            st.released_prompt_turn_id = Some(turn_id);
                        }
                    }
                }
                _ => {}
            }
            self.handle_event(&mut st, record).await;
            st.released_prompt_turn_id = None;
        };
        self.on_transport_down(down).await;
    }

    async fn on_transport_down(&self, error: PiRpcError) {
        let mut st = self.state.lock().await;
        // Pi ending while nothing is in flight is an idle exit, not a failure.
        let idle = st.thread.as_ref().is_some_and(|t| t.active_turn.is_none())
            && st.pending_prompts.is_empty()
            && !st.native_compacting;
        st.closed = true;
        let active = st.thread.as_mut().and_then(|t| t.active_turn.take());
        let interrupted = active.as_ref().is_some_and(|turn| turn.interrupted);
        if let Some(mut turn) = active {
            turn.failure = (!interrupted).then(|| {
                make_provider_failure(ProviderFailureInput {
                    message: Some("Pi process exited unexpectedly.".to_owned()),
                    class: Some(OrchestrationV2ProviderFailureClass::TransportError),
                    ..Default::default()
                })
            });
            self.finalize_turn(&mut st, turn, false).await;
        } else {
            let now = self.clock.now();
            self.cancel_pending_prompts(&mut st, &now);
        }
        if st.unsolicited_activity {
            self.update_session(
                OrchestrationV2ProviderSessionStatus::Error,
                Some(Some(UNSOLICITED_ACTIVITY_ERROR.to_owned())),
            );
        } else if st.stop_requested || idle {
            self.update_session(OrchestrationV2ProviderSessionStatus::Stopped, Some(None));
        } else {
            self.update_session(
                OrchestrationV2ProviderSessionStatus::Error,
                Some(Some(
                    if interrupted {
                        "Pi process was stopped."
                    } else {
                        "Pi process exited unexpectedly."
                    }
                    .to_owned(),
                )),
            );
            self.bus.fail(ProviderAdapterError::EventStream {
                driver: self.driver.clone(),
                provider_session_id: self.provider_session_id.clone(),
                detached_thread_id: None,
                raised_by_t3: false,
                cause: Some(rpc_cause(error)),
            });
        }
    }

    fn remember_context_window(&self, st: &mut State, model: Option<&Value>) -> Option<u64> {
        let model = model?;
        let provider = string(model, "provider")?;
        let id = string(model, "id")?;
        let capacity = non_negative_integer(model, "contextWindow").filter(|c| *c > 0)?;
        let slug = format!("{provider}/{id}");
        st.model_context_windows.insert(slug.clone(), capacity);
        self.model_context_windows
            .lock()
            .expect("pi context window lock")
            .insert(slug, capacity);
        Some(capacity)
    }

    async fn discover_models(&self) {
        let Ok(data) = self
            .request(
                json!({"type": "get_available_models"}),
                DEFAULT_REQUEST_TIMEOUT,
            )
            .await
        else {
            return;
        };
        let Some(models) = field(&data, "models").and_then(Value::as_array).cloned() else {
            return;
        };
        let mut st = self.state.lock().await;
        for model in &models {
            self.remember_context_window(&mut st, Some(model));
        }
        st.discovered_models = Some(models);
    }

    /// A failed lifecycle request can leave Pi's previous native session disposed, so stop the process.
    async fn lifecycle_request(&self, value: Value) -> Result<Value, ProviderAdapterError> {
        match self.request(value, SESSION_TIMEOUT).await {
            Ok(result) => Ok(result),
            Err(error) => {
                self.rpc.terminate().await;
                Err(rpc_protocol_error(error))
            }
        }
    }

    async fn register_thread(
        &self,
        thread_id: &ThreadId,
        existing: Option<OrchestrationV2ProviderThread>,
    ) -> Result<OrchestrationV2ProviderThread, ProviderAdapterError> {
        let Ok(_registration) = self.registration.try_lock() else {
            return Err(protocol_error(
                "Cannot register a Pi thread during registration",
            ));
        };
        let resume_id = existing
            .as_ref()
            .and_then(|thread| thread.native_thread_ref.as_ref())
            .and_then(|r| r.native_id.clone());
        let needs_new_session = {
            let mut st = self.state.lock().await;
            if st.thread.as_ref().is_some_and(|t| t.active_turn.is_some()) {
                return Err(protocol_error(
                    "Cannot switch Pi threads while a turn is active",
                ));
            }
            let needs = resume_id.is_none() && st.registration_attempted;
            st.registration_attempted = true;
            needs
        };
        // This probe replaces switch_session as a resume's first request, so it keeps the lifecycle deadline.
        let mut state_data = match &resume_id {
            Some(_) => Some(
                self.request(json!({"type": "get_state"}), SESSION_TIMEOUT)
                    .await
                    .map_err(rpc_protocol_error)?,
            ),
            None => None,
        };
        // Switching replaces the session and reloads extensions, so keep an already attached file.
        let already_on_resume_file = resume_id.as_deref().is_some_and(|resume| {
            state_data
                .as_ref()
                .and_then(|data| string(data, "sessionFile"))
                == Some(resume)
        });
        if !already_on_resume_file && (resume_id.is_some() || needs_new_session) {
            {
                // Failed lifecycle operations can still change native sessions; invalidate bindings and defaults.
                let mut st = self.state.lock().await;
                if let Some(resume) = &resume_id {
                    st.last_native_thread_id = Some(resume.clone());
                }
                st.thread = None;
                st.applied_model = None;
                st.applied_thinking = None;
                st.applied_session_name = None;
                st.baseline_model = None;
                st.baseline_thinking = None;
                st.context_window = None;
            }
            let result = match &resume_id {
                Some(resume) => {
                    self.lifecycle_request(json!({"type": "switch_session", "sessionPath": resume}))
                        .await?
                }
                None => {
                    self.lifecycle_request(json!({"type": "new_session"}))
                        .await?
                }
            };
            if field(&result, "cancelled") == Some(&Value::Bool(true)) {
                return Err(protocol_error(
                    "A Pi extension cancelled the session switch",
                ));
            }
            state_data = None;
        }
        let state_data = match state_data {
            Some(data) => data,
            None => self
                .request(json!({"type": "get_state"}), DEFAULT_REQUEST_TIMEOUT)
                .await
                .map_err(rpc_protocol_error)?,
        };
        if self.state.lock().await.discovered_models.is_none() {
            self.discover_models().await;
        }
        // switch_session accepts a file path, not Pi's display session UUID.
        let Some(native_id) = string(&state_data, "sessionFile").map(str::to_owned) else {
            return Err(protocol_error(
                "get_state returned no persisted sessionFile",
            ));
        };
        let baseline_entries = self
            .request(json!({"type": "get_entries"}), REQUEST_TIMEOUT)
            .await
            .ok();
        let mut st = self.state.lock().await;
        let state_model = field(&state_data, "model");
        st.context_window = self.remember_context_window(&mut st, state_model);
        // Capture each baseline before applying selections so our own choices cannot become Pi defaults.
        if st.baseline_model.is_none() && st.applied_model.is_none() {
            if let Some(model) = state_model {
                if let (Some(provider), Some(id)) = (string(model, "provider"), string(model, "id"))
                {
                    st.baseline_model = Some(PiModelRef {
                        provider: provider.to_owned(),
                        model_id: id.to_owned(),
                    });
                }
            }
        }
        if st.baseline_thinking.is_none() && st.applied_thinking.is_none() {
            st.baseline_thinking = string(&state_data, "thinkingLevel").map(str::to_owned);
            st.applied_thinking = st.baseline_thinking.clone();
        }
        if needs_new_session && st.last_native_thread_id.as_deref() == Some(native_id.as_str()) {
            return Err(protocol_error("Pi did not create a distinct session file"));
        }
        st.last_native_thread_id = Some(native_id.clone());
        let now = self.clock.now();
        let provider_thread = match existing {
            Some(mut thread) => {
                thread.provider_session_id = Some(self.provider_session_id.clone());
                thread.native_thread_ref = Some(provider_ref(&self.driver, &native_id, "strong"));
                if needs_new_session {
                    thread.native_conversation_head_ref = None;
                    thread.context_usage = None;
                }
                thread.status = OrchestrationV2ProviderThreadStatus::Idle;
                thread.updated_at = now;
                thread
            }
            None => {
                let mut thread = wire::provider_thread(ThreadRow {
                    id: ids::provider_thread(&self.driver, None, &native_id),
                    driver: &self.driver,
                    instance_id: &self.instance_id,
                    provider_session_id: Some(&self.provider_session_id),
                    app_thread_id: Some(thread_id),
                    owner_node_id: None,
                    native_thread_id: Some(&native_id),
                    status: OrchestrationV2ProviderThreadStatus::Idle,
                    now: &now,
                });
                thread.pending_background_tasks = Some(Some(Vec::new()));
                thread
            }
        };
        st.thread = Some(ThreadState {
            provider_thread: provider_thread.clone(),
            active_turn: None,
            superseded_session_files: HashSet::new(),
        });
        st.last_known_leaf = baseline_entries
            .as_ref()
            .and_then(|entries| string(entries, "leafId"))
            .map(str::to_owned);
        st.leaf_cursor_stale = baseline_entries.is_none();
        self.emit(json!({
            "type": "provider_thread.updated",
            "driver": self.driver,
            "providerThread": provider_thread,
        }));
        Ok(provider_thread)
    }

    async fn apply_selection(
        &self,
        selection: &ModelSelection,
    ) -> Result<(), ProviderAdapterError> {
        let thinking = selection.string_option("thinking");
        let inherit = selection.model == INHERIT_MODEL_SLUG;
        let (applied_model, applied_thinking, baseline_model, baseline_thinking) = {
            let st = self.state.lock().await;
            (
                st.applied_model.clone(),
                st.applied_thinking.clone(),
                st.baseline_model.clone(),
                st.baseline_thinking.clone(),
            )
        };
        let mut applied_thinking = applied_thinking;
        // pi.setModel and /preset can change the model without an RPC event, so confirm cached
        // selections against Pi before skipping them.
        let model_cached = !inherit && applied_model.as_deref() == Some(selection.model.as_str());
        let mut model_drifted = false;
        if model_cached || (thinking.is_some() && thinking == applied_thinking.as_deref()) {
            let state = self
                .request(json!({"type": "get_state"}), DEFAULT_REQUEST_TIMEOUT)
                .await
                .map_err(rpc_protocol_error)?;
            let live = field(&state, "model").map(|model| {
                format!(
                    "{}/{}",
                    string(model, "provider").unwrap_or("undefined"),
                    string(model, "id").unwrap_or("undefined")
                )
            });
            model_drifted = model_cached && live != applied_model;
            applied_thinking = string(&state, "thinkingLevel").map(str::to_owned);
        }
        let mut new_applied_model = applied_model.clone();
        if inherit {
            if let (Some(_), Some(baseline)) = (&applied_model, &baseline_model) {
                let restored = self
                    .request(
                        json!({"type": "set_model", "provider": baseline.provider, "modelId": baseline.model_id}),
                        DEFAULT_REQUEST_TIMEOUT,
                    )
                    .await
                    .map_err(rpc_protocol_error)?;
                applied_thinking = None;
                new_applied_model = None;
                let mut st = self.state.lock().await;
                st.context_window = self.remember_context_window(&mut st, Some(&restored));
                drop(st);
                self.set_session_model(INHERIT_MODEL_SLUG);
            }
            if let (None, Some(baseline)) = (thinking, &baseline_thinking) {
                if applied_thinking.as_deref() != Some(baseline.as_str()) {
                    self.request(
                        json!({"type": "set_thinking_level", "level": baseline}),
                        DEFAULT_REQUEST_TIMEOUT,
                    )
                    .await
                    .map_err(rpc_protocol_error)?;
                    applied_thinking = Some(baseline.clone());
                }
            }
        } else if model_drifted || applied_model.as_deref() != Some(selection.model.as_str()) {
            // Extensions and models.json edits can add providers after the first discovery.
            let known = {
                let st = self.state.lock().await;
                find_reported_model(
                    &selection.model,
                    st.discovered_models.as_deref().unwrap_or(&[]),
                )
                .is_some()
            };
            if !known {
                self.discover_models().await;
            }
            let parsed = {
                let st = self.state.lock().await;
                resolve_model_slug(
                    &selection.model,
                    st.discovered_models.as_deref().unwrap_or(&[]),
                )
            };
            let Some(parsed) = parsed else {
                return Err(protocol_error(format!(
                    "Pi model '{}' must use provider/model format",
                    selection.model
                )));
            };
            let selected = self
                .request(
                    json!({"type": "set_model", "provider": parsed.provider, "modelId": parsed.model_id}),
                    DEFAULT_REQUEST_TIMEOUT,
                )
                .await
                .map_err(rpc_protocol_error)?;
            // Pi resets thinking to the target model's configured default on set_model.
            applied_thinking = None;
            new_applied_model = Some(selection.model.clone());
            let mut st = self.state.lock().await;
            st.context_window = self.remember_context_window(&mut st, Some(&selected));
            drop(st);
            self.set_session_model(&selection.model);
        }
        if let Some(thinking) = thinking {
            if applied_thinking.as_deref() != Some(thinking) && THINKING_LEVELS.contains(&thinking)
            {
                self.request(
                    json!({"type": "set_thinking_level", "level": thinking}),
                    DEFAULT_REQUEST_TIMEOUT,
                )
                .await
                .map_err(rpc_protocol_error)?;
                applied_thinking = Some(thinking.to_owned());
            }
        }
        let mut st = self.state.lock().await;
        st.applied_model = new_applied_model;
        st.applied_thinking = applied_thinking;
        Ok(())
    }

    /// The prompt text plus inline images. Non-image attachments are referenced by path.
    async fn resolve_prompt_payload(
        &self,
        message: &crate::runtime::adapter::TurnMessage,
    ) -> Result<(String, Vec<Value>), ProviderAdapterError> {
        let mut text = message.text.clone();
        let mut images = Vec::new();
        let mut paths = Vec::new();
        for attachment in &message.attachments {
            let Some(path) = &attachment.path else {
                continue;
            };
            if attachment.mime_type.starts_with("image/") {
                let bytes = tokio::fs::read(path).await.map_err(|error| {
                    ProviderAdapterError::Protocol {
                        driver: self.driver.clone(),
                        detail: "Pi attachment could not be read".to_owned(),
                        reason: Some(ProviderAdapterFailureReason::AttachmentUnreadable),
                        cause: Some(error.into()),
                    }
                })?;
                images.push(json!({
                    "type": "image",
                    "data": base64_encode(&bytes),
                    "mimeType": attachment.mime_type,
                }));
            } else {
                paths.push(format!("- {} ({})", attachment.name, path));
            }
        }
        if !paths.is_empty() {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str("Attached files:\n");
            text.push_str(&paths.join("\n"));
        }
        Ok((text, images))
    }

    async fn clear_native_queue(&self) -> Vec<String> {
        // Pi before 0.84.4 rejects clear_queue; that is not an error.
        let Ok(data) = self
            .request(json!({"type": "clear_queue"}), SHORT_TIMEOUT)
            .await
        else {
            return Vec::new();
        };
        ["steering", "followUp"]
            .iter()
            .filter_map(|key| field(&data, key).and_then(Value::as_array))
            .flatten()
            .filter_map(|text| text.as_str().map(str::to_owned))
            .collect()
    }
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn compact_record(command: &CompactCommand) -> Record {
    match &command.custom_instructions {
        Some(instructions) => {
            record(json!({"type": "compact", "customInstructions": instructions}))
        }
        None => record(json!({"type": "compact"})),
    }
}

#[async_trait]
impl SessionRuntime for PiSession {
    fn instance_id(&self) -> &ProviderInstanceId {
        &self.inner.instance_id
    }

    fn driver(&self) -> &ProviderDriverKind {
        &self.inner.driver
    }

    fn provider_session_id(&self) -> &ProviderSessionId {
        &self.inner.provider_session_id
    }

    fn provider_session(&self) -> OrchestrationV2ProviderSession {
        self.inner.session.lock().expect("pi session lock").clone()
    }

    fn subscribe_events(&self) -> broadcast::Receiver<EventStreamItem> {
        self.inner.bus.subscribe()
    }

    fn model_context_window(&self, selection: &ModelSelection) -> Option<u64> {
        self.inner
            .model_context_windows
            .lock()
            .expect("pi context window lock")
            .get(&selection.model)
            .copied()
    }

    async fn ensure_thread(
        &self,
        input: EnsureThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread> {
        let existing = if input.force_new_native_thread {
            None
        } else {
            input.existing_provider_thread
        };
        self.inner
            .register_thread(&input.thread_id, existing)
            .await
            .map_err(|error| ProviderAdapterError::EnsureThread {
                driver: self.inner.driver.clone(),
                thread_id: input.thread_id.clone(),
                cause: Some(error.into()),
            })
    }

    async fn resume_thread(
        &self,
        input: ResumeThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread> {
        let thread_id = input
            .thread_id
            .clone()
            .or_else(|| input.provider_thread.app_thread_id.clone())
            .unwrap_or_else(|| self.inner.thread_id.clone());
        let provider_thread_id = input.provider_thread.id.clone();
        self.inner
            .register_thread(&thread_id, Some(input.provider_thread))
            .await
            .map_err(|error| ProviderAdapterError::ResumeThread {
                driver: self.inner.driver.clone(),
                provider_session_id: self.inner.provider_session_id.clone(),
                provider_thread_id,
                cause: Some(error.into()),
            })
    }

    async fn compact_thread(&self, mut input: TurnInput) -> AdapterResult<()> {
        input.message.text = "/compact".to_owned();
        self.start_turn(input).await
    }

    async fn start_turn(&self, input: TurnInput) -> AdapterResult<()> {
        let inner = &self.inner;
        let wrap = |error: ProviderAdapterError, refused_before_prompt: bool| {
            ProviderAdapterError::TurnStart {
                driver: inner.driver.clone(),
                thread_id: input.thread_id.clone(),
                provider_thread_id: input.provider_thread.id.clone(),
                run_id: input.run_id.clone(),
                refused_before_prompt,
                cause: Some(error.into()),
            }
        };
        if input.runtime_policy.is_plan() {
            return Err(wrap(
                protocol_error("Pi does not support dedicated Plan mode"),
                true,
            ));
        }
        let wanted_native_id = input
            .provider_thread
            .native_thread_ref
            .as_ref()
            .and_then(|r| r.native_id.clone());
        {
            let st = inner.state.lock().await;
            let Some(thread) = &st.thread else {
                return Err(wrap(
                    protocol_error("Pi session has no registered thread"),
                    true,
                ));
            };
            if thread.active_turn.is_some() {
                return Err(wrap(
                    ProviderAdapterError::Protocol {
                        driver: inner.driver.clone(),
                        detail: format!(
                            "Pi provider thread {} already has an active turn",
                            input.provider_thread.id
                        ),
                        reason: Some(ProviderAdapterFailureReason::PreviousTurnActive),
                        cause: None,
                    },
                    true,
                ));
            }
            if st.closed || st.stop_requested {
                return Err(wrap(
                    protocol_error("Cannot start a Pi turn after session closure"),
                    true,
                ));
            }
            if !thread.is_live_session_of(wanted_native_id.as_deref()) {
                return Err(wrap(
                    protocol_error("Pi turn requested for a different native session"),
                    true,
                ));
            }
        }
        inner
            .apply_selection(&input.model_selection)
            .await
            .map_err(|error| wrap(error, true))?;
        if let Some(title) = input.app_thread.as_ref().map(|thread| thread.title.clone()) {
            let changed =
                inner.state.lock().await.applied_session_name.as_deref() != Some(title.as_str());
            if changed
                && inner
                    .request(
                        json!({"type": "set_session_name", "name": title}),
                        DEFAULT_REQUEST_TIMEOUT,
                    )
                    .await
                    .is_ok()
            {
                inner.state.lock().await.applied_session_name = Some(title);
            }
        }
        // Resolve attachments before installing the turn so a failure cannot strand it.
        let compact = parse_compact_command(&input.message.text);
        let payload = match &compact {
            Some(_) => None,
            None => Some(
                inner
                    .resolve_prompt_payload(&input.message)
                    .await
                    .map_err(|error| wrap(error, true))?,
            ),
        };
        let started_at = inner.clock.now();
        let mut st = inner.state.lock().await;
        let closed = st.closed || st.stop_requested;
        let Some(thread) = st.thread.as_mut().filter(|thread| {
            thread.active_turn.is_none()
                && !closed
                && thread.is_live_session_of(wanted_native_id.as_deref())
        }) else {
            return Err(wrap(
                protocol_error("Pi turn ownership changed before it could start"),
                true,
            ));
        };
        let synthetic_native_turn_id =
            format!("{}:attempt:{}", thread.provider_thread.id, input.attempt_id);
        let provider_turn_id = ids::provider_turn(&inner.driver, &synthetic_native_turn_id);
        let provider_turn = json!({
            "id": provider_turn_id,
            "providerThreadId": input.provider_thread.id,
            "nodeId": input.root_node_id,
            "runAttemptId": input.attempt_id,
            "nativeTurnRef": pi_ref(&synthetic_native_turn_id, "weak"),
            "nativeThreadRef": thread.provider_thread.native_thread_ref,
            "ordinal": input.provider_turn_ordinal,
            "status": "running",
            "startedAt": started_at,
            "completedAt": null,
        });
        let prompt_may_be_command_only = compact.is_some()
            || payload
                .as_ref()
                .is_some_and(|(message, _)| message.trim_start().starts_with('/'));
        // Fork adoption uses the orchestrator-allocated row; preserve that identity in later updates.
        let native_thread_ref = thread.provider_thread.native_thread_ref.clone();
        thread.provider_thread = input.provider_thread.clone();
        thread.provider_thread.native_thread_ref = native_thread_ref;
        thread.provider_thread.status = OrchestrationV2ProviderThreadStatus::Active;
        thread.provider_thread.first_run_ordinal = thread
            .provider_thread
            .first_run_ordinal
            .or(Some(input.run_ordinal));
        thread.provider_thread.last_run_ordinal = Some(input.run_ordinal);
        let turn = ActiveTurn {
            next_item_ordinal: input.provider_turn_ordinal * 100 + 1,
            provider_turn: provider_turn.clone(),
            provider_turn_id: provider_turn_id.clone(),
            item_ordinals: HashMap::new(),
            message_ordinal: 0,
            stream_items: Vec::new(),
            tool_args: HashMap::new(),
            tool_started_at: HashMap::new(),
            command_output_bytes: HashMap::new(),
            interrupted: false,
            native_aborted: false,
            saw_agent_activity: false,
            prompt_may_be_command_only,
            latest_compaction_after_tokens: None,
            last_live_used_tokens: None,
            last_message_usage: Map::new(),
            settle_probe_generation: 0,
            settle_when_idle: false,
            compaction_cancelled: false,
            manual_compact_in_flight: compact.is_some(),
            active_compaction: None,
            active_retry: None,
            failure: None,
            unread_steers: VecDeque::new(),
            stop_tree_refs: None,
            reported_model: None,
            input: input.clone(),
        };
        let sent = match (&compact, payload) {
            (Some(command), _) => {
                let sent = inner.rpc.send(compact_record(command));
                if sent.is_ok() {
                    st.pending_compact_responses
                        .push_back((provider_turn_id.clone(), PromptKind::TurnStart));
                }
                sent
            }
            (None, Some((message, images))) => {
                let mut prompt =
                    json!({"type": "prompt", "message": message, "streamingBehavior": "steer"});
                if !images.is_empty() {
                    prompt["images"] = Value::Array(images);
                }
                inner.send_prompt(
                    &mut st,
                    PromptSend {
                        id: None,
                        provider_turn_id: provider_turn_id.clone(),
                        kind: PromptKind::TurnStart,
                        record: record(prompt),
                        message_id: None,
                    },
                )
            }
            (None, None) => Ok(()),
        };
        if let Err(error) = sent {
            return Err(wrap(rpc_protocol_error(error), true));
        }
        let extension_errors = std::mem::take(&mut st.out_of_turn_extension_errors);
        let thread = st.thread.as_mut().expect("thread checked above");
        thread.active_turn = Some(turn);
        inner.emit(json!({
            "type": "provider_turn.updated",
            "driver": inner.driver,
            "threadId": input.thread_id,
            "providerTurn": provider_turn,
        }));
        inner.emit_thread(thread, None);
        inner.update_session(OrchestrationV2ProviderSessionStatus::Running, Some(None));
        // Errors raised while no turn was active now have an owner to be shown under.
        let mut turn = thread.active_turn.take();
        for error in extension_errors {
            inner.emit_extension_error(&mut st, turn.as_mut(), &error);
        }
        if let Some(thread) = st.thread.as_mut() {
            thread.active_turn = turn;
        }
        Ok(())
    }

    async fn steer_turn(&self, input: SteerInput) -> AdapterResult<()> {
        let inner = &self.inner;
        let wrap = |error: ProviderAdapterError| ProviderAdapterError::SteerRun {
            driver: inner.driver.clone(),
            provider_thread_id: input.provider_thread.id.clone(),
            provider_turn_id: input.provider_turn_id.clone(),
            cause: Some(error.into()),
        };
        let not_active =
            || protocol_error(format!("Pi turn {} is not active", input.provider_turn_id));
        let compact = parse_compact_command(&input.message.text);
        let payload = match &compact {
            Some(_) => None,
            None => Some(
                inner
                    .resolve_prompt_payload(&input.message)
                    .await
                    .map_err(wrap)?,
            ),
        };
        // `prompt` with steer atomically queues or starts; /compact uses its own RPC, which aborts the agent first.
        let mut st = inner.state.lock().await;
        let is_active = st
            .thread
            .as_ref()
            .and_then(|t| t.active_turn.as_ref())
            .is_some_and(|turn| turn.provider_turn_id == input.provider_turn_id);
        if !is_active {
            return Err(wrap(not_active()));
        }
        let sent = match (&compact, payload) {
            (Some(command), _) => {
                let sent = inner.rpc.send(compact_record(command));
                if sent.is_ok() {
                    st.pending_compact_responses
                        .push_back((input.provider_turn_id.clone(), PromptKind::Steer));
                }
                sent
            }
            (None, Some((message, images))) => {
                let mut prompt =
                    json!({"type": "prompt", "message": message, "streamingBehavior": "steer"});
                if !images.is_empty() {
                    prompt["images"] = Value::Array(images);
                }
                inner.send_prompt(
                    &mut st,
                    PromptSend {
                        id: None,
                        provider_turn_id: input.provider_turn_id.clone(),
                        kind: PromptKind::Steer,
                        record: record(prompt),
                        message_id: Some(input.message.message_id.clone()),
                    },
                )
            }
            (None, None) => Ok(()),
        };
        sent.map_err(|error| wrap(rpc_protocol_error(error)))?;
        if let Some(turn) = st.thread.as_mut().and_then(|t| t.active_turn.as_mut()) {
            if compact.is_some() {
                turn.manual_compact_in_flight = true;
            }
            turn.settle_probe_generation += 1;
        }
        Ok(())
    }

    async fn interrupt_turn(&self, input: InterruptInput) -> AdapterResult<()> {
        let inner = &self.inner;
        let wrap = |error: ProviderAdapterError| ProviderAdapterError::Interrupt {
            driver: inner.driver.clone(),
            provider_thread_id: input.provider_thread.id.clone(),
            provider_turn_id: input.provider_turn_id.clone(),
            cause: Some(error.into()),
        };
        let terminate = {
            let mut st = inner.state.lock().await;
            let native_compacting = st.native_compacting;
            let Some(turn) = st
                .thread
                .as_mut()
                .and_then(|t| t.active_turn.as_mut())
                .filter(|turn| turn.provider_turn_id == input.provider_turn_id)
            else {
                return Err(wrap(protocol_error(format!(
                    "Pi turn {} is not active",
                    input.provider_turn_id
                ))));
            };
            turn.interrupted = true;
            // Generic abort misses manual compaction; terminate so Stop covers /compact and recovery.
            let terminate = input.request_runtime_restart
                || turn.settle_when_idle
                || turn.active_compaction.is_some()
                || turn.manual_compact_in_flight
                || native_compacting;
            let settle_when_idle = turn.settle_when_idle;
            if terminate {
                st.stop_requested = true;
            }
            terminate.then_some(settle_when_idle)
        };
        if let Some(settle_when_idle) = terminate {
            if input.request_runtime_restart && !settle_when_idle {
                self.notify_cleared_queue(&input.provider_turn_id).await;
                let _ = inner.request(json!({"type": "abort"}), SHORT_TIMEOUT).await;
            }
            // Capture session identity and rollback refs while Pi can still answer.
            let mut st = inner.state.lock().await;
            let still_active = st
                .thread
                .as_ref()
                .and_then(|t| t.active_turn.as_ref())
                .is_some_and(|turn| turn.provider_turn_id == input.provider_turn_id);
            if still_active {
                let live = inner
                    .request(json!({"type": "get_state"}), SHORT_TIMEOUT)
                    .await
                    .ok();
                inner.adopt_live_session_file(&mut st, live.as_ref());
                let needs_refs = st
                    .thread
                    .as_ref()
                    .and_then(|t| t.active_turn.as_ref())
                    .is_some_and(|turn| turn.stop_tree_refs.is_none());
                if needs_refs {
                    let refs = inner.capture_tree_refs(&mut st, SHORT_TIMEOUT).await;
                    if let Some(turn) = st.thread.as_mut().and_then(|t| t.active_turn.as_mut()) {
                        // Probes answered before Stop may carry a session file the extension already left.
                        turn.settle_probe_generation += 1;
                        turn.stop_tree_refs = Some(refs);
                    }
                }
            }
            drop(st);
            inner.rpc.terminate().await;
            return Ok(());
        }
        self.notify_cleared_queue(&input.provider_turn_id).await;
        if let Err(error) = inner
            .request(json!({"type": "abort"}), DEFAULT_REQUEST_TIMEOUT)
            .await
        {
            let mut st = inner.state.lock().await;
            if let Some(turn) = st.thread.as_mut().and_then(|t| t.active_turn.as_mut()) {
                if turn.provider_turn_id == input.provider_turn_id {
                    turn.interrupted = false;
                }
            }
            return Err(wrap(rpc_protocol_error(error)));
        }
        Ok(())
    }

    async fn respond_to_runtime_request(
        &self,
        input: RuntimeRequestResponseInput,
    ) -> AdapterResult<()> {
        let inner = &self.inner;
        let request_id = input
            .request_id
            .clone()
            .unwrap_or_else(|| t3rs_contracts::RuntimeRequestId::new(""));
        let wrap = |error: ProviderAdapterError| ProviderAdapterError::RuntimeRequestResponse {
            driver: inner.driver.clone(),
            request_id: request_id.clone(),
            cause: Some(error.into()),
        };
        let mut st = inner.state.lock().await;
        let Some(pending) = st.pending_prompts.remove(request_id.as_str()) else {
            return Err(wrap(protocol_error(format!(
                "No pending Pi extension request {request_id}"
            ))));
        };
        let answered_at = inner.clock.now();
        if pending
            .expires_at
            .is_some_and(|expires| parse_iso_millis(&answered_at).unwrap_or(0) >= expires)
        {
            inner.cancel_prompt(&pending, &answered_at);
            return Err(wrap(protocol_error(format!(
                "Pi extension request {request_id} has expired"
            ))));
        }
        let decision = input
            .decision
            .as_ref()
            .and_then(|decision| serde_json::to_value(decision).ok())
            .and_then(|value| value.as_str().map(str::to_owned));
        let answer = input
            .answers
            .as_ref()
            .and_then(|answers| answers.get(&pending.native_request_id));
        let mut response = ui_response(&pending.method, decision.as_deref(), answer);
        response["type"] = json!("extension_ui_response");
        response["id"] = json!(pending.native_request_id);
        if let Err(error) = inner.rpc.send(record(response)) {
            st.pending_prompts.insert(request_id.to_string(), pending);
            return Err(wrap(rpc_protocol_error(error)));
        }
        if pending.method == "confirm" && decision.as_deref() == Some("acceptForSession") {
            st.session_approvals.insert(pending.approval_key.clone());
        }
        inner.settle_prompt(&pending, "completed", &inner.clock.now());
        Ok(())
    }

    async fn read_thread_snapshot(
        &self,
        provider_thread: &OrchestrationV2ProviderThread,
    ) -> AdapterResult<ThreadSnapshot> {
        let inner = &self.inner;
        let wrap = |error: ProviderAdapterError| ProviderAdapterError::ReadThreadSnapshot {
            driver: inner.driver.clone(),
            provider_thread_id: provider_thread.id.clone(),
            cause: Some(error.into()),
        };
        let wanted = provider_thread
            .native_thread_ref
            .as_ref()
            .and_then(|r| r.native_id.clone());
        let bound = {
            let st = inner.state.lock().await;
            st.thread
                .as_ref()
                .filter(|thread| wanted.is_some() && thread.native_id() == wanted.as_deref())
                .map(|thread| thread.provider_thread.clone())
        };
        let (Some(bound), Some(wanted)) = (bound, wanted) else {
            return Err(wrap(protocol_error(
                "Pi snapshot requested for a thread this session does not host",
            )));
        };
        // get_messages contains only the active branch; get_entries would leak abandoned branches into handoffs.
        let data = inner
            .request(json!({"type": "get_messages"}), DEFAULT_REQUEST_TIMEOUT)
            .await
            .map_err(|error| wrap(rpc_protocol_error(error)))?;
        let thread_id = bound
            .app_thread_id
            .clone()
            .unwrap_or_else(|| inner.thread_id.clone());
        let mut messages = Vec::new();
        for (index, message) in field(&data, "messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(role @ ("user" | "assistant")) = string(message, "role") else {
                continue;
            };
            let text = content_text(field(message, "content"));
            if text.is_empty() {
                continue;
            }
            let at = number(message, "timestamp")
                .map(|millis| format_iso_millis(millis as i64))
                .unwrap_or_else(|| bound.created_at.clone());
            let value = json!({
                "id": ids::message_from_provider_item(
                    &inner.driver,
                    &format!("{wanted}:snapshot-message:{index}"),
                ),
                "threadId": thread_id,
                "runId": null,
                "nodeId": null,
                "role": role,
                "text": text,
                "attachments": [],
                "streaming": false,
                "createdBy": if role == "user" { "user" } else { "agent" },
                "creationSource": "provider",
                "createdAt": at,
                "updatedAt": at,
            });
            match serde_json::from_value(value) {
                Ok(message) => messages.push(message),
                Err(error) => {
                    return Err(wrap(ProviderAdapterError::Protocol {
                        driver: inner.driver.clone(),
                        detail: "Pi snapshot message did not match the contract".to_owned(),
                        reason: None,
                        cause: Some(Cause::opaque(error)),
                    }))
                }
            }
        }
        Ok(ThreadSnapshot {
            provider_thread: bound,
            messages,
            reasoning_message_ids: Vec::new(),
            runtime_requests: Vec::new(),
            provider_payload: None,
        })
    }

    async fn close(&self) {
        {
            let mut st = self.inner.state.lock().await;
            st.stop_requested = true;
            if let Some(turn) = st.thread.as_mut().and_then(|t| t.active_turn.as_mut()) {
                turn.interrupted = true;
            }
        }
        self.inner.rpc.terminate().await;
    }
}

impl PiSession {
    /// Abort leaves queued steers for Pi's next prompt, so Stop clears them first and says so.
    async fn notify_cleared_queue(&self, provider_turn_id: &ProviderTurnId) {
        let inner = &self.inner;
        let cleared = inner.clear_native_queue().await;
        if cleared.is_empty() {
            return;
        }
        let mut st = inner.state.lock().await;
        let Some(turn) = st
            .thread
            .as_mut()
            .and_then(|t| t.active_turn.as_mut())
            .filter(|turn| turn.provider_turn_id == *provider_turn_id)
        else {
            return;
        };
        let mut lines = vec![format!(
            "Stop cleared {} queued {} Pi had not read:",
            cleared.len(),
            if cleared.len() == 1 {
                "message"
            } else {
                "messages"
            }
        )];
        // Image-only messages come back as empty text.
        lines.extend(cleared.into_iter().filter(|text| !text.is_empty()));
        let id = format!("queue-cleared:{provider_turn_id}");
        inner.emit_system_notice(turn, &id, &truncate_chars(&lines.join("\n\n"), 2_000), None);
    }
}
