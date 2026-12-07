//! The adapter event stream consumed by orchestration.
//!
//! Each event is a full-row snapshot of the entity it names, so ingestion
//! upserts by id instead of applying deltas.

use serde::{Deserialize, Serialize};
use t3rs_contracts::{
    DateTimeUtc, MessageId, OrchestrationV2AppThread, OrchestrationV2ConversationMessage,
    OrchestrationV2ExecutionNode, OrchestrationV2PendingBackgroundTask,
    OrchestrationV2PlanArtifact, OrchestrationV2ProviderFailure, OrchestrationV2ProviderRetry,
    OrchestrationV2ProviderSession, OrchestrationV2ProviderThread, OrchestrationV2ProviderTurn,
    OrchestrationV2RuntimeRequest, OrchestrationV2Subagent, OrchestrationV2TurnItem,
    ProviderDriverKind, ProviderInstanceId, ProviderThreadId, ProviderTurnId, RunId,
    RuntimeRequestId, ThreadId, TurnItemId,
};

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerStatus {
    Pending,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnTerminalStatus {
    Completed,
    Interrupted,
    Cancelled,
    Failed,
}

/// Whether the native thread can take another turn after this one ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadDisposition {
    Reusable,
    Broken,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelectionChange {
    pub id: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnTerminal {
    pub driver: ProviderDriverKind,
    #[serde(rename = "providerThreadId")]
    pub provider_thread_id: ProviderThreadId,
    #[serde(rename = "providerTurnId")]
    pub provider_turn_id: ProviderTurnId,
    #[serde(rename = "runOrdinal")]
    pub run_ordinal: u64,
    pub status: TurnTerminalStatus,
    /// Present exactly when `status` is `failed`.
    pub failure: Option<OrchestrationV2ProviderFailure>,
    #[serde(
        rename = "failureItemOrdinal",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub failure_item_ordinal: Option<u64>,
    #[serde(
        rename = "failureItemId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub failure_item_id: Option<TurnItemId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<OrchestrationV2ProviderRetry>,
    #[serde(
        rename = "retryStartedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub retry_started_at: Option<DateTimeUtc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(rename = "threadDisposition")]
    pub thread_disposition: ThreadDisposition,
    /// The provider never saw the prompt, so it may be resent.
    #[serde(rename = "promptDropped", default, skip_serializing_if = "is_false")]
    pub prompt_dropped: bool,
    #[serde(
        rename = "childTurnsContinue",
        default,
        skip_serializing_if = "is_false"
    )]
    pub child_turns_continue: bool,
    #[serde(
        rename = "retainedRuntimeRequestIds",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub retained_runtime_request_ids: Option<Vec<RuntimeRequestId>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ProviderAdapterEvent {
    #[serde(rename = "app_thread.created")]
    AppThreadCreated {
        driver: ProviderDriverKind,
        #[serde(rename = "appThread")]
        app_thread: Box<OrchestrationV2AppThread>,
        #[serde(
            rename = "createOnly",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        create_only: Option<bool>,
    },
    #[serde(rename = "provider_session.updated")]
    ProviderSessionUpdated {
        driver: ProviderDriverKind,
        #[serde(rename = "providerSession")]
        provider_session: Box<OrchestrationV2ProviderSession>,
    },
    #[serde(rename = "provider_thread.updated")]
    ProviderThreadUpdated {
        driver: ProviderDriverKind,
        #[serde(rename = "providerThread")]
        provider_thread: Box<OrchestrationV2ProviderThread>,
        #[serde(
            rename = "pendingBackgroundWork",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        pending_background_work: Option<bool>,
        #[serde(
            rename = "sessionScoped",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_scoped: Option<bool>,
        #[serde(
            rename = "retainedNativeTurnIds",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        retained_native_turn_ids: Option<Vec<String>>,
    },
    #[serde(rename = "thread_model_selection.updated")]
    ThreadModelSelectionUpdated {
        driver: ProviderDriverKind,
        #[serde(rename = "threadId")]
        thread_id: ThreadId,
        #[serde(rename = "instanceId")]
        instance_id: ProviderInstanceId,
        changes: Vec<ModelSelectionChange>,
    },
    #[serde(rename = "provider_turn.updated")]
    ProviderTurnUpdated {
        driver: ProviderDriverKind,
        #[serde(rename = "threadId", default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<ThreadId>,
        #[serde(rename = "providerTurn")]
        provider_turn: Box<OrchestrationV2ProviderTurn>,
        #[serde(
            rename = "retainedRuntimeRequestIds",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        retained_runtime_request_ids: Option<Vec<RuntimeRequestId>>,
    },
    #[serde(rename = "node.updated")]
    NodeUpdated {
        driver: ProviderDriverKind,
        node: Box<OrchestrationV2ExecutionNode>,
    },
    #[serde(rename = "subagent.updated")]
    SubagentUpdated {
        driver: ProviderDriverKind,
        subagent: Box<OrchestrationV2Subagent>,
    },
    #[serde(rename = "message.updated")]
    MessageUpdated {
        driver: ProviderDriverKind,
        message: Box<OrchestrationV2ConversationMessage>,
    },
    #[serde(rename = "turn_item.updated")]
    TurnItemUpdated {
        driver: ProviderDriverKind,
        #[serde(rename = "turnItem")]
        turn_item: Box<OrchestrationV2TurnItem>,
        #[serde(
            rename = "sessionScoped",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_scoped: Option<bool>,
    },
    #[serde(rename = "steer.updated")]
    SteerUpdated {
        driver: ProviderDriverKind,
        #[serde(rename = "threadId")]
        thread_id: ThreadId,
        #[serde(rename = "runId")]
        run_id: RunId,
        #[serde(rename = "messageId")]
        message_id: MessageId,
        status: SteerStatus,
        #[serde(rename = "atPromptStart", default, skip_serializing_if = "is_false")]
        at_prompt_start: bool,
    },
    #[serde(rename = "background_work.updated")]
    BackgroundWorkUpdated {
        driver: ProviderDriverKind,
        #[serde(rename = "providerTurnId")]
        provider_turn_id: ProviderTurnId,
        pending: bool,
    },
    #[serde(rename = "background_work.lost")]
    BackgroundWorkLost {
        driver: ProviderDriverKind,
        #[serde(rename = "threadId")]
        thread_id: ThreadId,
        #[serde(rename = "providerThreadId")]
        provider_thread_id: ProviderThreadId,
        tasks: Vec<OrchestrationV2PendingBackgroundTask>,
    },
    /// Live only; never persisted.
    #[serde(rename = "command_output.delta")]
    CommandOutputDelta {
        driver: ProviderDriverKind,
        #[serde(rename = "threadId")]
        thread_id: ThreadId,
        #[serde(rename = "itemId")]
        item_id: TurnItemId,
        chunk: String,
    },
    /// Live only; never persisted.
    #[serde(rename = "prompt_suggestion.updated")]
    PromptSuggestionUpdated {
        driver: ProviderDriverKind,
        #[serde(rename = "threadId")]
        thread_id: ThreadId,
        #[serde(rename = "runId")]
        run_id: RunId,
        text: String,
    },
    #[serde(rename = "runtime_request.updated")]
    RuntimeRequestUpdated {
        driver: ProviderDriverKind,
        #[serde(rename = "threadId", default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<ThreadId>,
        #[serde(rename = "runtimeRequest")]
        runtime_request: Box<OrchestrationV2RuntimeRequest>,
    },
    #[serde(rename = "plan.updated")]
    PlanUpdated {
        driver: ProviderDriverKind,
        plan: Box<OrchestrationV2PlanArtifact>,
    },
    #[serde(rename = "turn.terminal")]
    TurnTerminal(Box<TurnTerminal>),
}

impl ProviderAdapterEvent {
    /// The wire discriminant.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::AppThreadCreated { .. } => "app_thread.created",
            Self::ProviderSessionUpdated { .. } => "provider_session.updated",
            Self::ProviderThreadUpdated { .. } => "provider_thread.updated",
            Self::ThreadModelSelectionUpdated { .. } => "thread_model_selection.updated",
            Self::ProviderTurnUpdated { .. } => "provider_turn.updated",
            Self::NodeUpdated { .. } => "node.updated",
            Self::SubagentUpdated { .. } => "subagent.updated",
            Self::MessageUpdated { .. } => "message.updated",
            Self::TurnItemUpdated { .. } => "turn_item.updated",
            Self::SteerUpdated { .. } => "steer.updated",
            Self::BackgroundWorkUpdated { .. } => "background_work.updated",
            Self::BackgroundWorkLost { .. } => "background_work.lost",
            Self::CommandOutputDelta { .. } => "command_output.delta",
            Self::PromptSuggestionUpdated { .. } => "prompt_suggestion.updated",
            Self::RuntimeRequestUpdated { .. } => "runtime_request.updated",
            Self::PlanUpdated { .. } => "plan.updated",
            Self::TurnTerminal(_) => "turn.terminal",
        }
    }

    /// Output deltas and prompt suggestions are broadcast but never stored.
    pub fn is_persisted(&self) -> bool {
        !matches!(
            self,
            Self::CommandOutputDelta { .. } | Self::PromptSuggestionUpdated { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn terminal_events_round_trip_with_upstream_field_names() {
        let event = ProviderAdapterEvent::TurnTerminal(Box::new(TurnTerminal {
            driver: ProviderDriverKind::new("pi"),
            provider_thread_id: ProviderThreadId::new("pt"),
            provider_turn_id: ProviderTurnId::new("turn"),
            run_ordinal: 2,
            status: TurnTerminalStatus::Interrupted,
            failure: None,
            failure_item_ordinal: None,
            failure_item_id: None,
            retry: None,
            retry_started_at: None,
            reason: None,
            thread_disposition: ThreadDisposition::Reusable,
            prompt_dropped: true,
            child_turns_continue: false,
            retained_runtime_request_ids: None,
        }));
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(
            value,
            json!({
                "type": "turn.terminal",
                "driver": "pi",
                "providerThreadId": "pt",
                "providerTurnId": "turn",
                "runOrdinal": 2,
                "status": "interrupted",
                "failure": null,
                "threadDisposition": "reusable",
                "promptDropped": true
            })
        );
        assert_eq!(
            serde_json::from_value::<ProviderAdapterEvent>(value).unwrap(),
            event
        );
    }

    #[test]
    fn live_only_events_are_not_persisted() {
        let delta = ProviderAdapterEvent::CommandOutputDelta {
            driver: ProviderDriverKind::new("pi"),
            thread_id: ThreadId::new("t"),
            item_id: TurnItemId::new("i"),
            chunk: "x".into(),
        };
        assert!(!delta.is_persisted());
        assert_eq!(delta.kind(), "command_output.delta");
    }
}
