//! Provider drivers and instances. Port of upstream `driver.ts`, `auth.ts`,
//! `snapshot.ts`, `maintenance.ts`, `adapterDriver.ts`, `instanceIdentity.ts` and `errors.ts`.

use std::sync::Arc;

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use serde_json::Value;
use t3rs_contracts::{
    AcpRegistryListProvidersResult, AcpRegistryListSessionsResult, AcpRegistryOperationError,
    ChatGptReconnectProfile, ChatGptTransferredProfile, ProviderAuthRespondInput,
    ProviderAuthState, ProviderConsumeResetCreditOutcome, ProviderDriverKind, ProviderInstanceId,
    ProviderOptionDescriptor, ProviderRuntimeModeLimit, ProviderSetupError,
    ProviderUsageLimitsUpdate, ServerProvider, ServerProviderContinuation, ServerProviderModel,
    ServerSettingsError,
};
pub use t3rs_core::session_transition::ContinuationIdentity;

use crate::adapter::ProviderAdapter;
use crate::cause::ErrorCause;
use crate::env::EnvMap;
use crate::host::CredentialBinding;
use crate::text_generation::ProviderTextGeneration;

/// A driver could not create an instance. The registry turns this into an unavailable snapshot.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("Provider driver '{driver}' failed to create instance '{instance_id}': {detail}")]
pub struct ProviderDriverError {
    pub driver: ProviderDriverKind,
    pub instance_id: ProviderInstanceId,
    pub detail: String,
    pub cause: Option<ErrorCause>,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("Failed to create orchestration-v2 provider adapter {instance_id} ({driver}): {detail}")]
pub struct ProviderAdapterDriverCreateError {
    pub driver: ProviderDriverKind,
    pub instance_id: ProviderInstanceId,
    pub detail: String,
    pub cause: Option<ErrorCause>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDriverMetadata {
    pub display_name: String,
    /// Unlabeled snapshots leave displayName out instead of reporting this one.
    pub snapshot_omits_display_name: bool,
    /// False rejects multiple instances of a global resource.
    pub supports_multiple_instances: bool,
    pub has_default_instance: bool,
}

impl ProviderDriverMetadata {
    pub fn new(display_name: impl Into<String>) -> Self {
        Self {
            display_name: display_name.into(),
            snapshot_omits_display_name: false,
            supports_multiple_instances: true,
            has_default_instance: false,
        }
    }
}

/// Instances with equal identities can continue each other's native conversations.
pub fn default_provider_continuation_identity(
    driver_kind: &ProviderDriverKind,
    instance_id: &ProviderInstanceId,
) -> ContinuationIdentity {
    ContinuationIdentity {
        driver_kind: driver_kind.clone(),
        continuation_key: format!("{driver_kind}:instance:{instance_id}"),
    }
}

/// Stamps a driver's snapshot draft with the instance it belongs to.
pub fn with_instance_identity(
    mut snapshot: ServerProvider,
    instance_id: &ProviderInstanceId,
    driver_kind: &ProviderDriverKind,
    display_name: Option<&str>,
    accent_color: Option<&str>,
    continuation_group_key: &str,
) -> ServerProvider {
    snapshot.instance_id = instance_id.clone();
    snapshot.driver = driver_kind.clone();
    if let Some(name) = display_name.filter(|name| !name.is_empty()) {
        snapshot.display_name = Some(name.to_owned());
    }
    if let Some(color) = accent_color.filter(|color| !color.is_empty()) {
        snapshot.accent_color = Some(color.to_owned());
    }
    snapshot.continuation = Some(ServerProviderContinuation {
        group_key: continuation_group_key.to_owned(),
    });
    snapshot
}

/// A provider snapshot scoped to one working directory.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderWorkspaceSnapshot {
    pub provider: ServerProvider,
    pub slash_commands_pending: Option<bool>,
    pub option_descriptors: Option<Vec<ProviderOptionDescriptor>>,
    /// Set only when the directory's catalog differs from the machine snapshot's.
    pub workspace_models: Option<Vec<ServerProviderModel>>,
    /// The directory's catalog could not be read, so keep the models found before.
    pub workspace_models_pending: bool,
}

/// authLabel names the plan, for drivers whose usage report carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderUsageLimitsReport {
    pub update: ProviderUsageLimitsUpdate,
    pub checked_at: String,
    pub auth_label: Option<String>,
    /// A full reading replaces sparse windows and clears a previous probe failure.
    pub complete: bool,
    /// The user withdrew usage access: drop every window and ask for access again.
    pub needs_usage_access: bool,
}

