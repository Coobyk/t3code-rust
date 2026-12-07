//! Effects as values.
//!
//! A decision never performs work; it returns the requests the effect outbox
//! should run after the events commit. Port of upstream
//! `OrchestrationEffectRequestV2`, keeping its JSON shape so stored outbox
//! rows stay readable.

use serde::{Deserialize, Serialize};
use t3rs_contracts::{
    CheckpointId, CheckpointScopeId, CommandId, Json, MessageId, NodeId,
    OrchestrationV2ProviderThread, ProviderApprovalDecision, ProviderSendTurnInputModelSelection,
    ProviderSessionId, ProviderThreadId, ProviderTurnId, RunAttemptId, RunId, RuntimeRequestId,
    ThreadId,
};

/// An effect a command asked for, before the outbox stores it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingEffect {
    /// Deterministic per command, so a retried command enqueues nothing twice.
    pub id: String,
    pub command_id: CommandId,
    pub thread_id: ThreadId,
    pub request: EffectRequest,
}

impl PendingEffect {
    /// Builds an effect with upstream's `effect:<commandId>:<suffix>` id.
    pub fn new(
        command_id: &CommandId,
        thread_id: &ThreadId,
        suffix: &str,
        request: EffectRequest,
    ) -> Self {
        Self {
            id: format!("effect:{command_id}:{suffix}"),
            command_id: command_id.clone(),
            thread_id: thread_id.clone(),
            request,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InterruptedSubagent {
    pub id: NodeId,
    pub native_task_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum RestartSessionTransition {
    #[serde(rename = "replace", rename_all = "camelCase")]
    Replace {
        replacement_provider_session_id: ProviderSessionId,
    },
    #[serde(rename = "detach")]
    Detach,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TitleGenerationKind {
    #[serde(rename = "initial", rename_all = "camelCase")]
    Initial { message_id: MessageId },
    #[serde(rename = "regenerate")]
    Regenerate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum EffectRequest {
    #[serde(rename = "provider-runtime.continue", rename_all = "camelCase")]
    ProviderRuntimeContinue {
        source_run_id: RunId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process_loss_count: Option<u64>,
        /// `provider_exit` when the provider process exited under a live
        /// server; absent means a server restart.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<String>,
    },
    #[serde(rename = "provider-session.detach", rename_all = "camelCase")]
    ProviderSessionDetach {
        provider_session_id: ProviderSessionId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revoke_mcp_credential: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handoff_provider_thread: Option<Box<OrchestrationV2ProviderThread>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handoff_run_id: Option<RunId>,
    },
    #[serde(
        rename = "provider-session.apply-model-selection",
        rename_all = "camelCase"
    )]
    ProviderSessionApplyModelSelection {
        provider_session_id: ProviderSessionId,
        provider_thread_id: ProviderThreadId,
        model_selection: ProviderSendTurnInputModelSelection,
    },
    #[serde(rename = "provider-session.apply-thread-title")]
    ProviderSessionApplyThreadTitle { title: String },
    #[serde(rename = "provider-turn.start", rename_all = "camelCase")]
    ProviderTurnStart { run_id: RunId },
    #[serde(rename = "provider-turn.interrupt", rename_all = "camelCase")]
    ProviderTurnInterrupt {
        provider_session_id: ProviderSessionId,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent: Option<InterruptedSubagent>,
    },
    #[serde(rename = "provider-turn.steer", rename_all = "camelCase")]
    ProviderTurnSteer {
        provider_session_id: ProviderSessionId,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
        message_id: MessageId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_selection: Option<ProviderSendTurnInputModelSelection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steer_follow_up_after_run_ordinal: Option<u64>,
    },
    #[serde(rename = "provider-turn.restart", rename_all = "camelCase")]
    ProviderTurnRestart {
        provider_session_id: ProviderSessionId,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
        interrupted_attempt_id: RunAttemptId,
        run_id: RunId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_transition: Option<RestartSessionTransition>,
    },
    #[serde(rename = "runtime-request.respond", rename_all = "camelCase")]
    RuntimeRequestRespond {
        provider_session_id: ProviderSessionId,
        request_id: RuntimeRequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<ProviderApprovalDecision>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<std::collections::BTreeMap<String, Json>>,
    },
    #[serde(rename = "provider-thread.rollback", rename_all = "camelCase")]
    ProviderThreadRollback {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restore_files: Option<bool>,
        provider_thread_id: ProviderThreadId,
        checkpoint_id: CheckpointId,
        scope_id: CheckpointScopeId,
    },
    #[serde(rename = "checkpoint.capture", rename_all = "camelCase")]
    CheckpointCapture {
        run_id: RunId,
        scope_id: CheckpointScopeId,
    },
    #[serde(rename = "scheduled-tasks.cleanup")]
    ScheduledTasksCleanup,
    #[serde(rename = "terminal.cleanup")]
    TerminalCleanup,
    #[serde(rename = "preview.cleanup")]
    PreviewCleanup,
    #[serde(rename = "attachment.cleanup", rename_all = "camelCase")]
    AttachmentCleanup {
        attachment_ids: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip_referenced: Option<bool>,
    },
    #[serde(rename = "thread-content.purge")]
    ThreadContentPurge,
    #[serde(rename = "thread-title.generate")]
    ThreadTitleGenerate { kind: TitleGenerationKind },
    #[serde(rename = "delegated-tasks.stop")]
    DelegatedTasksStop {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl EffectRequest {
    /// The wire discriminant.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ProviderRuntimeContinue { .. } => "provider-runtime.continue",
            Self::ProviderSessionDetach { .. } => "provider-session.detach",
            Self::ProviderSessionApplyModelSelection { .. } => {
                "provider-session.apply-model-selection"
            }
            Self::ProviderSessionApplyThreadTitle { .. } => "provider-session.apply-thread-title",
            Self::ProviderTurnStart { .. } => "provider-turn.start",
            Self::ProviderTurnInterrupt { .. } => "provider-turn.interrupt",
            Self::ProviderTurnSteer { .. } => "provider-turn.steer",
            Self::ProviderTurnRestart { .. } => "provider-turn.restart",
            Self::RuntimeRequestRespond { .. } => "runtime-request.respond",
            Self::ProviderThreadRollback { .. } => "provider-thread.rollback",
            Self::CheckpointCapture { .. } => "checkpoint.capture",
            Self::ScheduledTasksCleanup => "scheduled-tasks.cleanup",
            Self::TerminalCleanup => "terminal.cleanup",
            Self::PreviewCleanup => "preview.cleanup",
            Self::AttachmentCleanup { .. } => "attachment.cleanup",
            Self::ThreadContentPurge => "thread-content.purge",
            Self::ThreadTitleGenerate { .. } => "thread-title.generate",
            Self::DelegatedTasksStop { .. } => "delegated-tasks.stop",
        }
    }

    /// Whether the effect may run again after the server process was lost.
    /// Process-bound effects address a live provider session and must not.
    pub fn is_replay_safe_after_process_loss(&self) -> bool {
        !matches!(
            self,
            Self::ProviderSessionApplyModelSelection { .. }
                | Self::ProviderSessionApplyThreadTitle { .. }
                | Self::ProviderTurnStart { .. }
                | Self::ProviderTurnInterrupt { .. }
                | Self::ProviderTurnSteer { .. }
                | Self::ProviderTurnRestart { .. }
                | Self::RuntimeRequestRespond { .. }
        )
    }
}

/// Upstream `OrchestrationEffectStatusV2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffectStatus {
    Pending,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_keep_the_upstream_json_shape() {
        let request = EffectRequest::ProviderTurnRestart {
            provider_session_id: ProviderSessionId::new("s"),
            provider_thread_id: ProviderThreadId::new("t"),
            provider_turn_id: ProviderTurnId::new("u"),
            interrupted_attempt_id: RunAttemptId::new("a"),
            run_id: RunId::new("r"),
            session_transition: Some(RestartSessionTransition::Replace {
                replacement_provider_session_id: ProviderSessionId::new("s2"),
            }),
        };
        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(
            encoded,
            json!({
                "type": "provider-turn.restart",
                "providerSessionId": "s",
                "providerThreadId": "t",
                "providerTurnId": "u",
                "interruptedAttemptId": "a",
                "runId": "r",
                "sessionTransition": { "type": "replace", "replacementProviderSessionId": "s2" },
            })
        );
        assert_eq!(
            serde_json::from_value::<EffectRequest>(encoded).unwrap(),
            request
        );
        assert_eq!(request.kind(), "provider-turn.restart");
        assert!(!request.is_replay_safe_after_process_loss());

        let cleanup = EffectRequest::TerminalCleanup;
        assert_eq!(
            serde_json::to_value(&cleanup).unwrap(),
            json!({ "type": "terminal.cleanup" })
        );
        assert!(cleanup.is_replay_safe_after_process_loss());
    }

    #[test]
    fn pending_effect_ids_are_deterministic() {
        let effect = PendingEffect::new(
            &CommandId::new("cmd-1"),
            &ThreadId::new("thread-1"),
            "guest-attachment.cleanup",
            EffectRequest::AttachmentCleanup {
                attachment_ids: vec!["a".into()],
                skip_referenced: None,
            },
        );
        assert_eq!(effect.id, "effect:cmd-1:guest-attachment.cleanup");
    }
}
