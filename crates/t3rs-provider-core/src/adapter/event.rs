use serde::{Deserialize, Serialize};
use t3rs_contracts::{
    MessageId, OrchestrationV2AppThread, OrchestrationV2ConversationMessage,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSelectionChange {
    pub id: String,
    pub from: String,
    pub to: String,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadDisposition {
    Reusable,
    Broken,
}

/// The end of a provider turn. `failure` is set exactly when `status` is `Failed`, and
/// the failure-only fields (`failure_item_ordinal`, `retry`, ...) are meaningful only then.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnTerminal {
    pub driver: ProviderDriverKind,
    pub provider_thread_id: ProviderThreadId,
    pub provider_turn_id: ProviderTurnId,
    pub run_ordinal: u64,
    pub status: TurnTerminalStatus,
    pub failure: Option<OrchestrationV2ProviderFailure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_item_ordinal: Option<u64>,
    /// The row the failure lands on; defaults to the turn's `terminal-failure` row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_item_id: Option<TurnItemId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<OrchestrationV2ProviderRetry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_started_at: Option<String>,
    pub thread_disposition: ThreadDisposition,
    /// The provider dropped this turn's request before persisting it to native history.
    #[serde(default, skip_serializing_if = "is_false")]
    pub prompt_dropped: bool,
    /// Child turns outlive root failure and report their own terminals; otherwise open children settle.
    #[serde(default, skip_serializing_if = "is_false")]
    pub child_turns_continue: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_runtime_request_ids: Option<Vec<RuntimeRequestId>>,
}

/// Everything a session runtime reports. Upstream `ProviderAdapterV2Event`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
#[allow(clippy::large_enum_variant)]
pub enum ProviderAdapterEvent {
    #[serde(rename = "app_thread.created", rename_all = "camelCase")]
    AppThreadCreated {
        driver: ProviderDriverKind,
        app_thread: OrchestrationV2AppThread,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        create_only: Option<bool>,
    },
    #[serde(rename = "provider_session.updated", rename_all = "camelCase")]
    ProviderSessionUpdated {
        driver: ProviderDriverKind,
        provider_session: OrchestrationV2ProviderSession,
    },
    #[serde(rename = "provider_thread.updated", rename_all = "camelCase")]
    ProviderThreadUpdated {
        driver: ProviderDriverKind,
        provider_thread: OrchestrationV2ProviderThread,
        /// Work remaining at this point in the event stream, including native continuations.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_background_work: Option<bool>,
        /// Persist idle background snapshots before a run subscriber exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_scoped: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retained_native_turn_ids: Option<Vec<String>>,
    },
    /// The agent changed selected options itself, such as leaving plan mode once its plan ran.
    #[serde(rename = "thread_model_selection.updated", rename_all = "camelCase")]
    ThreadModelSelectionUpdated {
        driver: ProviderDriverKind,
        thread_id: ThreadId,
        instance_id: ProviderInstanceId,
        /// Applies only where the thread still holds `from`, so newer user picks win.
        changes: Vec<ModelSelectionChange>,
    },
    #[serde(rename = "provider_turn.updated", rename_all = "camelCase")]
    ProviderTurnUpdated {
        driver: ProviderDriverKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<ThreadId>,
        provider_turn: OrchestrationV2ProviderTurn,
        /// Questions the adapter keeps open after this turn ends; the rest are dismissed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retained_runtime_request_ids: Option<Vec<RuntimeRequestId>>,
    },
    #[serde(rename = "node.updated")]
    NodeUpdated {
        driver: ProviderDriverKind,
        node: OrchestrationV2ExecutionNode,
    },
    #[serde(rename = "subagent.updated")]
    SubagentUpdated {
        driver: ProviderDriverKind,
        subagent: OrchestrationV2Subagent,
    },
    #[serde(rename = "message.updated")]
    MessageUpdated {
        driver: ProviderDriverKind,
        message: OrchestrationV2ConversationMessage,
    },
    #[serde(rename = "turn_item.updated", rename_all = "camelCase")]
    TurnItemUpdated {
        driver: ProviderDriverKind,
        turn_item: OrchestrationV2TurnItem,
        /// Persist recovered activity independently of a run subscription.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_scoped: Option<bool>,
    },
    /// A queued steer stays `pending` until the agent reads it; `cancelled` if dropped unread.
    #[serde(rename = "steer.updated", rename_all = "camelCase")]
    SteerUpdated {
        driver: ProviderDriverKind,
        thread_id: ThreadId,
        run_id: RunId,
        message_id: MessageId,
        status: SteerStatus,
        /// Acceptance arrived before the provider emitted the reply to the steer.
        #[serde(default, skip_serializing_if = "is_false")]
        at_prompt_start: bool,
    },
    // Start before the root terminal; clear only after the final covered projection.
    #[serde(rename = "background_work.updated", rename_all = "camelCase")]
    BackgroundWorkUpdated {
        driver: ProviderDriverKind,
        provider_turn_id: ProviderTurnId,
        pending: bool,
    },
    /// The query process exited under a live session before this work reported back.
    #[serde(rename = "background_work.lost", rename_all = "camelCase")]
    BackgroundWorkLost {
        driver: ProviderDriverKind,
        thread_id: ThreadId,
        provider_thread_id: ProviderThreadId,
        tasks: Vec<OrchestrationV2PendingBackgroundTask>,
    },
    /// Unpersisted deltas go only to clients showing the row.
    #[serde(rename = "command_output.delta", rename_all = "camelCase")]
    CommandOutputDelta {
        driver: ProviderDriverKind,
        thread_id: ThreadId,
        item_id: TurnItemId,
        chunk: String,
    },
    /// Unpersisted predicted next prompt; arrives after the run's root terminal.
    #[serde(rename = "prompt_suggestion.updated", rename_all = "camelCase")]
    PromptSuggestionUpdated {
        driver: ProviderDriverKind,
        thread_id: ThreadId,
        run_id: RunId,
        text: String,
    },
    #[serde(rename = "runtime_request.updated", rename_all = "camelCase")]
    RuntimeRequestUpdated {
        driver: ProviderDriverKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<ThreadId>,
        runtime_request: OrchestrationV2RuntimeRequest,
    },
    #[serde(rename = "plan.updated")]
    PlanUpdated {
        driver: ProviderDriverKind,
        plan: OrchestrationV2PlanArtifact,
    },
    #[serde(rename = "turn.terminal")]
    TurnTerminal(TurnTerminal),
}

impl ProviderAdapterEvent {
    /// The wire discriminant.
    pub fn type_name(&self) -> &'static str {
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

    pub fn driver(&self) -> &ProviderDriverKind {
        match self {
            Self::AppThreadCreated { driver, .. }
            | Self::ProviderSessionUpdated { driver, .. }
            | Self::ProviderThreadUpdated { driver, .. }
            | Self::ThreadModelSelectionUpdated { driver, .. }
            | Self::ProviderTurnUpdated { driver, .. }
            | Self::NodeUpdated { driver, .. }
            | Self::SubagentUpdated { driver, .. }
            | Self::MessageUpdated { driver, .. }
            | Self::TurnItemUpdated { driver, .. }
            | Self::SteerUpdated { driver, .. }
            | Self::BackgroundWorkUpdated { driver, .. }
            | Self::BackgroundWorkLost { driver, .. }
            | Self::CommandOutputDelta { driver, .. }
            | Self::PromptSuggestionUpdated { driver, .. }
            | Self::RuntimeRequestUpdated { driver, .. }
            | Self::PlanUpdated { driver, .. } => driver,
            Self::TurnTerminal(terminal) => &terminal.driver,
        }
    }

    /// False for events that only reach live clients and are never written to the event store.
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
    fn terminal_round_trips_with_null_failure() {
        let raw = json!({
            "type": "turn.terminal",
            "driver": "codex",
            "providerThreadId": "pt",
            "providerTurnId": "turn",
            "runOrdinal": 1,
            "status": "completed",
            "failure": null,
            "threadDisposition": "reusable"
        });
        let event: ProviderAdapterEvent = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(event.type_name(), "turn.terminal");
        assert!(event.is_persisted());
        assert_eq!(serde_json::to_value(&event).unwrap(), raw);
    }

    #[test]
    fn failed_terminal_keeps_failure_metadata() {
        let raw = json!({
            "type": "turn.terminal",
            "driver": "claudeAgent",
            "providerThreadId": "pt",
            "providerTurnId": "turn",
            "runOrdinal": 2,
            "failureItemOrdinal": 7,
            "status": "failed",
            "failure": {"class": "usage_limit", "message": "Limit", "code": null, "retryable": false},
            "threadDisposition": "broken",
            "promptDropped": true,
            "childTurnsContinue": true,
            "retainedRuntimeRequestIds": ["req"]
        });
        let event: ProviderAdapterEvent = serde_json::from_value(raw.clone()).unwrap();
        let ProviderAdapterEvent::TurnTerminal(terminal) = &event else {
            panic!("expected terminal")
        };
        assert_eq!(terminal.status, TurnTerminalStatus::Failed);
        assert!(terminal.prompt_dropped && terminal.child_turns_continue);
        assert_eq!(serde_json::to_value(&event).unwrap(), raw);
    }

    #[test]
    fn transient_events_are_not_persisted() {
        let event: ProviderAdapterEvent = serde_json::from_value(json!({
            "type": "command_output.delta",
            "driver": "codex",
            "threadId": "t",
            "itemId": "i",
            "chunk": "out"
        }))
        .unwrap();
        assert!(!event.is_persisted());
        assert_eq!(event.driver().as_str(), "codex");
    }
}
