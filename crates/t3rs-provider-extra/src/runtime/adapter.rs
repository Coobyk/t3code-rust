//! The adapter and session-runtime traits every provider implements.
//!
//! A driver creates one adapter per provider instance; `open_session` returns
//! the runtime that owns the provider process for that instance. Optional
//! operations default to "unsupported" so capabilities stay honest: an
//! adapter never emulates what its provider cannot do.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use t3rs_contracts::{
    CheckpointId, DateTimeUtc, MessageId, NodeId, OrchestrationV2AppThread,
    OrchestrationV2ConversationMessage, OrchestrationV2ProviderCapabilities,
    OrchestrationV2ProviderSession, OrchestrationV2ProviderThread, OrchestrationV2ProviderTurn,
    OrchestrationV2RuntimeRequest, ProviderApprovalDecision, ProviderDriverKind,
    ProviderInstanceId, ProviderSessionId, ProviderThreadId, ProviderTurnId, RunAttemptId, RunId,
    RuntimeRequestId, ThreadId,
};
use tokio::sync::broadcast;

use super::error::ProviderAdapterError;
use super::events::ProviderAdapterEvent;
use super::model::{ModelSelection, RuntimePolicy, SelectionTransitionPlan};

pub type AdapterResult<T> = Result<T, ProviderAdapterError>;

