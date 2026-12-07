use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::Stream;
use serde_json::{Map, Value};
use t3rs_contracts::{
    OrchestrationV2ProviderCapabilities, OrchestrationV2ProviderSession,
    OrchestrationV2ProviderThread, ProviderDriverKind, ProviderInstanceId, ProviderSessionId,
    ProviderThreadId,
};
pub use t3rs_core::session_transition::SelectionTransitionPlan;

use super::error::{AdapterResult, ProviderAdapterError};
use super::event::ProviderAdapterEvent;
use super::types::*;

/// A session's events. It ends with an `Err` when the runtime fails, or just ends when
/// the session closes.
pub type EventStream = Pin<Box<dyn Stream<Item = AdapterResult<ProviderAdapterEvent>> + Send>>;

/// One independent subscription to a session's events.
pub struct EventSubscription {
    pub events: EventStream,
    /// Releases the subscription. Dropping the stream does the same.
    pub close: Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>,
}

/// Input to [`ProviderAdapter::plan_selection_transition`].
#[derive(Debug, Clone, PartialEq)]
pub struct SelectionTransitionInput {
    pub current: ModelSelection,
    pub target: ModelSelection,
    pub session_capabilities: OrchestrationV2ProviderCapabilities,
}

/// For providers that take the selection with every turn.
pub fn turn_scoped_selection_transition() -> SelectionTransitionPlan {
    SelectionTransitionPlan::ApplyOnNextTurn
}

/// ACP sessions switch models only when the live session advertised that it can.
pub fn acp_selection_transition(input: &SelectionTransitionInput) -> SelectionTransitionPlan {
    if input.current.model != input.target.model
        && !input
            .session_capabilities
            .sessions
            .supports_model_switch_in_session
    {
        return SelectionTransitionPlan::Reject {
            reason: "The active ACP session does not expose a model-switch capability.".to_owned(),
        };
    }
    SelectionTransitionPlan::ApplyOnNextTurn
}

