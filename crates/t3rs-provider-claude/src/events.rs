//! What a Claude session reports to orchestration.
//!
//! These are the adapter's own narrow events. They carry generated contract types wherever one
//! exists; the provider host folds them into full session, thread and turn snapshots.

use serde::Serialize;
use serde_json::Value;
use t3rs_contracts::{
    OrchestrationV2PlanStep, OrchestrationV2ProviderFailure, OrchestrationV2ProviderRetry,
    OrchestrationV2ProviderSessionStatus, OrchestrationV2ProviderTurnStatus,
    OrchestrationV2UserInputQuestion, ProviderApprovalDecision, ProviderApprovalFullAccessOverride,
    ProviderApprovalOption, ProviderRequestKind,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadDisposition {
    /// The native conversation can take another turn.
    Reusable,
    /// The native conversation is gone; the next turn needs a new one with the thread's history.
    Broken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerStatus {
    Pending,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Running,
    Completed,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeRequestStatus {
    Pending,
    Resolved,
    Cancelled,
}

/// One tool call as a turn item.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolItem {
    /// Claude's tool call id.
    pub id: String,
    pub tool_name: String,
    /// `command_execution`, `file_change`, `dynamic_tool` or `web_search`.
    pub item_type: &'static str,
    pub summary: String,
    pub input: Value,
    pub status: ItemStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    /// The subagent tool call this one ran under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTask {
    pub task_id: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    /// A background command that only sleeps: a timer the agent set to check back.
    pub is_timer: bool,
}

/// What a pending runtime request asks the user.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum RuntimeRequestBody {
    Approval {
        request_kind: ProviderRequestKind,
        tool_name: String,
        summary: String,
        input: Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        full_access_override: Option<ProviderApprovalFullAccessOverride>,
        #[serde(skip_serializing_if = "Option::is_none")]
        options: Option<Vec<ProviderApprovalOption>>,
    },
    UserInput {
        questions: Vec<OrchestrationV2UserInputQuestion>,
    },
    McpElicitation {
        server_name: String,
        message: String,
        options: Vec<ProviderApprovalOption>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum ClaudeEvent {
    #[serde(rename = "provider_session.updated")]
    SessionUpdated {
        status: OrchestrationV2ProviderSessionStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        startup_phase: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        claude_code_version: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_error: Option<String>,
    },
    #[serde(rename = "provider_turn.updated")]
    TurnUpdated {
        provider_turn_id: String,
        status: OrchestrationV2ProviderTurnStatus,
        occurred_at: String,
        /// Claude's session id, the native thread this turn ran on.
        #[serde(skip_serializing_if = "Option::is_none")]
        native_thread_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<Value>,
    },
    /// Unpersisted streaming text; the whole message follows in `message.updated`.
    #[serde(rename = "message.delta")]
    MessageDelta {
        provider_turn_id: String,
        reasoning: bool,
        text: String,
        parent_tool_use_id: Option<String>,
    },
    #[serde(rename = "message.updated")]
    MessageUpdated {
        provider_turn_id: String,
        /// Claude's message id; later frames with the same id replace the text.
        message_id: String,
        reasoning: bool,
        text: String,
        parent_tool_use_id: Option<String>,
    },
    #[serde(rename = "turn_item.updated")]
    ToolUpdated {
        provider_turn_id: String,
        item: ToolItem,
    },
    #[serde(rename = "plan.updated")]
    PlanUpdated {
        provider_turn_id: String,
        steps: Vec<OrchestrationV2PlanStep>,
    },
    #[serde(rename = "plan.proposed")]
    PlanProposed {
        provider_turn_id: String,
        text: String,
    },
    #[serde(rename = "steer.updated")]
    SteerUpdated {
        message_id: String,
        status: SteerStatus,
    },
    #[serde(rename = "runtime_request.updated")]
    RuntimeRequestUpdated {
        request_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        provider_turn_id: Option<String>,
        status: RuntimeRequestStatus,
        /// Present while pending.
        #[serde(skip_serializing_if = "Option::is_none")]
        body: Option<RuntimeRequestBody>,
        #[serde(skip_serializing_if = "Option::is_none")]
        decision: Option<ProviderApprovalDecision>,
        occurred_at: String,
    },
    #[serde(rename = "background_work.updated")]
    BackgroundWorkUpdated {
        pending: bool,
        tasks: Vec<BackgroundTask>,
    },
    /// The process that ran these tasks is gone.
    #[serde(rename = "background_work.lost")]
    BackgroundWorkLost { tasks: Vec<BackgroundTask> },
    #[serde(rename = "provider_retry.updated")]
    RetryUpdated {
        provider_turn_id: String,
        retry: OrchestrationV2ProviderRetry,
        failure: OrchestrationV2ProviderFailure,
    },
    #[serde(rename = "compaction.updated")]
    CompactionUpdated {
        provider_turn_id: Option<String>,
        running: bool,
    },
    #[serde(rename = "prompt_suggestion.updated")]
    PromptSuggestion { text: String },
    #[serde(rename = "turn.terminal")]
    TurnTerminal {
        provider_turn_id: String,
        run_ordinal: u64,
        status: OrchestrationV2ProviderTurnStatus,
        failure: Option<OrchestrationV2ProviderFailure>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        thread_disposition: ThreadDisposition,
        /// The prompt never reached Claude's native history.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        prompt_dropped: bool,
        occurred_at: String,
    },
}