/// Runs a provider's own updater.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderMaintenanceCommandAction {
    pub command: String,
    pub executable: String,
    pub args: Vec<String>,
    pub lock_key: String,
    /// The provider's environment, including its PATH and custom home.
    pub env: Option<EnvMap>,
}

pub type ProgressSink = Arc<dyn Fn(String) + Send + Sync>;

/// Updates a runtime T3 Code installed itself.
#[async_trait]
pub trait ProviderMaintenanceManagedAction: Send + Sync {
    fn lock_key(&self) -> &str;
    /// Completes once the new runtime is installed. `on_progress` takes each step's status line.
    async fn run(&self, on_progress: ProgressSink) -> Result<(), ErrorCause>;
}

/// What the installer knows about the newest release.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LatestVersion {
    /// Defer to the package registry.
    #[default]
    Deferred,
    /// The installer could not determine it.
    Undetermined,
    Known(String),
}

pub type VersionComparator = Arc<dyn Fn(&str, &str) -> std::cmp::Ordering + Send + Sync>;
pub type LatestVersionLookup = Arc<dyn Fn() -> BoxFuture<'static, Option<String>> + Send + Sync>;

#[derive(Clone)]
pub struct ProviderMaintenanceCapabilities {
    pub provider: ProviderDriverKind,
    pub package_name: Option<String>,
    pub update: Option<ProviderMaintenanceCommandAction>,
    pub latest_version: LatestVersion,
    /// Deferred until update checks are enabled; `None` falls back to `latest_version`, then npm.
    pub lookup_latest_version: Option<LatestVersionLookup>,
    /// Separates installer release channels that share an update command.
    pub latest_version_cache_key: Option<String>,
    /// Fail closed when the live lookup cannot verify what an unpinned updater would install.
    pub require_verified_latest_version: bool,
    pub compare_versions: Option<VersionComparator>,
    /// Resolved executable path for advisories when no update command is proven.
    pub install_path: Option<String>,
    /// Displayed for manual updates; never executed by T3 Code.
    pub manual_command: Option<String>,
    /// Used when there is no `update` command.
    pub managed_update: Option<Arc<dyn ProviderMaintenanceManagedAction>>,
}

impl ProviderMaintenanceCapabilities {
    /// A provider T3 Code cannot update.
    pub fn manual_only(provider: ProviderDriverKind, package_name: Option<String>) -> Self {
        Self {
            provider,
            package_name,
            update: None,
            latest_version: LatestVersion::Deferred,
            lookup_latest_version: None,
            latest_version_cache_key: None,
            require_verified_latest_version: false,
            compare_versions: None,
            install_path: None,
            manual_command: None,
            managed_update: None,
        }
    }
}

/// The live status snapshot of one provider instance.
#[async_trait]
pub trait ManagedServerProvider: Send + Sync {
    /// Cached; pass `fresh` before executing updates.
    async fn resolve_maintenance(&self, fresh: bool) -> ProviderMaintenanceCapabilities;
    async fn get_snapshot(&self) -> ServerProvider;
    /// True while `get_snapshot` still returns the placeholder from before the first check.
    async fn is_awaiting_first_check(&self) -> bool {
        false
    }
    async fn refresh(&self) -> ServerProvider;
    /// `fresh` marks a user's refresh, which skips a provider's own limit on how often it reads.
    async fn refresh_usage(&self, _fresh: bool) -> Result<(), ServerSettingsError> {
        Ok(())
    }
    fn stream_changes(&self) -> BoxStream<'static, ServerProvider>;
    /// Merges windows by id and sets any authLabel; an update with no window leaves the
    /// snapshot untouched unless it sets `needs_usage_access`.
    async fn apply_usage_limits(&self, update: ProviderUsageLimitsReport);
}

/// Stops the instance's sessions before its credentials change.
pub type StopSessions =
    Arc<dyn Fn() -> BoxFuture<'static, Result<(), ProviderSetupError>> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthCallbackMode {
    #[default]
    Server,
    Client,
}

#[derive(Debug, Clone, Default)]
pub struct AuthStartOptions {
    pub method_id: Option<String>,
    pub return_url: Option<String>,
    pub callback_mode: Option<AuthCallbackMode>,
}