/// Which optional operations a runtime implements. An unset flag means the
/// corresponding method must not be called; orchestration falls back as upstream does
/// when the method is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuntimeFeatures {
    pub subscribe_events: bool,
    pub pending_background_work: bool,
    pub pending_background_work_for_thread: bool,
    /// Set only if all session background tasks and tool calls end with its process.
    pub background_tasks_end_with_process: bool,
    pub native_turn_kept: bool,
    pub inject_history: bool,
    pub resume_turn: bool,
    pub compact_thread: bool,
    pub apply_model_selection: bool,
    pub apply_thread_title: bool,
    pub stop_task: bool,
    pub await_background_tasks: bool,
    pub stop_subagent: bool,
    pub unload_thread: bool,
    pub upload_feedback: bool,
    pub mcp_apps: bool,
    pub mcp_sign_in: bool,
    pub mcp_reconnect: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnloadThreadInput {
    pub provider_thread: OrchestrationV2ProviderThread,
    /// Wait for native unload before another runtime takes over this thread.
    pub await_closed: bool,
    /// Also hide it from the provider's own clients where it can; resuming must restore it.
    pub archive: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StopSubagentInput {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub native_task_id: String,
    /// A delayed Stop must not interrupt a task resumed after this request.
    pub requested_at: Option<String>,
}

/// Errors of MCP sign-in: the provider's own refusal, or an adapter failure.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum McpSignInError {
    #[error("{}", .0.detail)]
    SignIn(t3rs_contracts::ProviderMcpSignInError),
    #[error(transparent)]
    Adapter(#[from] ProviderAdapterError),
}

fn unsupported<T>(driver: &ProviderDriverKind, operation: &str) -> AdapterResult<T> {
    Err(ProviderAdapterError::Protocol {
        driver: driver.clone(),
        detail: format!("{operation} is not supported by this provider"),
        reason: None,
        cause: None,
        payload: None,
    })
}

/// A live provider session. Upstream `ProviderAdapterV2SessionRuntime`.
///
/// Optional operations default to a protocol error; callers check [`Self::features`]
/// first. Dropping the runtime does not stop the provider: call [`Self::close`].
#[async_trait]
pub trait ProviderSessionRuntime: Send + Sync {
    fn instance_id(&self) -> &ProviderInstanceId;
    fn driver(&self) -> &ProviderDriverKind;
    fn provider_session_id(&self) -> &ProviderSessionId;
    /// The session row as of open.
    fn provider_session(&self) -> OrchestrationV2ProviderSession;

    fn features(&self) -> RuntimeFeatures {
        RuntimeFeatures::default()
    }

    /// False keeps conversations alive when the provider cannot restore them after a restart.
    fn can_resume_after_restart(&self) -> bool {
        true
    }

    /// The single-consumer event stream. `None` once taken.
    fn take_events(&self) -> Option<EventStream>;

    /// Manager runtimes broadcast independent subscriptions.
    async fn subscribe_events(&self) -> Option<EventSubscription> {
        None
    }

    async fn has_pending_background_work(&self) -> bool {
        false
    }

    /// Root-subscription probe; replacement checks opt in to subagents owned by the live process.
    async fn has_pending_background_work_for_thread(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _include_subagents: bool,
    ) -> bool {
        false
    }

    fn model_context_window(&self, _selection: &ModelSelection, _cwd: Option<&str>) -> Option<u64> {
        None
    }

    /// `None` when the runtime has no opinion.
    fn can_reuse_context_usage(
        &self,
        _previous: &ModelSelection,
        _next: &ModelSelection,
    ) -> Option<bool> {
        None
    }

    /// False when the native session no longer holds a cancelled turn's request.
    async fn native_turn_kept(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _native_turn_id: &str,
    ) -> AdapterResult<bool> {
        Ok(true)
    }

    /// Excludes turn-scoped options from native thread load matching.
    fn normalize_thread_load_model_selection(&self, selection: ModelSelection) -> ModelSelection {
        selection
    }

    async fn ensure_thread(
        &self,
        input: EnsureThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread>;

    async fn resume_thread(
        &self,
        input: ResumeThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread>;

    /// `Ok(false)` means the native protocol explicitly does not support history injection.
    async fn inject_history(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _history: HistoricalContext,
    ) -> AdapterResult<bool> {
        Ok(false)
    }

    async fn start_turn(&self, input: TurnInput) -> AdapterResult<()>;

    async fn resume_turn(&self, _input: ResumeTurnInput) -> AdapterResult<()> {
        unsupported(self.driver(), "resumeTurn")
    }

    async fn compact_thread(&self, input: TurnInput) -> AdapterResult<()> {
        Err(ProviderAdapterError::CompactionUnsupported {
            driver: self.driver().clone(),
            provider_thread_id: input.provider_thread.id,
        })
    }

    async fn steer_turn(&self, input: SteerInput) -> AdapterResult<()>;

    /// Applies a thread's new selection to its running process where the provider can.
    async fn apply_model_selection(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _selection: ModelSelection,
    ) -> AdapterResult<()> {
        unsupported(self.driver(), "applyModelSelection")
    }

    /// Renames the provider's native session while its process is running.
    async fn apply_thread_title(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _title: &str,
    ) -> AdapterResult<()> {
        unsupported(self.driver(), "applyThreadTitle")
    }

    async fn stop_task(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _task_id: &str,
    ) -> AdapterResult<()> {
        unsupported(self.driver(), "stopTask")
    }

    /// Marks or unmarks background tasks the agent will resume from. Returns the matched ids;
    /// ids not running on this provider thread change nothing.
    async fn await_background_tasks(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _task_ids: &[String],
        _awaited: bool,
    ) -> AdapterResult<Vec<String>> {
        unsupported(self.driver(), "awaitBackgroundTasks")
    }

    async fn interrupt_turn(&self, input: InterruptInput) -> AdapterResult<()>;

    async fn stop_subagent(
        &self,
        _input: StopSubagentInput,
    ) -> AdapterResult<Option<SubagentOutcome>> {
        unsupported(self.driver(), "stopSubagent")
    }

    async fn unload_thread(&self, _input: UnloadThreadInput) -> AdapterResult<()> {
        unsupported(self.driver(), "unloadThread")
    }

    async fn respond_to_runtime_request(
        &self,
        input: RuntimeRequestResponseInput,
    ) -> AdapterResult<()>;

    async fn read_thread_snapshot(
        &self,
        provider_thread: &OrchestrationV2ProviderThread,
    ) -> AdapterResult<ThreadSnapshot>;

    /// Returns the provider's feedback id.
    async fn upload_feedback(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _reason: Option<&str>,
    ) -> AdapterResult<String> {
        unsupported(self.driver(), "uploadFeedback")
    }

    async fn mcp_list_tools(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _server: &str,
    ) -> AdapterResult<Vec<McpTool>> {
        unsupported(self.driver(), "mcpApps.listTools")
    }

    async fn mcp_call_tool(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _server: &str,
        _tool: &str,
        _arguments: Map<String, Value>,
    ) -> AdapterResult<McpCallToolResult> {
        unsupported(self.driver(), "mcpApps.callTool")
    }

    async fn mcp_read_resource(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _server: &str,
        _uri: &str,
    ) -> AdapterResult<Vec<Value>> {
        unsupported(self.driver(), "mcpApps.readResource")
    }

    /// Returns the page to approve on, when the provider has one.
    async fn mcp_sign_in_start(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _server: &str,
    ) -> Result<Option<String>, McpSignInError> {
        Ok(unsupported(self.driver(), "mcpSignIn.start")?)
    }

    /// Takes the address the browser was sent back to and finishes the sign-in.
    async fn mcp_sign_in_complete(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _server: &str,
        _callback_url: &str,
    ) -> Result<(), McpSignInError> {
        Ok(unsupported(self.driver(), "mcpSignIn.complete")?)
    }

    /// Connects a server again in the live session after T3 signed it in for the gateway.
    async fn mcp_reconnect(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _server: &str,
    ) -> Result<(), McpSignInError> {
        Ok(unsupported(self.driver(), "mcpSignIn.reconnect")?)
    }

    async fn rollback_thread(&self, input: RollbackThreadInput) -> AdapterResult<ThreadSnapshot>;

    async fn fork_thread(
        &self,
        input: ForkThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread>;

    /// Stops the provider and releases everything the session owns. Idempotent.
    async fn close(&self) -> AdapterResult<()>;
}

/// One provider instance's adapter. Upstream `ProviderAdapterV2`.
#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn instance_id(&self) -> &ProviderInstanceId;
    fn driver(&self) -> &ProviderDriverKind;

    /// Set when `open_session` rates the version the runtime reports at its handshake. The
    /// host then skips its own check, which only knows the version from the last status probe.
    fn checks_version_at_handshake(&self) -> bool {
        false
    }

    /// Completes once the provider instance behind this adapter is torn down. Sessions it
    /// opened are dead from then on and must not be reused. `None` when it never retires.
    fn retired(&self) -> Option<BoxFuture<'static, ()>> {
        None
    }

    async fn capabilities(&self) -> AdapterResult<OrchestrationV2ProviderCapabilities>;

    async fn plan_selection_transition(
        &self,
        input: SelectionTransitionInput,
    ) -> AdapterResult<SelectionTransitionPlan>;

    /// True when `steer_turn` on the provider thread's running turn would decline this text.
    /// Runs inside a command decision, so it must not do I/O.
    fn needs_own_turn(&self, _text: &str, _provider_thread_id: &ProviderThreadId) -> bool {
        false
    }

    async fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> AdapterResult<Arc<dyn ProviderSessionRuntime>>;
}
