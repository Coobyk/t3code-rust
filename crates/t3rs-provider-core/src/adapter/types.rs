use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use t3rs_contracts::{
    AgentFeedbackMode, ChatAttachment, CheckpointId, Json, MessageId, NodeId,
    OrchestrationV2Actor, OrchestrationV2AppThread, OrchestrationV2ConversationMessage,
    OrchestrationV2CreationSource, OrchestrationV2HistoricalMessage,
    OrchestrationV2ProviderSession, OrchestrationV2ProviderThread, OrchestrationV2ProviderTurn,
    OrchestrationV2RuntimeRequest, OrchestrationV2Subagent, ProviderApprovalDecision,
    ProviderInteractionMode, ProviderSessionId, ProviderTurnId, RunAttemptId, RunId, RuntimeMode,
    RuntimeRequestId, ScheduledTaskId, ThreadId,
};

/// Upstream `ModelSelection`.
pub type ModelSelection = t3rs_contracts::ProviderSendTurnInputModelSelection;

/// Upstream `ProviderUserInputAnswers`.
pub type ProviderUserInputAnswers = BTreeMap<String, Json>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeWorkspaceFolder {
    pub name: String,
    pub path: String,
    pub is_git_repository: bool,
}

/// The folders of a multi-folder thread besides `cwd`. Single-folder threads omit it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeWorkspace {
    pub folders: Vec<RuntimeWorkspaceFolder>,
    /// Folder paths outside `cwd`. Adapters grant them as writable roots where the provider can.
    pub extra_roots: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimePolicy {
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: ProviderInteractionMode,
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_policy: Option<Json>,
    /// The administrator's ceiling, when a managed policy sets one. `runtime_mode` is already
    /// under it; adapters use it to refuse native mode choices made beside T3 Code's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_runtime_mode: Option<RuntimeMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<RuntimeWorkspace>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnMessage {
    pub message_id: MessageId,
    pub text: String,
    pub attachments: Vec<ChatAttachment>,
    pub created_by: OrchestrationV2Actor,
    pub creation_source: OrchestrationV2CreationSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_task_id: Option<ScheduledTaskId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_thread_id: Option<ThreadId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Starting,
    Ready,
    Running,
    Waiting,
    Stopped,
    Error,
}