/// Sign-in for one provider instance, scoped by owner session and flow.
/// Optional operations report `None`/unsupported through [`Self::supports`].
#[async_trait]
pub trait ProviderAuthController: Send + Sync {
    fn credential_binding(&self) -> Option<CredentialBinding> {
        None
    }

    async fn is_changing_credentials(&self) -> bool {
        false
    }
    async fn invalidate(&self) {}
    async fn refresh_methods(&self) {}

    /// `None` when the controller cannot remove methods.
    async fn remove_method(
        &self,
        _method_id: &str,
    ) -> Option<Result<ProviderAuthState, ProviderSetupError>> {
        None
    }

    async fn reconnect_profile(
        &self,
        _method_id: &str,
    ) -> Option<Result<Option<ChatGptReconnectProfile>, ProviderSetupError>> {
        None
    }

    async fn import_profile(
        &self,
        _profile: ChatGptTransferredProfile,
        _stop_sessions: StopSessions,
    ) -> Option<Result<ProviderAuthState, ProviderSetupError>> {
        None
    }

    /// Runs `update` on the stored credentials with sessions stopped.
    async fn adopt_credentials(
        &self,
        _update: BoxFuture<'static, Result<(), ProviderSetupError>>,
        _stop_sessions: StopSessions,
    ) -> Option<Result<ProviderAuthState, ProviderSetupError>> {
        None
    }

    async fn start(
        &self,
        owner_session_id: &str,
        stop_sessions: Option<StopSessions>,
        options: AuthStartOptions,
    ) -> Result<ProviderAuthState, ProviderSetupError>;

    async fn complete(
        &self,
        owner_session_id: &str,
        flow_id: &str,
        callback_url: &str,
    ) -> Result<ProviderAuthState, ProviderSetupError>;

    async fn cancel(
        &self,
        owner_session_id: &str,
        flow_id: &str,
    ) -> Result<ProviderAuthState, ProviderSetupError>;

    async fn respond(
        &self,
        _owner_session_id: &str,
        _input: ProviderAuthRespondInput,
    ) -> Option<Result<ProviderAuthState, ProviderSetupError>> {
        None
    }

    async fn logout(
        &self,
        stop_sessions: StopSessions,
    ) -> Result<ProviderAuthState, ProviderSetupError>;

    fn subscribe(&self, owner_session_id: &str) -> BoxStream<'static, ProviderAuthState>;

    /// True when a prompt is the provider's own logout command, which must not reach a turn.
    fn is_logout_prompt(&self, _text: &str, _has_attachments: bool) -> bool {
        false
    }
}

/// Native session management an ACP registry instance offers.
#[async_trait]
pub trait AcpSessionManagement: Send + Sync {
    async fn list_sessions(
        &self,
        cwd: &str,
        cursor: Option<&str>,
    ) -> Result<AcpRegistryListSessionsResult, AcpRegistryOperationError>;
    async fn logout(&self, cwd: &str) -> Result<(), AcpRegistryOperationError>;
    async fn delete_session(
        &self,
        cwd: &str,
        session_id: &str,
    ) -> Result<(), AcpRegistryOperationError>;
    async fn list_providers(
        &self,
        cwd: &str,
    ) -> Result<AcpRegistryListProvidersResult, AcpRegistryOperationError>;
    async fn set_provider(
        &self,
        cwd: &str,
        provider_id: &str,
        api_type: &str,
        base_url: &str,
        headers: Option<&std::collections::BTreeMap<String, String>>,
    ) -> Result<(), AcpRegistryOperationError>;
    async fn disable_provider(
        &self,
        cwd: &str,
        provider_id: &str,
    ) -> Result<(), AcpRegistryOperationError>;
}

/// One configured provider instance. Instances never share mutable state.
#[async_trait]
pub trait ProviderInstance: Send + Sync {
    fn instance_id(&self) -> &ProviderInstanceId;
    fn driver_kind(&self) -> &ProviderDriverKind;
    fn continuation_identity(&self) -> &ContinuationIdentity;
    fn display_name(&self) -> Option<&str>;
    fn accent_color(&self) -> Option<&str> {
        None
    }
    fn enabled(&self) -> bool;
    fn snapshot(&self) -> Arc<dyn ManagedServerProvider>;

    /// `None` when the instance has no per-directory snapshot.
    async fn snapshot_for_cwd(
        &self,
        _cwd: &str,
    ) -> Option<Result<ProviderWorkspaceSnapshot, ProviderDriverError>> {
        None
    }

