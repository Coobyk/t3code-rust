//! What the server gives provider drivers. Port of upstream `ProviderHost.ts`,
//! `snapshotSettings.ts`, `ProviderEventLoggers.ts` and `ProviderContinuationRequests.ts`.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use t3rs_contracts::{
    BackgroundScope, ChatAttachment, MessageId, OrchestrationV2Notification, ProviderDriverKind,
    ProviderThreadId, RunId, ServerSettings, ServerSettingsError, ThreadId,
};
use tokio::sync::{mpsc, Mutex};

use crate::compatibility::ProviderCompatibilityLookup;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderHostPaths {
    pub cwd: PathBuf,
    pub base_dir: PathBuf,
    pub state_dir: PathBuf,
    pub provider_status_cache_dir: PathBuf,
    /// Where chat attachments are stored; agents that sandbox file reads must be granted it.
    pub attachments_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialOperation {
    Get,
    Set,
    Remove,
}

impl CredentialOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "get",
            Self::Set => "set",
            Self::Remove => "remove",
        }
    }
}

/// The store failed. The cause is kept out of the message: it can name secret paths.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Could not {} stored provider credentials.", .operation.as_str())]
pub struct ProviderCredentialError {
    pub operation: CredentialOperation,
}

/// Instances whose bindings are equal share these credentials.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CredentialBinding {
    pub owner: CredentialOwner,
    pub key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CredentialOwner {
    Provider,
    T3,
}

/// Credentials T3 stores for one provider binding.
#[async_trait]
pub trait ProviderCredentials: Send + Sync {
    fn binding(&self) -> &CredentialBinding;
    async fn get(&self) -> Result<Option<Vec<u8>>, ProviderCredentialError>;
    async fn set(&self, credentials: Vec<u8>) -> Result<(), ProviderCredentialError>;
    async fn remove(&self) -> Result<(), ProviderCredentialError>;
}

/// Server settings as providers read them.
#[async_trait]
pub trait ProviderHostSettings: Send + Sync {
    async fn get(&self) -> Result<ServerSettings, ServerSettingsError>;
    /// Changes buffered from the moment of the call.
    fn subscribe(&self) -> BoxStream<'static, ServerSettings>;
}

/// Stops counting a tracked agent when dropped.
pub struct AgentTracking(Option<Box<dyn FnOnce() + Send>>);

impl AgentTracking {
    pub fn new(stop: impl FnOnce() + Send + 'static) -> Self {
        Self(Some(Box::new(stop)))
    }

    pub fn untracked() -> Self {
        Self(None)
    }
}

impl Drop for AgentTracking {
    fn drop(&mut self) {
        if let Some(stop) = self.0.take() {
            stop();
        }
    }
}

#[async_trait]
pub trait ProviderHost: Send + Sync {
    fn paths(&self) -> &ProviderHostPaths;
    fn settings(&self) -> &dyn ProviderHostSettings;

    async fn should_run_background_work(&self, _scope: &BackgroundScope) -> bool {
        true
    }

    /// Completes once server startup finishes; first provider checks wait for it.
    async fn await_server_ready(&self) {}

    /// Absolute attachment path, or `None` if the id does not resolve inside the attachments dir.
    fn resolve_attachment_path(&self, attachment: &ChatAttachment) -> Option<PathBuf>;

    async fn resolve_extracted_text_path(&self, _path: &str) -> Option<String> {
        None
    }

    /// Counts a running agent for local server discovery until the guard drops.
    fn track_agent(&self) -> AgentTracking {
        AgentTracking::untracked()
    }

    async fn credentials(&self, namespace: &str, binding_id: &str) -> Arc<dyn ProviderCredentials>;

    /// A driver declares its minimum version in the policy and asks here, not in a constant.
    fn compatibility(&self) -> Arc<dyn ProviderCompatibilityLookup>;
}

/// The settings a provider snapshot depends on.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderSnapshotSettings<S> {
    pub provider: S,
    pub enable_provider_update_checks: bool,
}

impl<S: Clone> ProviderSnapshotSettings<S> {
    pub fn new(provider: &S, settings: &ServerSettings) -> Self {
        Self {
            provider: provider.clone(),
            enable_provider_update_checks: settings.enable_provider_update_checks.unwrap_or(true),
        }
    }
}

pub fn have_provider_snapshot_settings_changed<S: PartialEq>(
    previous: &ProviderSnapshotSettings<S>,
    next: &ProviderSnapshotSettings<S>,
) -> bool {
    previous != next
}