/// Labs flag read live on each use.
pub type LiveFlag = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
pub struct OpenSessionInput {
    pub thread_id: ThreadId,
    pub provider_session_id: ProviderSessionId,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    /// Emit `prompt_suggestion.updated` after completed turns, where the provider can.
    pub prompt_suggestions: Option<LiveFlag>,
    pub resume_from_session: Option<OrchestrationV2ProviderSession>,
    pub initial_native_thread_id: Option<String>,
    pub initial_provider_item_identity_version: Option<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnsureThreadInput {
    pub thread_id: ThreadId,
    pub title: Option<String>,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub provider_session_id: Option<ProviderSessionId>,
    pub existing_provider_thread: Option<OrchestrationV2ProviderThread>,
    pub force_new_native_thread: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResumeThreadInput {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub thread_id: Option<ThreadId>,
    pub model_selection: Option<ModelSelection>,
    pub runtime_policy: Option<RuntimePolicy>,
    /// The native session is the only copy of the thread's imported history: fail when it is gone.
    pub imported_native_session: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppContextNote {
    pub key: String,
    pub text: String,
    /// ISO time the note was last set, so a resent note reads as earlier state, not news.
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnInput {
    pub agent_feedback: Option<AgentFeedbackMode>,
    pub app_thread: OrchestrationV2AppThread,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub run_ordinal: u64,
    pub native_thread_has_turns: Option<bool>,
    pub provider_turn_ordinal: u64,
    pub restart_continuation_of_run_id: Option<RunId>,
    pub resume: bool,
    pub attempt_id: RunAttemptId,
    pub root_node_id: NodeId,
    pub provider_thread: OrchestrationV2ProviderThread,
    pub message: TurnMessage,
    /// Leading characters of `message.text` that are inline handoff context, not the user's words.
    pub inline_context_length: Option<usize>,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub app_context: Option<Vec<AppContextNote>>,
}

/// A turn input without a message: the provider continues from its own state.
#[derive(Debug, Clone, PartialEq)]
pub struct ResumeTurnInput {
    pub agent_feedback: Option<AgentFeedbackMode>,
    pub app_thread: OrchestrationV2AppThread,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub run_ordinal: u64,
    pub native_thread_has_turns: Option<bool>,
    pub provider_turn_ordinal: u64,
    pub restart_continuation_of_run_id: Option<RunId>,
    pub attempt_id: RunAttemptId,
    pub root_node_id: NodeId,
    pub provider_thread: OrchestrationV2ProviderThread,
    pub message_id: MessageId,
    pub inline_context_length: Option<usize>,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub app_context: Option<Vec<AppContextNote>>,
}

/// The turn input for adapters without a native resume: an empty server-authored message.
pub fn resume_turn_input(input: ResumeTurnInput) -> TurnInput {
    TurnInput {
        agent_feedback: input.agent_feedback,
        app_thread: input.app_thread,
        thread_id: input.thread_id,
        run_id: input.run_id,
        run_ordinal: input.run_ordinal,
        native_thread_has_turns: input.native_thread_has_turns,
        provider_turn_ordinal: input.provider_turn_ordinal,
        restart_continuation_of_run_id: input.restart_continuation_of_run_id,
        resume: true,
        attempt_id: input.attempt_id,
        root_node_id: input.root_node_id,
        provider_thread: input.provider_thread,
        message: TurnMessage {
            message_id: input.message_id,
            text: String::new(),
            attachments: Vec::new(),
            created_by: OrchestrationV2Actor::User,
            creation_source: OrchestrationV2CreationSource::Server,
            scheduled_task_id: None,
            sender_thread_id: None,
        },
        inline_context_length: input.inline_context_length,
        model_selection: input.model_selection,
        runtime_policy: input.runtime_policy,
        app_context: input.app_context,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SteerInput {
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub provider_thread: OrchestrationV2ProviderThread,
    pub provider_turn_id: ProviderTurnId,
    pub message: TurnMessage,
    /// The selection sent with the message when it differs from the running turn's.
    pub model_selection: Option<ModelSelection>,
    /// The thread's MCP app notes; the adapter sends those the agent has not seen yet.
    pub app_context: Option<Vec<AppContextNote>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InterruptInput {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub provider_turn_id: ProviderTurnId,
    pub request_runtime_restart: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeRequestResponseInput {
    pub request_id: RuntimeRequestId,
    pub decision: Option<ProviderApprovalDecision>,
    pub feedback: Option<String>,
    pub answers: Option<ProviderUserInputAnswers>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadSnapshot {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub messages: Vec<OrchestrationV2ConversationMessage>,
    /// Ids in `messages` that hold the agent's reasoning, not its reply.
    pub reasoning_message_ids: Vec<MessageId>,
    pub runtime_requests: Vec<OrchestrationV2RuntimeRequest>,
    pub provider_payload: Option<Json>,
}

/// The role, text and attachments of the message that started a run.
#[derive(Debug, Clone, PartialEq)]
pub struct RunMessage {
    pub role: String,
    pub text: String,
    pub attachments: Vec<ChatAttachment>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RollbackTarget {
    ThreadStart {
        checkpoint_id: CheckpointId,
    },
    ProviderTurn {
        checkpoint_id: CheckpointId,
        app_run_ordinal: u64,
        provider_turn: Box<OrchestrationV2ProviderTurn>,
        message: Option<RunMessage>,
    },
}

impl RollbackTarget {
    pub fn checkpoint_id(&self) -> &CheckpointId {
        match self {
            Self::ThreadStart { checkpoint_id } | Self::ProviderTurn { checkpoint_id, .. } => {
                checkpoint_id
            }
        }
    }

    pub fn app_run_ordinal(&self) -> u64 {
        match self {
            Self::ThreadStart { .. } => 0,
            Self::ProviderTurn {
                app_run_ordinal, ..
            } => *app_run_ordinal,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RollbackThreadInput {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub target: RollbackTarget,
    pub provider_thread_turns: Vec<OrchestrationV2ProviderTurn>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ForkThreadInput {
    pub source_provider_thread: OrchestrationV2ProviderThread,
    pub source_provider_turns: Option<Vec<OrchestrationV2ProviderTurn>>,
    pub provider_turn_id: Option<ProviderTurnId>,
    /// The message that started the run `provider_turn_id` belongs to.
    pub message: Option<RunMessage>,
    pub target_thread_id: ThreadId,
    pub owner_node_id: Option<NodeId>,
    pub model_selection: Option<ModelSelection>,
    pub runtime_policy: Option<RuntimePolicy>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HistoricalContext {
    pub messages: Vec<OrchestrationV2HistoricalMessage>,
    pub context: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    // Apps reject a `hostContext.toolInfo.tool` without one.
    #[serde(rename = "inputSchema")]
    pub input_schema: Json,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Json>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<Json>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct McpCallToolResult {
    pub content: Vec<Json>,
    #[serde(
        rename = "structuredContent",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub structured_content: Option<Json>,
    #[serde(rename = "isError", default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Json>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubagentOutcomeStatus {
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubagentOutcome {
    pub status: SubagentOutcomeStatus,
    pub completed_at: String,
    pub result: Option<String>,
}

/// Compile-time check that the subagent result stays a nullable string upstream.
#[allow(dead_code)]
fn _subagent_result_shape(subagent: &OrchestrationV2Subagent) -> Option<&String> {
    subagent.result.as_ref()
}