    /// Modes this instance offers that cannot run in `cwd`. Must stay cheap: clients ask whenever
    /// a mode picker opens, so read configuration and never start the provider.
    async fn runtime_mode_limits_for_cwd(&self, _cwd: &str) -> Vec<ProviderRuntimeModeLimit> {
        Vec::new()
    }

    /// Cwds whose workspace skills or models may have changed. Ends when the instance is torn down.
    fn workspace_rescans(&self) -> Option<BoxStream<'static, String>> {
        None
    }

    async fn refresh_models(&self) -> Result<(), ProviderDriverError> {
        Ok(())
    }

    async fn invalidate_caches(&self) {}

    /// Moves a long-lived service onto a newly updated binary before its version is read back.
    async fn after_update(&self) -> Result<(), ProviderDriverError> {
        Ok(())
    }

    async fn consume_reset_credit(
        &self,
        _credit_id: Option<&str>,
    ) -> Option<Result<ProviderConsumeResetCreditOutcome, ProviderDriverError>> {
        None
    }

    fn orchestration_adapter(&self) -> Arc<dyn ProviderAdapter>;
    fn text_generation(&self) -> Arc<dyn ProviderTextGeneration>;
    fn auth(&self) -> Option<Arc<dyn ProviderAuthController>> {
        None
    }
    fn acp_session_management(&self) -> Option<Arc<dyn AcpSessionManagement>> {
        None
    }

    /// Releases everything the instance owns. Upstream ties this to the instance scope.
    async fn shutdown(&self) {}
}

/// Reads whether the user lets T3 read this provider's usage files and sign-in. Read it on
/// each probe: it changes without recreating the instance.
pub type UsageAccess = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

#[derive(Clone)]
pub struct ProviderDriverCreateInput {
    pub instance_id: ProviderInstanceId,
    pub display_name: Option<String>,
    pub accent_color: Option<String>,
    /// Resolved variables; an entry without a value is an unresolved secret.
    pub environment: Vec<t3rs_contracts::ProviderInstanceConfigEnvironmentItem>,
    pub enabled: bool,
    /// Absent means not allowed.
    pub usage_access: Option<UsageAccess>,
    /// The instance's stored config, already validated by [`ProviderDriver::decode_config`].
    pub config: Value,
}

impl ProviderDriverCreateInput {
    pub async fn usage_access_allowed(&self) -> bool {
        match &self.usage_access {
            Some(read) => read().await,
            None => false,
        }
    }
}

/// Creates instances of one driver kind. `create` calls with a different instance id or
/// config must share no mutable state.
#[async_trait]
pub trait ProviderDriver: Send + Sync {
    fn driver_kind(&self) -> &ProviderDriverKind;
    fn metadata(&self) -> &ProviderDriverMetadata;
    fn default_config(&self) -> Value;
    /// Validates and normalizes stored config. The error text is shown as the snapshot detail.
    fn decode_config(&self, config: &Value) -> Result<Value, String>;
    /// Failures become unavailable snapshots; implementations must not panic.
    async fn create(
        &self,
        input: ProviderDriverCreateInput,
    ) -> Result<Arc<dyn ProviderInstance>, ProviderDriverError>;
}

/// Creates only the orchestration adapter of a driver.
#[async_trait]
pub trait ProviderAdapterDriver: Send + Sync {
    fn driver_kind(&self) -> &ProviderDriverKind;
    fn default_config(&self) -> Value;
    fn decode_config(&self, config: &Value) -> Result<Value, String>;
    async fn create(
        &self,
        input: ProviderDriverCreateInput,
    ) -> Result<Arc<dyn ProviderAdapter>, ProviderAdapterDriverCreateError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_continuation_identity_is_keyed_by_instance() {
        let identity = default_provider_continuation_identity(
            &ProviderDriverKind::new("codex"),
            &ProviderInstanceId::new("codex_work"),
        );
        assert_eq!(identity.continuation_key, "codex:instance:codex_work");
    }

    #[test]
    fn driver_error_names_driver_and_instance() {
        let error = ProviderDriverError {
            driver: ProviderDriverKind::new("codex"),
            instance_id: ProviderInstanceId::new("codex_work"),
            detail: "binary missing".into(),
            cause: None,
        };
        assert_eq!(
            error.to_string(),
            "Provider driver 'codex' failed to create instance 'codex_work': binary missing"
        );
    }
}