/// One attachment of a user message, already resolved to bytes on disk.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnAttachment {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    pub name: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    #[serde(rename = "sizeBytes", default)]
    pub size_bytes: u64,
    /// Absolute path of the stored attachment, when the server resolved one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl TurnAttachment {
    pub fn is_image(&self) -> bool {
        self.kind == "image" || self.mime_type.starts_with("image/")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnMessage {
    #[serde(rename = "messageId")]
    pub message_id: MessageId,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<TurnAttachment>,
    #[serde(rename = "createdBy", default = "default_created_by")]
    pub created_by: String,
    #[serde(rename = "creationSource", default = "default_creation_source")]
    pub creation_source: String,
}

fn default_created_by() -> String {
    "user".to_owned()
}

fn default_creation_source() -> String {
    "server".to_owned()
}

impl TurnMessage {
    pub fn text(message_id: MessageId, text: impl Into<String>) -> Self {
        Self {
            message_id,
            text: text.into(),
            attachments: Vec::new(),
            created_by: default_created_by(),
            creation_source: default_creation_source(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppContextEntry {
    pub key: String,
    pub text: String,
    #[serde(rename = "updatedAt", default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone)]
pub struct OpenSessionInput {
    pub thread_id: ThreadId,
    pub provider_session_id: ProviderSessionId,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub resume_from_session: Option<OrchestrationV2ProviderSession>,
    pub initial_native_thread_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct EnsureThreadInput {
    pub thread_id: ThreadId,
    pub title: Option<String>,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub provider_session_id: Option<ProviderSessionId>,
    pub existing_provider_thread: Option<OrchestrationV2ProviderThread>,
    pub force_new_native_thread: bool,
}

#[derive(Debug, Clone)]
pub struct ResumeThreadInput {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub thread_id: Option<ThreadId>,
    pub model_selection: Option<ModelSelection>,
    pub runtime_policy: Option<RuntimePolicy>,
    pub imported_native_session: bool,
}

#[derive(Debug, Clone)]
pub struct TurnInput {
    pub app_thread: Option<Box<OrchestrationV2AppThread>>,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub run_ordinal: u64,
    pub native_thread_has_turns: Option<bool>,
    pub provider_turn_ordinal: u64,
    pub restart_continuation_of_run_id: Option<RunId>,
    /// Continue the native turn without a new prompt.
    pub resume: bool,
    pub attempt_id: RunAttemptId,
    pub root_node_id: NodeId,
    pub provider_thread: OrchestrationV2ProviderThread,
    pub message: TurnMessage,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub app_context: Vec<AppContextEntry>,
}

#[derive(Debug, Clone)]
pub struct SteerInput {
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub provider_thread: OrchestrationV2ProviderThread,
    pub provider_turn_id: ProviderTurnId,
    pub message: TurnMessage,
    pub model_selection: Option<ModelSelection>,
    pub app_context: Vec<AppContextEntry>,
}

#[derive(Debug, Clone)]
pub struct InterruptInput {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub provider_turn_id: ProviderTurnId,
    pub request_runtime_restart: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RuntimeRequestResponseInput {
    pub request_id: Option<RuntimeRequestId>,
    pub decision: Option<ProviderApprovalDecision>,
    pub feedback: Option<String>,
    /// Answers keyed by question id: a string, or a list of strings for multi-select.
    pub answers: Option<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadSnapshot {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub messages: Vec<OrchestrationV2ConversationMessage>,
    pub reasoning_message_ids: Vec<MessageId>,
    pub runtime_requests: Vec<OrchestrationV2RuntimeRequest>,
    pub provider_payload: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RollbackMessage {
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub enum RollbackTarget {
    ThreadStart {
        checkpoint_id: CheckpointId,
    },
    ProviderTurn {
        checkpoint_id: CheckpointId,
        app_run_ordinal: u64,
        provider_turn: Box<OrchestrationV2ProviderTurn>,
        message: Option<RollbackMessage>,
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
}

#[derive(Debug, Clone)]
pub struct RollbackThreadInput {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub target: RollbackTarget,
    pub provider_thread_turns: Vec<OrchestrationV2ProviderTurn>,
}

#[derive(Debug, Clone)]
pub struct ForkThreadInput {
    pub source_provider_thread: OrchestrationV2ProviderThread,
    pub source_provider_turns: Vec<OrchestrationV2ProviderTurn>,
    pub provider_turn_id: Option<ProviderTurnId>,
    pub message: Option<RollbackMessage>,
    pub target_thread_id: ThreadId,
    pub owner_node_id: Option<NodeId>,
    pub model_selection: Option<ModelSelection>,
    pub runtime_policy: Option<RuntimePolicy>,
}

#[derive(Debug, Clone)]
pub struct UnloadThreadInput {
    pub provider_thread: OrchestrationV2ProviderThread,
    pub await_closed: bool,
    pub archive: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubagentOutcome {
    pub status: String,
    pub completed_at: DateTimeUtc,
    pub result: Option<String>,
}

/// An item delivered to event subscribers: an event, or the failure that ended the stream.
pub type EventStreamItem = Result<ProviderAdapterEvent, ProviderAdapterError>;

/// Fan-out of adapter events. Slow subscribers lag rather than block the provider reader.
#[derive(Debug, Clone)]
pub struct EventBus {
    sender: broadcast::Sender<EventStreamItem>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(4_096)
    }
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity);
        Self { sender }
    }

    pub fn emit(&self, event: ProviderAdapterEvent) {
        let _ = self.sender.send(Ok(event));
    }

    pub fn fail(&self, error: ProviderAdapterError) {
        let _ = self.sender.send(Err(error));
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EventStreamItem> {
        self.sender.subscribe()
    }
}

#[async_trait]
pub trait SessionRuntime: Send + Sync {
    fn instance_id(&self) -> &ProviderInstanceId;
    fn driver(&self) -> &ProviderDriverKind;
    fn provider_session_id(&self) -> &ProviderSessionId;
    /// Latest snapshot of the provider session row.
    fn provider_session(&self) -> OrchestrationV2ProviderSession;
    /// Whether a restarted process can pick the native conversation back up.
    fn can_resume_after_restart(&self) -> bool {
        true
    }
    /// Background tasks die with the provider process instead of outliving it.
    fn background_tasks_end_with_process(&self) -> bool {
        false
    }
    fn subscribe_events(&self) -> broadcast::Receiver<EventStreamItem>;

    async fn has_pending_background_work(&self) -> bool {
        false
    }

    fn model_context_window(&self, _selection: &ModelSelection) -> Option<u64> {
        None
    }

    async fn ensure_thread(
        &self,
        input: EnsureThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread>;

    async fn resume_thread(
        &self,
        input: ResumeThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread>;

    async fn start_turn(&self, input: TurnInput) -> AdapterResult<()>;

    async fn resume_turn(&self, input: TurnInput) -> AdapterResult<()> {
        Err(ProviderAdapterError::ResumeUnsupported {
            driver: self.driver().clone(),
            provider_thread_id: input.provider_thread.id,
        })
    }

    async fn compact_thread(&self, input: TurnInput) -> AdapterResult<()> {
        Err(ProviderAdapterError::CompactionUnsupported {
            driver: self.driver().clone(),
            provider_thread_id: input.provider_thread.id,
        })
    }

    async fn steer_turn(&self, input: SteerInput) -> AdapterResult<()> {
        Err(ProviderAdapterError::SteerRunUnsupported {
            driver: self.driver().clone(),
            provider_thread_id: input.provider_thread.id,
        })
    }

    async fn apply_model_selection(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _selection: &ModelSelection,
    ) -> AdapterResult<()> {
        Ok(())
    }

    async fn apply_thread_title(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _title: &str,
    ) -> AdapterResult<()> {
        Ok(())
    }

    async fn interrupt_turn(&self, input: InterruptInput) -> AdapterResult<()>;

    async fn stop_subagent(
        &self,
        _provider_thread: &OrchestrationV2ProviderThread,
        _native_task_id: &str,
    ) -> AdapterResult<Option<SubagentOutcome>> {
        Ok(None)
    }

    async fn unload_thread(&self, _input: UnloadThreadInput) -> AdapterResult<()> {
        Ok(())
    }

    async fn respond_to_runtime_request(
        &self,
        input: RuntimeRequestResponseInput,
    ) -> AdapterResult<()>;

    async fn read_thread_snapshot(
        &self,
        provider_thread: &OrchestrationV2ProviderThread,
    ) -> AdapterResult<ThreadSnapshot>;

    async fn rollback_thread(&self, input: RollbackThreadInput) -> AdapterResult<ThreadSnapshot> {
        Err(ProviderAdapterError::RollbackThread {
            driver: self.driver().clone(),
            provider_thread_id: input.provider_thread.id,
            checkpoint_id: Some(input.target.checkpoint_id().clone()),
            cause: None,
        })
    }

    async fn fork_thread(
        &self,
        input: ForkThreadInput,
    ) -> AdapterResult<OrchestrationV2ProviderThread> {
        Err(ProviderAdapterError::ForkThread {
            driver: self.driver().clone(),
            provider_thread_id: input.source_provider_thread.id,
            cause: None,
        })
    }

    /// Stops the provider process and settles everything still open.
    async fn close(&self);
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn instance_id(&self) -> &ProviderInstanceId;
    fn driver(&self) -> &ProviderDriverKind;

    async fn capabilities(&self) -> AdapterResult<OrchestrationV2ProviderCapabilities>;

    async fn plan_selection_transition(
        &self,
        _current: &ModelSelection,
        _target: &ModelSelection,
        _session_capabilities: &OrchestrationV2ProviderCapabilities,
    ) -> AdapterResult<SelectionTransitionPlan> {
        Ok(SelectionTransitionPlan::ApplyOnNextTurn)
    }

    /// Whether this text must run as its own turn (for example a slash command).
    async fn needs_own_turn(&self, _text: &str, _provider_thread_id: &ProviderThreadId) -> bool {
        false
    }

    async fn open_session(&self, input: OpenSessionInput)
        -> AdapterResult<Arc<dyn SessionRuntime>>;
}

/// `"{driver}:instance:{id}"`: state continues only within the same provider instance.
pub fn default_continuation_identity(
    driver: &ProviderDriverKind,
    instance_id: &ProviderInstanceId,
) -> String {
    format!("{driver}:instance:{instance_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_identity_is_per_instance() {
        assert_eq!(
            default_continuation_identity(
                &ProviderDriverKind::new("opencode"),
                &ProviderInstanceId::new("work")
            ),
            "opencode:instance:work"
        );
    }
}
