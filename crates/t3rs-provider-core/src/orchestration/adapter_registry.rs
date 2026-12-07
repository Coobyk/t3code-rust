//! Looks up the orchestration adapter of a provider instance. Port of upstream
//! `ProviderAdapterRegistry.ts`.

use std::sync::Arc;

use async_trait::async_trait;
use t3rs_contracts::{
    OrchestrationV2ProviderCapabilities, ProviderDriverKind, ProviderInstanceId, ServerProvider,
};

use crate::adapter::{
    AdapterResult, OpenSessionInput, ProviderAdapter, ProviderAdapterError, ProviderSessionRuntime,
    SelectionTransitionInput, SelectionTransitionPlan,
};
use crate::cause::ErrorCause;
use crate::compatibility::{broken_version_detail, ProviderCompatibilityLookup};
use crate::driver::ProviderInstance;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ProviderAdapterRegistryError {
    #[error("{}", lookup_message(.instance_id))]
    Lookup { instance_id: ProviderInstanceId },
    #[error("Failed to read provider metadata for {instance_id}.")]
    Metadata {
        instance_id: ProviderInstanceId,
        cause: ErrorCause,
    },
}

fn lookup_message(instance_id: &ProviderInstanceId) -> String {
    if instance_id.as_str() == "grok" {
        "The legacy Grok Build ACP integration was retired. Choose another provider to continue."
            .to_owned()
    } else {
        format!("No orchestration provider adapter is registered for {instance_id}.")
    }
}

