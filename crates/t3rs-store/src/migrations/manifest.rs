//! The migration manifest. Order, ids and names are part of the on-disk format.

use super::MigrationBody::{Custom, Script, Steps};
use super::{custom, Migration};

pub static MIGRATIONS: &[Migration] = &[
    Migration {
        id: 1,
        name: "OrchestrationEvents",
        body: Script(include_str!("sql/001_OrchestrationEvents.sql")),
    },
    Migration {
        id: 2,
        name: "OrchestrationCommandReceipts",
        body: Script(include_str!("sql/002_OrchestrationCommandReceipts.sql")),
    },
    Migration {
        id: 3,
        name: "CheckpointDiffBlobs",
        body: Script(include_str!("sql/003_CheckpointDiffBlobs.sql")),
    },
    Migration {
        id: 4,
        name: "ProviderSessionRuntime",
        body: Script(include_str!("sql/004_ProviderSessionRuntime.sql")),
    },
    Migration {
        id: 5,
        name: "Projections",
        body: Script(include_str!("sql/005_Projections.sql")),
    },
    Migration {
        id: 6,
        name: "ProjectionThreadSessionRuntimeModeColumns",
        body: Steps(custom::M006),
    },
    Migration {
        id: 7,
        name: "ProjectionThreadMessageAttachments",
        body: Script(include_str!(
            "sql/007_ProjectionThreadMessageAttachments.sql"
        )),
    },
    Migration {
        id: 8,
        name: "ProjectionThreadActivitySequence",
        body: Script(include_str!("sql/008_ProjectionThreadActivitySequence.sql")),
    },
    Migration {
        id: 9,
        name: "ProviderSessionRuntimeMode",
        body: Steps(&[]),
    },
    Migration {
        id: 10,
        name: "ProjectionThreadsRuntimeMode",
        body: Script(include_str!("sql/010_ProjectionThreadsRuntimeMode.sql")),
    },
    Migration {
        id: 11,
        name: "OrchestrationThreadCreatedRuntimeMode",
        body: Script(include_str!(
            "sql/011_OrchestrationThreadCreatedRuntimeMode.sql"
        )),
    },
    Migration {
        id: 12,
        name: "ProjectionThreadsInteractionMode",
        body: Script(include_str!("sql/012_ProjectionThreadsInteractionMode.sql")),
    },
    Migration {
        id: 13,
        name: "ProjectionThreadProposedPlans",
        body: Script(include_str!("sql/013_ProjectionThreadProposedPlans.sql")),
    },
    Migration {
        id: 14,
        name: "ProjectionThreadProposedPlanImplementation",
        body: Script(include_str!(
            "sql/014_ProjectionThreadProposedPlanImplementation.sql"
        )),
    },
    Migration {
        id: 15,
        name: "ProjectionTurnsSourceProposedPlan",
        body: Script(include_str!(
            "sql/015_ProjectionTurnsSourceProposedPlan.sql"
        )),
    },
    Migration {
        id: 16,
        name: "CanonicalizeModelSelections",
        body: Script(include_str!("sql/016_CanonicalizeModelSelections.sql")),
    },
    Migration {
        id: 17,
        name: "ProjectionThreadsArchivedAt",
        body: Steps(custom::M017),
    },
    Migration {
        id: 18,
        name: "ProjectionThreadsArchivedAtIndex",
        body: Script(include_str!("sql/018_ProjectionThreadsArchivedAtIndex.sql")),
    },
    Migration {
        id: 19,
        name: "ProjectionSnapshotLookupIndexes",
        body: Script(include_str!("sql/019_ProjectionSnapshotLookupIndexes.sql")),
    },
    Migration {
        id: 20,
        name: "AuthAccessManagement",
        body: Script(include_str!("sql/020_AuthAccessManagement.sql")),
    },
    Migration {
        id: 21,
        name: "AuthSessionClientMetadata",
        body: Steps(custom::M021),
    },
    Migration {
        id: 22,
        name: "AuthSessionLastConnectedAt",
        body: Steps(custom::M022),
    },
    Migration {
        id: 23,
        name: "ProjectionThreadShellSummary",
        body: Steps(custom::M023),
    },
    Migration {
        id: 24,
        name: "BackfillProjectionThreadShellSummary",
        body: Script(include_str!(
            "sql/024_BackfillProjectionThreadShellSummary.sql"
        )),
    },
    Migration {
        id: 25,
        name: "CleanupInvalidProjectionPendingApprovals",
        body: Script(include_str!(
            "sql/025_CleanupInvalidProjectionPendingApprovals.sql"
        )),
    },
    Migration {
        id: 26,
        name: "CanonicalizeModelSelectionOptions",
        body: Script(include_str!(
            "sql/026_CanonicalizeModelSelectionOptions.sql"
        )),
    },
    Migration {
        id: 27,
        name: "ProviderSessionRuntimeInstanceId",
        body: Steps(custom::M027),
    },
    Migration {
        id: 28,
        name: "ProjectionThreadSessionInstanceId",
        body: Steps(custom::M028),
    },
    Migration {
        id: 29,
        name: "ProjectionThreadDetailOrderingIndexes",
        body: Script(include_str!(
            "sql/029_ProjectionThreadDetailOrderingIndexes.sql"
        )),
    },
    Migration {
        id: 30,
        name: "ProjectionThreadShellArchiveIndexes",
        body: Script(include_str!(
            "sql/030_ProjectionThreadShellArchiveIndexes.sql"
        )),
    },
    Migration {
        id: 31,
        name: "AuthAuthorizationScopes",
        body: Script(include_str!("sql/031_AuthAuthorizationScopes.sql")),
    },
    Migration {
        id: 32,
        name: "AuthPairingProofKeyThumbprint",
        body: Steps(custom::M032),
    },
    Migration {
        id: 33,
        name: "ProjectionThreadsSettled",
        body: Steps(custom::M033),
    },
    Migration {
        id: 34,
        name: "ProjectionThreadsSnoozed",
        body: Steps(custom::M034),
    },
    Migration {
        id: 35,
        name: "ProjectionThreadTitleRegeneration",
        body: Steps(custom::M035),
    },
    Migration {
        id: 36,
        name: "ProjectionThreadsPinned",
        body: Steps(custom::M036),
    },
    Migration {
        id: 37,
        name: "ProjectionTurnsKeysetIndex",
        body: Script(include_str!("sql/037_ProjectionTurnsKeysetIndex.sql")),
    },
    Migration {
        id: 38,
        name: "ProjectionThreadsPinOrderKey",
        body: Steps(custom::M038),
    },
    Migration {
        id: 39,
        name: "ProjectionProjectsDefaultThreadEnvMode",
        body: Steps(custom::M039),
    },
    Migration {
        id: 40,
        name: "ProjectionProjectFaviconPath",
        body: Steps(custom::M040),
    },
    Migration {
        id: 41,
        name: "AuthSessionClientConnection",
        body: Steps(custom::M041),
    },
    Migration {
        id: 42,
        name: "ProjectionThreadLinkedPullRequest",
        body: Steps(custom::M042),
    },
    Migration {
        id: 43,
        name: "ProjectionThreadsUnsettledAt",
        body: Steps(custom::M043),
    },
    Migration {
        id: 44,
        name: "ClearAutomaticProjectModelDefaults",
        body: Script(include_str!(
            "sql/044_ClearAutomaticProjectModelDefaults.sql"
        )),
    },
    Migration {
        id: 45,
        name: "ProjectionProjectsAutoPull",
        body: Steps(custom::M045),
    },
    Migration {
        id: 46,
        name: "RepairAutomaticSettlementTimestamps",
        body: Script(include_str!(
            "sql/046_RepairAutomaticSettlementTimestamps.sql"
        )),
    },
    Migration {
        id: 47,
        name: "ProjectionProjectIcon",
        body: Steps(custom::M047),
    },
    Migration {
        id: 48,
        name: "ProjectionThreadBranchPullRequest",
        body: Steps(custom::M048),
    },
    Migration {
        id: 49,
        name: "ProjectionThreadsActiveOrderKey",
        body: Steps(custom::M049),
    },
    Migration {
        id: 50,
        name: "ProjectionThreadPullRequests",
        body: Custom,
    },
    Migration {
        id: 51,
        name: "ProjectionThreadMessageContext",
        body: Steps(custom::M051),
    },
    Migration {
        id: 52,
        name: "ProjectionThreadTitleState",
        body: Script(include_str!("sql/052_ProjectionThreadTitleState.sql")),
    },
    Migration {
        id: 53,
        name: "PullRequestFilesViewed",
        body: Script(include_str!("sql/053_PullRequestFilesViewed.sql")),
    },
    Migration {
        id: 54,
        name: "ProjectionThreadsAutoSettleDisabledAt",
        body: Steps(custom::M054),
    },
    Migration {
        id: 55,
        name: "OrchestrationV2",
        body: Custom,
    },
    Migration {
        id: 56,
        name: "RemoveRedundantProjectionIndexes",
        body: Script(include_str!("sql/056_RemoveRedundantProjectionIndexes.sql")),
    },
    Migration {
        id: 57,
        name: "ScheduledTaskWebhooks",
        body: Script(include_str!("sql/057_ScheduledTaskWebhooks.sql")),
    },
    Migration {
        id: 58,
        name: "WebhookRelayDeliveries",
        body: Script(include_str!("sql/058_WebhookRelayDeliveries.sql")),
    },
    Migration {
        id: 59,
        name: "McpAppModelContext",
        body: Script(include_str!("sql/059_McpAppModelContext.sql")),
    },
    Migration {
        id: 60,
        name: "ThreadSnapshotWindowIndexes",
        body: Script(include_str!("sql/060_ThreadSnapshotWindowIndexes.sql")),
    },
    Migration {
        id: 61,
        name: "PullRequestReviewGuides",
        body: Script(include_str!("sql/061_PullRequestReviewGuides.sql")),
    },
    Migration {
        id: 62,
        name: "ThreadFailureLookupIndex",
        body: Script(include_str!("sql/062_ThreadFailureLookupIndex.sql")),
    },
    Migration {
        id: 63,
        name: "DropUnusedV1Projections",
        body: Script(include_str!("sql/063_DropUnusedV1Projections.sql")),
    },
    Migration {
        id: 64,
        name: "CanonicalizeThreadPullRequestLinks",
        body: Custom,
    },
    Migration {
        id: 65,
        name: "CodexUsageNativeTurnIndex",
        body: Script(include_str!("sql/065_CodexUsageNativeTurnIndex.sql")),
    },
    Migration {
        id: 66,
        name: "RepairClientSettlementTimestamps",
        body: Custom,
    },
    Migration {
        id: 67,
        name: "WebhookDedupe",
        body: Script(include_str!("sql/067_WebhookDedupe.sql")),
    },
    Migration {
        id: 68,
        name: "ShellStopRequestIndex",
        body: Script(include_str!("sql/068_ShellStopRequestIndex.sql")),
    },
    Migration {
        id: 69,
        name: "ThreadMessageSearch",
        body: Custom,
    },
    Migration {
        id: 70,
        name: "PeerLinks",
        body: Script(include_str!("sql/070_PeerLinks.sql")),
    },
    Migration {
        id: 71,
        name: "PeerLinkFence",
        body: Steps(custom::M071),
    },
    Migration {
        id: 72,
        name: "WaitingLinkRequestIndex",
        body: Script(include_str!("sql/072_WaitingLinkRequestIndex.sql")),
    },
    Migration {
        id: 73,
        name: "ActiveTurnItemIndexes",
        body: Script(include_str!("sql/073_ActiveTurnItemIndexes.sql")),
    },
    Migration {
        id: 74,
        name: "ExcludeAttachmentPlaceholdersFromSearch",
        body: Custom,
    },
    Migration {
        id: 75,
        name: "SubagentDeliveryState",
        body: Script(include_str!("sql/075_SubagentDeliveryState.sql")),
    },
    Migration {
        id: 76,
        name: "ProjectionProjectsPinArchive",
        body: Script(include_str!("sql/076_ProjectionProjectsPinArchive.sql")),
    },
    Migration {
        id: 77,
        name: "RepairBooleanSettledOverride",
        body: Script(include_str!("sql/077_RepairBooleanSettledOverride.sql")),
    },
    Migration {
        id: 78,
        name: "DropOrchestrationEventCorrelationIndex",
        body: Script(include_str!(
            "sql/078_DropOrchestrationEventCorrelationIndex.sql"
        )),
    },
    Migration {
        id: 79,
        name: "DelegatedRecoveryIndexes",
        body: Script(include_str!("sql/079_DelegatedRecoveryIndexes.sql")),
    },
    Migration {
        id: 80,
        name: "ScheduledTaskThreadMode",
        body: Script(include_str!("sql/080_ScheduledTaskThreadMode.sql")),
    },
    Migration {
        id: 81,
        name: "ProjectionMessageSearchText",
        body: Custom,
    },
    Migration {
        id: 82,
        name: "TurnItemConversationIndex",
        body: Script(include_str!("sql/082_TurnItemConversationIndex.sql")),
    },
    Migration {
        id: 83,
        name: "CommandReadIndexes",
        body: Script(include_str!("sql/083_CommandReadIndexes.sql")),
    },
    Migration {
        id: 84,
        name: "LastExecutedRunIndex",
        body: Script(include_str!("sql/084_LastExecutedRunIndex.sql")),
    },
    Migration {
        id: 85,
        name: "TurnItemCounts",
        body: Script(include_str!("sql/085_TurnItemCounts.sql")),
    },
    Migration {
        id: 86,
        name: "QueuedTurnInputIndex",
        body: Script(include_str!("sql/086_QueuedTurnInputIndex.sql")),
    },
    Migration {
        id: 87,
        name: "ProjectionProjectsCustomTitle",
        body: Steps(custom::M087),
    },
    Migration {
        id: 88,
        name: "TurnItemTypeStatusIndex",
        body: Script(include_str!("sql/088_TurnItemTypeStatusIndex.sql")),
    },
    Migration {
        id: 89,
        name: "ShellThreadReadIndexes",
        body: Script(include_str!("sql/089_ShellThreadReadIndexes.sql")),
    },
    Migration {
        id: 90,
        name: "AuthConnectDevices",
        body: Steps(custom::M090),
    },
    Migration {
        id: 91,
        name: "AuthConnectDeniedRequests",
        body: Steps(custom::M091),
    },
    Migration {
        id: 92,
        name: "QueuedTurnInputIndexJsonValid",
        body: Script(include_str!("sql/092_QueuedTurnInputIndexJsonValid.sql")),
    },
    Migration {
        id: 93,
        name: "ProviderTurnAttemptIndex",
        body: Script(include_str!("sql/093_ProviderTurnAttemptIndex.sql")),
    },
    Migration {
        id: 94,
        name: "TurnItemMessageOrdinalIndex",
        body: Script(include_str!("sql/094_TurnItemMessageOrdinalIndex.sql")),
    },
    Migration {
        id: 95,
        name: "TurnItemInlineWorkOutput",
        body: Script(include_str!("sql/095_TurnItemInlineWorkOutput.sql")),
    },
    Migration {
        id: 96,
        name: "RepairStaleTitleRegeneration",
        body: Script(include_str!("sql/096_RepairStaleTitleRegeneration.sql")),
    },
    Migration {
        id: 97,
        name: "IssueTrackerBindings",
        body: Script(include_str!("sql/097_IssueTrackerBindings.sql")),
    },
    Migration {
        id: 98,
        name: "ActiveShellIndexIndexes",
        body: Script(include_str!("sql/098_ActiveShellIndexIndexes.sql")),
    },
    Migration {
        id: 99,
        name: "BackgroundRecoveryIndexes",
        body: Script(include_str!("sql/099_BackgroundRecoveryIndexes.sql")),
    },
    Migration {
        id: 100,
        name: "TurnStartReadIndexes",
        body: Custom,
    },
    Migration {
        id: 101,
        name: "DelegatedTaskReadIndexes",
        body: Custom,
    },
    Migration {
        id: 102,
        name: "ThreadItemCounts",
        body: Script(include_str!("sql/102_ThreadItemCounts.sql")),
    },
    Migration {
        id: 103,
        name: "IssueTrackerAdditionalScopes",
        body: Script(include_str!("sql/103_IssueTrackerAdditionalScopes.sql")),
    },
    Migration {
        id: 104,
        name: "ProjectionProjectsTrackedFolders",
        body: Steps(custom::M104),
    },
    Migration {
        id: 105,
        name: "TaskFolders",
        body: Script(include_str!("sql/105_TaskFolders.sql")),
    },
    Migration {
        id: 106,
        name: "WorktreePathKeyIndex",
        body: Script(include_str!("sql/106_WorktreePathKeyIndex.sql")),
    },
    Migration {
        id: 107,
        name: "DeferredSlashCommandIndex",
        body: Custom,
    },
    Migration {
        id: 108,
        name: "AgentFeedback",
        body: Script(include_str!("sql/108_AgentFeedback.sql")),
    },
    Migration {
        id: 109,
        name: "IssueTrackerAccounts",
        body: Script(include_str!("sql/109_IssueTrackerAccounts.sql")),
    },
    Migration {
        id: 110,
        name: "Workflows",
        body: Script(include_str!("sql/110_Workflows.sql")),
    },
    Migration {
        id: 111,
        name: "SupersededRunAttemptIndex",
        body: Script(include_str!("sql/111_SupersededRunAttemptIndex.sql")),
    },
    Migration {
        id: 112,
        name: "LayoutCommandApprovals",
        body: Script(include_str!("sql/112_LayoutCommandApprovals.sql")),
    },
    Migration {
        id: 113,
        name: "WorkflowSkippedRuns",
        body: Script(include_str!("sql/113_WorkflowSkippedRuns.sql")),
    },
    Migration {
        id: 114,
        name: "WorkflowRunIndexes",
        body: Script(include_str!("sql/114_WorkflowRunIndexes.sql")),
    },
    Migration {
        id: 115,
        name: "WorkflowRunTags",
        body: Script(include_str!("sql/115_WorkflowRunTags.sql")),
    },
    Migration {
        id: 116,
        name: "ForkHistoryMembership",
        body: Script(include_str!("sql/116_ForkHistoryMembership.sql")),
    },
    Migration {
        id: 117,
        name: "WorkflowMailSender",
        body: Script(include_str!("sql/117_WorkflowMailSender.sql")),
    },
    Migration {
        id: 118,
        name: "WorkflowPools",
        body: Script(include_str!("sql/118_WorkflowPools.sql")),
    },
    Migration {
        id: 119,
        name: "WorkflowRunSubject",
        body: Script(include_str!("sql/119_WorkflowRunSubject.sql")),
    },
    Migration {
        id: 120,
        name: "PeerLinkReachabilityErrors",
        body: Script(include_str!("sql/120_PeerLinkReachabilityErrors.sql")),
    },
    Migration {
        id: 121,
        name: "AgentFeedbackErrorCode",
        body: Script(include_str!("sql/121_AgentFeedbackErrorCode.sql")),
    },
    Migration {
        id: 122,
        name: "WorkflowOpenedRunReceipts",
        body: Script(include_str!("sql/122_WorkflowOpenedRunReceipts.sql")),
    },
    Migration {
        id: 123,
        name: "WorkflowRunTagIndex",
        body: Script(include_str!("sql/123_WorkflowRunTagIndex.sql")),
    },
    Migration {
        id: 124,
        name: "PullRequestThreadIndex",
        body: Script(include_str!("sql/124_PullRequestThreadIndex.sql")),
    },
    Migration {
        id: 125,
        name: "WorkflowRunReferenceLookup",
        body: Script(include_str!("sql/125_WorkflowRunReferenceLookup.sql")),
    },
    Migration {
        id: 126,
        name: "ScheduledTaskPendingOutcome",
        body: Script(include_str!("sql/126_ScheduledTaskPendingOutcome.sql")),
    },
    Migration {
        id: 127,
        name: "ScheduledRunPromptIndex",
        body: Script(include_str!("sql/127_ScheduledRunPromptIndex.sql")),
    },
    Migration {
        id: 128,
        name: "RunRestartContinuationIndex",
        body: Script(include_str!("sql/128_RunRestartContinuationIndex.sql")),
    },
    Migration {
        id: 129,
        name: "PendingSettleScripts",
        body: Script(include_str!("sql/129_PendingSettleScripts.sql")),
    },
    Migration {
        id: 130,
        name: "CleanMessageSearchIndex",
        body: Custom,
    },
    Migration {
        id: 131,
        name: "WorkflowRunResultPreviews",
        body: Script(include_str!("sql/131_WorkflowRunResultPreviews.sql")),
    },
    Migration {
        id: 132,
        name: "DropCommandReceiptSequenceIndex",
        body: Script(include_str!("sql/132_DropCommandReceiptSequenceIndex.sql")),
    },
    Migration {
        id: 133,
        name: "StripStoredToolOutputImageBytes",
        body: Custom,
    },
];
