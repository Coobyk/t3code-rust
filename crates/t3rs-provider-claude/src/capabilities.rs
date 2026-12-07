//! Static capability declaration for the Claude Code driver.

use std::sync::OnceLock;

use t3rs_contracts::OrchestrationV2ProviderCapabilities;

/// Driver kind reported on every Claude session, thread and event.
pub const CLAUDE_PROVIDER: &str = "claudeAgent";

const CAPABILITIES_JSON: &str = r#"{
  "sessions": {
    "supportsMultipleProviderThreadsPerSession": false,
    "supportsModelSwitchInSession": true,
    "supportsProviderSwitchingViaHandoff": true,
    "supportsRuntimeModeSwitchInSession": false,
    "pendingRequestsSurviveRestart": false
  },
  "threads": {
    "canCreateEmptyThread": true,
    "canReadThreadSnapshot": false,
    "canRollbackThread": true,
    "canForkThread": true,
    "canForkFromTurn": true,
    "canForkWhileSourceRunning": true,
    "canForkFromSubagentThread": false,
    "exposesNativeThreadId": true
  },
  "turns": {
    "exposesNativeTurnId": false,
    "emitsTurnStarted": true,
    "emitsTurnCompleted": true,
    "supportsInterrupt": true,
    "supportsNativeResume": true,
    "supportsActiveSteering": true,
    "activeSteeringInterruptsTools": false,
    "activeSteeringDuringCompaction": true,
    "supportsSteeringByInterruptRestart": false,
    "supportsQueuedMessages": true,
    "terminalStatusQuality": "strong"
  },
  "streaming": {
    "streamsAssistantText": true,
    "streamsReasoning": true,
    "streamsToolOutput": false,
    "streamsPlanText": false,
    "emitsMessageCompleted": true
  },
  "tools": {
    "exposesToolItemIds": true,
    "emitsToolStarted": true,
    "emitsToolCompleted": true,
    "emitsToolOutput": true,
    "supportsMcpTools": true,
    "supportsDynamicToolCallbacks": true,
    "supportsBackgroundWait": true
  },
  "approvals": {
    "supportsCommandApproval": true,
    "supportsFileReadApproval": true,
    "supportsFileChangeApproval": true,
    "supportsApplyPatchApproval": false,
    "approvalsHaveNativeRequestIds": true,
    "approvalCallbacksAreLiveOnly": true,
    "approvalsCanOriginateFromSubagents": false
  },
  "planning": {
    "emitsPlanUpdated": true,
    "emitsTodoList": true,
    "emitsProposedPlan": true,
    "supportsStructuredQuestions": true,
    "planDeltasHaveItemIds": false
  },
  "subagents": {
    "supportsSubagents": true,
    "exposesSubagentThreadIds": false,
    "emitsSubagentLifecycle": true,
    "canWaitForSubagents": false,
    "canCloseSubagents": false,
    "canForkSubagentThread": false
  },
  "context": {
    "acceptsSystemContext": true,
    "acceptsDeveloperContext": true,
    "acceptsSyntheticUserContext": true,
    "canGenerateSummaries": true,
    "canConsumeHandoffSummaries": true,
    "supportsDeltaHandoff": true,
    "supportsFullThreadHandoff": true,
    "maxRecommendedHandoffChars": null
  },
  "checkpointing": {
    "appCanCheckpointFilesystem": true,
    "supportsNestedCheckpointScopes": true,
    "providerCanRollbackConversation": true,
    "providerRollbackReturnsSnapshot": true,
    "providerCanReadConversationSnapshot": false
  },
  "identity": {
    "nativeThreadIds": "strong",
    "nativeTurnIds": "weak",
    "nativeItemIds": "strong",
    "nativeRequestIds": "strong"
  },
  "runtimePolicy": { "enforcement": "native" }
}"#;

/// The capabilities Claude Code honestly supports.
pub fn claude_provider_capabilities() -> &'static OrchestrationV2ProviderCapabilities {
    static CAPABILITIES: OnceLock<OrchestrationV2ProviderCapabilities> = OnceLock::new();
    CAPABILITIES.get_or_init(|| {
        serde_json::from_str(CAPABILITIES_JSON).expect("Claude capability table matches contracts")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_table_decodes_and_round_trips() {
        let capabilities = claude_provider_capabilities();
        assert!(capabilities.sessions.supports_model_switch_in_session);
        assert!(
            !capabilities
                .sessions
                .supports_runtime_mode_switch_in_session
        );
        assert!(capabilities.turns.supports_active_steering);
        assert!(!capabilities.threads.can_read_thread_snapshot);
        let encoded = serde_json::to_value(capabilities).unwrap();
        let expected: serde_json::Value = serde_json::from_str(CAPABILITIES_JSON).unwrap();
        assert_eq!(encoded, expected);
    }
}