/// One NDJSON log of provider events.
#[async_trait]
pub trait EventNdjsonLogger: Send + Sync {
    fn file_path(&self) -> &std::path::Path;
    async fn write(&self, event: &serde_json::Value, thread_id: Option<&ThreadId>);
    async fn close(&self);
}

/// Native and canonical event logs; both absent by default.
#[derive(Clone, Default)]
pub struct ProviderEventLoggers {
    pub native: Option<Arc<dyn EventNdjsonLogger>>,
    pub canonical: Option<Arc<dyn EventNdjsonLogger>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContinuationDelivery {
    /// Ingests output the CLI already buffered.
    #[default]
    AdapterBuffered,
    /// Delivers app-owned wake text.
    MessageText,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DelegatedCompletionRef {
    pub parent_run_id: RunId,
    pub generation: u64,
    pub message_id: MessageId,
}

/// Fencing an adapter attaches so a stale wake cannot dispatch.
#[async_trait]
pub trait ContinuationGuard: Send + Sync {
    /// Runs `dispatch` only while the request is still the current one. False when skipped.
    async fn dispatch_if_current(&self, dispatch: BoxFuture<'_, ()>) -> bool;
    async fn clear_if_current(&self) {}
    /// The run this request dispatched ended without starting, e.g. a cancelled queued run.
    async fn on_run_ended_without_starting(&self) {}
}

/// An adapter asking orchestration to continue a provider thread on its own initiative.
#[derive(Clone)]
pub struct ProviderContinuationRequest {
    pub thread_id: ThreadId,
    pub provider_thread_id: ProviderThreadId,
    pub driver: ProviderDriverKind,
    pub detail: Option<String>,
    pub notification: Option<OrchestrationV2Notification>,
    pub delegated_completion: Option<DelegatedCompletionRef>,
    pub delivery: ContinuationDelivery,
    pub message_id: Option<MessageId>,
    pub guard: Option<Arc<dyn ContinuationGuard>>,
}

/// Queue between adapters and the worker that drains continuation requests. The default
/// drops requests; share a [`ProviderContinuationRequests::live`] one with the worker.
#[derive(Clone, Default)]
pub struct ProviderContinuationRequests {
    queue: Option<(
        mpsc::UnboundedSender<ProviderContinuationRequest>,
        Arc<Mutex<mpsc::UnboundedReceiver<ProviderContinuationRequest>>>,
    )>,
}

impl ProviderContinuationRequests {
    pub fn live() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self {
            queue: Some((sender, Arc::new(Mutex::new(receiver)))),
        }
    }

    pub fn offer(&self, request: ProviderContinuationRequest) {
        if let Some((sender, _)) = &self.queue {
            let _ = sender.send(request);
        }
    }

    /// Waits for the next request. Never completes on the dropping default.
    pub async fn take(&self) -> ProviderContinuationRequest {
        match &self.queue {
            Some((_, receiver)) => match receiver.lock().await.recv().await {
                Some(request) => request,
                None => std::future::pending().await,
            },
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(detail: &str) -> ProviderContinuationRequest {
        ProviderContinuationRequest {
            thread_id: ThreadId::new("thread:1"),
            provider_thread_id: ProviderThreadId::new("provider-thread:1"),
            driver: ProviderDriverKind::new("codex"),
            detail: Some(detail.into()),
            notification: None,
            delegated_completion: None,
            delivery: ContinuationDelivery::default(),
            message_id: None,
            guard: None,
        }
    }

    #[tokio::test]
    async fn live_queue_is_fifo_and_default_drops() {
        let live = ProviderContinuationRequests::live();
        live.offer(request("a"));
        live.clone().offer(request("b"));
        assert_eq!(live.take().await.detail.as_deref(), Some("a"));
        assert_eq!(live.take().await.detail.as_deref(), Some("b"));
        let dropping = ProviderContinuationRequests::default();
        dropping.offer(request("lost"));
        let waited =
            tokio::time::timeout(std::time::Duration::from_millis(10), dropping.take()).await;
        assert!(waited.is_err());
    }

    #[test]
    fn credential_errors_hide_the_cause() {
        let error = ProviderCredentialError {
            operation: CredentialOperation::Set,
        };
        assert_eq!(
            error.to_string(),
            "Could not set stored provider credentials."
        );
    }
}