impl ProviderAdapterRegistryError {
    pub fn to_cause(&self) -> ErrorCause {
        match self {
            Self::Lookup { .. } => ErrorCause::tagged("ProviderAdapterRegistryLookupError")
                .with_message(self.to_string()),
            Self::Metadata { cause, .. } => {
                ErrorCause::tagged("ProviderAdapterRegistryMetadataError").with_cause(cause.clone())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderAdapterMetadata {
    pub driver: ProviderDriverKind,
    pub continuation_key: String,
    pub enabled: bool,
    pub capabilities: OrchestrationV2ProviderCapabilities,
}

#[async_trait]
pub trait ProviderAdapterRegistry: Send + Sync {
    async fn get(
        &self,
        instance_id: &ProviderInstanceId,
    ) -> Result<Arc<dyn ProviderAdapter>, ProviderAdapterRegistryError>;

    async fn list(&self) -> Vec<ProviderInstanceId>;

    /// `None` when the registry holds bare adapters and knows no instance metadata.
    async fn metadata(
        &self,
        _instance_id: &ProviderInstanceId,
    ) -> Option<Result<ProviderAdapterMetadata, ProviderAdapterRegistryError>> {
        None
    }
}

/// A fixed set of adapters, for tests and single-provider hosts.
pub struct StaticAdapterRegistry {
    adapters: Vec<Arc<dyn ProviderAdapter>>,
}

impl StaticAdapterRegistry {
    pub fn new(adapters: Vec<Arc<dyn ProviderAdapter>>) -> Self {
        Self { adapters }
    }

    pub fn single(adapter: Arc<dyn ProviderAdapter>) -> Self {
        Self::new(vec![adapter])
    }
}

#[async_trait]
impl ProviderAdapterRegistry for StaticAdapterRegistry {
    async fn get(
        &self,
        instance_id: &ProviderInstanceId,
    ) -> Result<Arc<dyn ProviderAdapter>, ProviderAdapterRegistryError> {
        self.adapters
            .iter()
            .find(|adapter| adapter.instance_id() == instance_id)
            .cloned()
            .ok_or_else(|| ProviderAdapterRegistryError::Lookup {
                instance_id: instance_id.clone(),
            })
    }

    async fn list(&self) -> Vec<ProviderInstanceId> {
        self.adapters
            .iter()
            .map(|adapter| adapter.instance_id().clone())
            .collect()
    }
}

/// The live provider instances, as the adapter registry reads them.
#[async_trait]
pub trait ProviderInstanceLookup: Send + Sync {
    async fn get_instance(
        &self,
        instance_id: &ProviderInstanceId,
    ) -> Option<Arc<dyn ProviderInstance>>;
    async fn list_instances(&self) -> Vec<Arc<dyn ProviderInstance>>;
}

/// Adapters of live instances, with session opens gated on compatibility and sign-in state.
pub struct InstanceAdapterRegistry {
    instances: Arc<dyn ProviderInstanceLookup>,
    compatibility: Arc<dyn ProviderCompatibilityLookup>,
}

impl InstanceAdapterRegistry {
    pub fn new(
        instances: Arc<dyn ProviderInstanceLookup>,
        compatibility: Arc<dyn ProviderCompatibilityLookup>,
    ) -> Self {
        Self {
            instances,
            compatibility,
        }
    }
}

#[async_trait]
impl ProviderAdapterRegistry for InstanceAdapterRegistry {
    async fn get(
        &self,
        instance_id: &ProviderInstanceId,
    ) -> Result<Arc<dyn ProviderAdapter>, ProviderAdapterRegistryError> {
        let instance = self
            .instances
            .get_instance(instance_id)
            .await
            .ok_or_else(|| ProviderAdapterRegistryError::Lookup {
                instance_id: instance_id.clone(),
            })?;
        Ok(Arc::new(GatedAdapter {
            adapter: instance.orchestration_adapter(),
            instance,
            instances: Arc::clone(&self.instances),
            compatibility: Arc::clone(&self.compatibility),
        }))
    }

    async fn list(&self) -> Vec<ProviderInstanceId> {
        self.instances
            .list_instances()
            .await
            .iter()
            .map(|instance| instance.instance_id().clone())
            .collect()
    }

    async fn metadata(
        &self,
        instance_id: &ProviderInstanceId,
    ) -> Option<Result<ProviderAdapterMetadata, ProviderAdapterRegistryError>> {
        let Some(instance) = self.instances.get_instance(instance_id).await else {
            return Some(Err(ProviderAdapterRegistryError::Lookup {
                instance_id: instance_id.clone(),
            }));
        };
        Some(
            instance
                .orchestration_adapter()
                .capabilities()
                .await
                .map(|capabilities| ProviderAdapterMetadata {
                    driver: instance.driver_kind().clone(),
                    continuation_key: instance.continuation_identity().continuation_key.clone(),
                    enabled: instance.enabled(),
                    capabilities,
                })
                .map_err(|error| ProviderAdapterRegistryError::Metadata {
                    instance_id: instance_id.clone(),
                    cause: error.to_cause(),
                }),
        )
    }
}

struct GatedAdapter {
    adapter: Arc<dyn ProviderAdapter>,
    instance: Arc<dyn ProviderInstance>,
    instances: Arc<dyn ProviderInstanceLookup>,
    compatibility: Arc<dyn ProviderCompatibilityLookup>,
}

impl GatedAdapter {
    fn setup_error(&self, input: &OpenSessionInput, detail: String) -> ProviderAdapterError {
        ProviderAdapterError::OpenSession {
            driver: self.adapter.driver().clone(),
            provider_session_id: input.provider_session_id.clone(),
            requires_sign_in: false,
            cause: Some(
                ErrorCause::tagged("ProviderSetupError")
                    .with_field("instanceId", self.instance.instance_id().as_str())
                    .with_field("operation", "session")
                    .with_message(detail),
            ),
        }
    }

    fn broken_detail(&self, snapshot: &ServerProvider) -> Option<String> {
        let version = snapshot.version.as_deref()?;
        let name = snapshot
            .display_name
            .as_deref()
            .or(self.instance.display_name())
            .unwrap_or(self.adapter.driver().as_str());
        let advisory = self.compatibility.lookup(self.adapter.driver(), version);
        broken_version_detail(name, version, advisory.as_ref(), None)
    }
}

#[async_trait]
impl ProviderAdapter for GatedAdapter {
    fn instance_id(&self) -> &ProviderInstanceId {
        self.adapter.instance_id()
    }
    fn driver(&self) -> &ProviderDriverKind {
        self.adapter.driver()
    }
    fn checks_version_at_handshake(&self) -> bool {
        self.adapter.checks_version_at_handshake()
    }
    fn retired(&self) -> Option<futures::future::BoxFuture<'static, ()>> {
        self.adapter.retired()
    }
    async fn capabilities(&self) -> AdapterResult<OrchestrationV2ProviderCapabilities> {
        self.adapter.capabilities().await
    }
    async fn plan_selection_transition(
        &self,
        input: SelectionTransitionInput,
    ) -> AdapterResult<SelectionTransitionPlan> {
        self.adapter.plan_selection_transition(input).await
    }
    fn needs_own_turn(
        &self,
        text: &str,
        provider_thread_id: &t3rs_contracts::ProviderThreadId,
    ) -> bool {
        self.adapter.needs_own_turn(text, provider_thread_id)
    }

    async fn open_session(
        &self,
        input: OpenSessionInput,
    ) -> AdapterResult<Arc<dyn ProviderSessionRuntime>> {
        if !self.adapter.checks_version_at_handshake() {
            let snapshots = self.instance.snapshot();
            if self
                .broken_detail(&snapshots.get_snapshot().await)
                .is_some()
            {
                // The last probe may predate an update, so look again before refusing.
                if let Some(detail) = self.broken_detail(&snapshots.refresh().await) {
                    return Err(self.setup_error(&input, detail));
                }
            }
        }
        if let Some(auth) = self.instance.auth() {
            // Instances that share credentials change sign-in together.
            let related: Vec<Arc<dyn ProviderInstance>> = match auth.credential_binding() {
                Some(binding) => self
                    .instances
                    .list_instances()
                    .await
                    .into_iter()
                    .filter(|peer| {
                        peer.auth()
                            .and_then(|auth| auth.credential_binding())
                            .as_ref()
                            == Some(&binding)
                    })
                    .collect(),
                None => vec![Arc::clone(&self.instance)],
            };
            for peer in related {
                if let Some(peer_auth) = peer.auth() {
                    if peer_auth.is_changing_credentials().await {
                        return Err(self.setup_error(
                            &input,
                            "This provider's sign-in is changing. Try again after it finishes."
                                .to_owned(),
                        ));
                    }
                }
            }
        }
        self.adapter.open_session(input).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeAdapter;

    #[tokio::test]
    async fn static_registry_finds_adapters_and_names_missing_ones() {
        let registry = StaticAdapterRegistry::single(FakeAdapter::new("codex", "codex"));
        assert_eq!(
            registry.list().await,
            vec![ProviderInstanceId::new("codex")]
        );
        assert!(registry
            .get(&ProviderInstanceId::new("codex"))
            .await
            .is_ok());
        let missing = registry
            .get(&ProviderInstanceId::new("claude_work"))
            .await
            .err()
            .unwrap();
        assert_eq!(
            missing.to_string(),
            "No orchestration provider adapter is registered for claude_work."
        );
        let grok = registry
            .get(&ProviderInstanceId::new("grok"))
            .await
            .err()
            .unwrap();
        assert_eq!(
            grok.to_string(),
            "The legacy Grok Build ACP integration was retired. Choose another provider to continue."
        );
        assert!(registry
            .metadata(&ProviderInstanceId::new("codex"))
            .await
            .is_none());
    }
}
