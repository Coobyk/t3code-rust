//! Issues and spends bootstrap credentials.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use t3rs_contracts::{
    AuthClientMetadata, AuthConnectDevice, AuthConnectDeviceRequest, AuthEnvironmentScope,
    AuthMcpClientAccess, AuthPairingLink, ServerAuthBootstrapMethod,
};
use tokio::sync::broadcast;

use super::codes::{
    connect_device_verification_code, generate_pairing_token, is_valid_desktop_bootstrap_token,
    mcp_approval_code, normalize_presented_credential, DESKTOP_BOOTSTRAP_TOKEN_WINDOW_MS,
    MCP_APPROVAL_SUBJECT_PREFIX,
};
use super::repository::{
    ConsumePairingLink, CreatePairingLink, PairingLinkRow, PairingRepository,
    RevokeUnspentByProofKey,
};
use crate::auth::error::{AuthError, RepositoryError};
use crate::auth::scopes::{administrative_client_scopes, standard_client_scopes};
use crate::encoding::random_uuid;
use crate::time::{format_iso, EpochMillis, SharedClock, HOUR_MS, MINUTE_MS};

pub const DEFAULT_ONE_TIME_TOKEN_TTL_MS: i64 = 5 * MINUTE_MS;
pub const DESKTOP_BOOTSTRAP_TTL_MS: i64 = 24 * HOUR_MS;
pub const DEV_STARTUP_TTL_MS: i64 = 24 * HOUR_MS;

#[derive(Debug, Clone, PartialEq)]
pub struct BootstrapGrant {
    pub method: ServerAuthBootstrapMethod,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub subject: String,
    pub label: Option<String>,
    pub proof_key_thumbprint: Option<String>,
    pub expires_at: EpochMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BootstrapCredentialInvalid {
    #[error("Unknown bootstrap credential.")]
    Unknown,
    #[error("Bootstrap credential expired.")]
    Expired,
    #[error("Bootstrap credential proof key mismatch.")]
    ProofKeyMismatch,
    #[error("Bootstrap credential is no longer available.")]
    Unavailable,
    /// The credential is valid but its T3 Connect device key still waits for approval.
    #[error("This T3 Connect device is waiting for approval.")]
    ConnectApprovalPending { pairing_link_id: String },
}

#[derive(Debug, thiserror::Error)]
pub enum BootstrapCredentialError {
    #[error(transparent)]
    Invalid(#[from] BootstrapCredentialInvalid),
    #[error("The requested authentication scope was not granted.")]
    ScopeNotGranted,
    #[error("{operation}")]
    Internal {
        operation: String,
        #[source]
        cause: RepositoryError,
    },
}

impl From<BootstrapCredentialError> for AuthError {
    fn from(error: BootstrapCredentialError) -> Self {
        match error {
            BootstrapCredentialError::Invalid(invalid) => AuthError::invalid(invalid.to_string()),
            BootstrapCredentialError::ScopeNotGranted => AuthError::invalid(error.to_string()),
            BootstrapCredentialError::Internal { cause, .. } => AuthError::Repository(cause),
        }
    }
}

fn internal(
    operation: impl Into<String>,
) -> impl FnOnce(RepositoryError) -> BootstrapCredentialError {
    let operation = operation.into();
    move |cause| BootstrapCredentialError::Internal { operation, cause }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IssuedBootstrapCredential {
    pub id: String,
    pub credential: String,
    pub label: Option<String>,
    pub proof_key_thumbprint: Option<String>,
    pub expires_at: EpochMillis,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BootstrapCredentialChange {
    PairingLinkUpserted(AuthPairingLink),
    PairingLinkRemoved(String),
    ConnectDevicesChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssuePurpose {
    Startup,
}

#[derive(Debug, Clone, Default)]
pub struct IssueOneTimeToken {
    pub ttl_ms: Option<i64>,
    pub scopes: Option<Vec<AuthEnvironmentScope>>,
    pub subject: Option<String>,
    pub label: Option<String>,
    pub proof_key_thumbprint: Option<String>,
    pub purpose: Option<IssuePurpose>,
    /// Issues a hidden `<LEVEL>-` code that only an agent sign-in at this level can spend.
    pub mcp_approval: Option<AuthMcpClientAccess>,
    /// Spendable only after someone trusts `proof_key_thumbprint` as a T3 Connect device.
    pub requires_connect_approval: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ConsumeInput {
    pub proof_key_thumbprint: Option<String>,
    pub requested_scopes: Option<Vec<AuthEnvironmentScope>>,
    /// All scopes must be granted; `requested_scopes` only requires an overlap for OAuth.
    pub required_scopes: Option<Vec<AuthEnvironmentScope>>,
    pub allowed_subject: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PairingGrantConfig {
    /// A development server; startup links then live a day.
    pub development: bool,
    /// Static desktop seed, used only when no rotating secret is configured.
    pub desktop_bootstrap_token: Option<String>,
    pub desktop_bootstrap_secret: Option<String>,
}

#[derive(Debug, Clone)]
struct SeededGrant {
    grant: BootstrapGrant,
    /// `None` is unbounded.
    remaining_uses: Option<u32>,
}

fn scopes_granted(granted: &[AuthEnvironmentScope], input: &ConsumeInput) -> bool {
    input
        .requested_scopes
        .as_ref()
        .is_none_or(|requested| requested.iter().any(|scope| granted.contains(scope)))
        && input
            .required_scopes
            .as_ref()
            .is_none_or(|required| required.iter().all(|scope| granted.contains(scope)))
}

fn to_pairing_link(row: &PairingLinkRow) -> AuthPairingLink {
    AuthPairingLink {
        id: row.id.clone(),
        scopes: row.scopes.clone(),
        permissions: None,
        subject: row.subject.clone(),
        label: row.label.clone().filter(|label| !label.is_empty()),
        created_at: format_iso(row.created_at),
        expires_at: format_iso(row.expires_at),
        connect_device_request: match &row.proof_key_thumbprint {
            Some(thumbprint) if row.requires_connect_approval && !thumbprint.is_empty() => {
                Some(AuthConnectDeviceRequest {
                    verification_code: connect_device_verification_code(thumbprint),
                    client: row.requested_client.clone(),
                })
            }
            _ => None,
        },
    }
}

fn access_wire_name(access: &AuthMcpClientAccess) -> String {
    serde_json::to_value(access)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// The reserved subject of a code that approves an agent sign-in at `access`.
pub fn mcp_approval_subject(access: &AuthMcpClientAccess) -> String {
    format!("{MCP_APPROVAL_SUBJECT_PREFIX}{}", access_wire_name(access))
}

pub struct PairingGrantStore {
    config: PairingGrantConfig,
    links: Arc<dyn PairingRepository>,
    clock: SharedClock,
    seeded: Mutex<HashMap<String, SeededGrant>>,
    changes: broadcast::Sender<BootstrapCredentialChange>,
}

impl PairingGrantStore {
    pub fn new(
        config: PairingGrantConfig,
        links: Arc<dyn PairingRepository>,
        clock: SharedClock,
    ) -> Self {
        let mut seeded = HashMap::new();
        if let (Some(token), None) = (
            &config.desktop_bootstrap_token,
            &config.desktop_bootstrap_secret,
        ) {
            if !token.is_empty() {
                seeded.insert(
                    token.clone(),
                    SeededGrant {
                        grant: BootstrapGrant {
                            method: ServerAuthBootstrapMethod::DesktopBootstrap,
                            scopes: administrative_client_scopes(),
                            subject: "desktop-bootstrap".to_owned(),
                            label: None,
                            proof_key_thumbprint: None,
                            expires_at: clock.now_millis() + DESKTOP_BOOTSTRAP_TTL_MS,
                        },
                        // Reloads and expired bearer sessions must be able to re-exchange the seed.
                        remaining_uses: None,
                    },
                );
            }
        }
        let (changes, _) = broadcast::channel(256);
        Self {
            config,
            links,
            clock,
            seeded: Mutex::new(seeded),
            changes,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BootstrapCredentialChange> {
        self.changes.subscribe()
    }

    fn emit(&self, change: BootstrapCredentialChange) {
        let _ = self.changes.send(change);
    }

    pub async fn list_active(&self) -> Result<Vec<AuthPairingLink>, BootstrapCredentialError> {
        let rows = self
            .links
            .list_active(self.clock.now_millis())
            .await
            .map_err(internal("Failed to load active pairing links."))?;
        // An approved request only waits for its device to come back and spend it.
        Ok(rows
            .iter()
            .filter(|row| !(row.requires_connect_approval && row.connect_approved))
            .map(to_pairing_link)
            .collect())
    }

    pub async fn revoke(&self, id: &str) -> Result<bool, BootstrapCredentialError> {
        let revoked = self
            .links
            .revoke_link(id, self.clock.now_millis())
            .await
            .map_err(internal(format!("Failed to revoke pairing link '{id}'.")))?;
        if revoked {
            self.emit(BootstrapCredentialChange::PairingLinkRemoved(id.to_owned()));
        }
        Ok(revoked)
    }

    pub async fn issue_one_time_token(
        &self,
        input: IssueOneTimeToken,
    ) -> Result<IssuedBootstrapCredential, BootstrapCredentialError> {
        let id = random_uuid();
        let token = generate_pairing_token();
        let approval = input.mcp_approval.as_ref().and_then(|access| {
            mcp_approval_code(access, &token).map(|code| (code, mcp_approval_subject(access)))
        });
        let (credential, subject) = match approval {
            Some((code, subject)) => (code, subject),
            None => (
                token,
                input.subject.unwrap_or_else(|| "one-time-token".to_owned()),
            ),
        };
        let is_dev_startup =
            self.config.development && input.purpose == Some(IssuePurpose::Startup);
        let ttl = input.ttl_ms.unwrap_or(if is_dev_startup {
            DEV_STARTUP_TTL_MS
        } else {
            DEFAULT_ONE_TIME_TOKEN_TTL_MS
        });
        let now = self.clock.now_millis();
        let expires_at = now + ttl;
        let label = input.label.filter(|label| !label.is_empty());
        let proof_key_thumbprint = input.proof_key_thumbprint.filter(|jkt| !jkt.is_empty());
        let scopes = input.scopes.unwrap_or_else(standard_client_scopes);
        self.links
            .create_link(CreatePairingLink {
                id: id.clone(),
                credential: credential.clone(),
                method: ServerAuthBootstrapMethod::OneTimeToken,
                scopes: scopes.clone(),
                subject: subject.clone(),
                label: label.clone(),
                proof_key_thumbprint: proof_key_thumbprint.clone(),
                requires_connect_approval: input.requires_connect_approval,
                created_at: now,
                expires_at,
            })
            .await
            .map_err(internal(format!(
                "Failed to issue pairing credential '{id}' for '{subject}'."
            )))?;
        // Purpose-bound codes stay out of the pairing links and QR codes that clients show.
        if !subject.starts_with(MCP_APPROVAL_SUBJECT_PREFIX) {
            self.emit(BootstrapCredentialChange::PairingLinkUpserted(
                AuthPairingLink {
                    id: id.clone(),
                    scopes,
                    permissions: None,
                    subject,
                    label: label.clone(),
                    created_at: format_iso(now),
                    expires_at: format_iso(expires_at),
                    connect_device_request: proof_key_thumbprint
                        .as_ref()
                        .filter(|_| input.requires_connect_approval)
                        .map(|thumbprint| AuthConnectDeviceRequest {
                            verification_code: connect_device_verification_code(thumbprint),
                            client: None,
                        }),
                },
            ));
        }
        Ok(IssuedBootstrapCredential {
            id,
            credential,
            label,
            proof_key_thumbprint,
            expires_at,
        })
    }

    /// `None` when the credential is not a seeded grant; the pairing links decide then.
    fn consume_seeded(
        &self,
        credential: &str,
        input: &ConsumeInput,
        now: EpochMillis,
    ) -> Option<Result<BootstrapGrant, BootstrapCredentialError>> {
        let mut seeded = self.seeded.lock().unwrap();
        let entry = seeded.get_mut(credential)?;
        if now >= entry.grant.expires_at {
            seeded.remove(credential);
            return Some(Err(BootstrapCredentialInvalid::Expired.into()));
        }
        if entry.grant.proof_key_thumbprint.is_some()
            && entry.grant.proof_key_thumbprint != input.proof_key_thumbprint
        {
            // Upstream reports this as "not found", so the pairing links get a look too.
            return None;
        }
        if !scopes_granted(&entry.grant.scopes, input) {
            return Some(Err(BootstrapCredentialError::ScopeNotGranted));
        }
        let grant = entry.grant.clone();
        match entry.remaining_uses {
            Some(uses) if uses <= 1 => {
                seeded.remove(credential);
            }
            Some(uses) => entry.remaining_uses = Some(uses - 1),
            None => {}
        }
        Some(Ok(grant))
    }

    pub async fn consume(
        &self,
        credential: &str,
        input: ConsumeInput,
    ) -> Result<BootstrapGrant, BootstrapCredentialError> {
        let now = self.clock.now_millis();
        // Accept tokens derived from the rotating desktop secret; older desktops send only a token.
        if let Some(secret) = &self.config.desktop_bootstrap_secret {
            if is_valid_desktop_bootstrap_token(secret, credential, now) {
                return Ok(BootstrapGrant {
                    method: ServerAuthBootstrapMethod::DesktopBootstrap,
                    scopes: administrative_client_scopes(),
                    subject: "desktop-bootstrap".to_owned(),
                    label: None,
                    proof_key_thumbprint: None,
                    expires_at: now + DESKTOP_BOOTSTRAP_TOKEN_WINDOW_MS,
                });
            }
        }
        if let Some(result) = self.consume_seeded(credential, &input, now) {
            return result;
        }

        let pairing_credential = normalize_presented_credential(credential);
        // Scopes are checked in the update so rejected requests cannot spend one-time links.
        let consumed = self
            .links
            .consume_available(ConsumePairingLink {
                credential: pairing_credential.clone(),
                proof_key_thumbprint: input.proof_key_thumbprint.clone(),
                requested_scopes: input.requested_scopes.clone(),
                required_scopes: input.required_scopes.clone(),
                allowed_subject: input
                    .allowed_subject
                    .clone()
                    .filter(|subject| !subject.is_empty()),
                now,
            })
            .await
            .map_err(internal(
                "Failed to atomically consume an available bootstrap credential.",
            ))?;
        if let Some(row) = consumed {
            if !row.subject.starts_with(MCP_APPROVAL_SUBJECT_PREFIX) {
                self.emit(BootstrapCredentialChange::PairingLinkRemoved(
                    row.id.clone(),
                ));
            }
            return Ok(BootstrapGrant {
                method: row.method,
                scopes: row.scopes,
                subject: row.subject,
                label: row.label.filter(|label| !label.is_empty()),
                proof_key_thumbprint: row.proof_key_thumbprint.filter(|jkt| !jkt.is_empty()),
                expires_at: row.expires_at,
            });
        }

        // Nothing was spent; say why.
        let Some(matching) = self
            .links
            .get_by_credential(&pairing_credential)
            .await
            .map_err(internal("Failed to look up bootstrap credential state."))?
        else {
            return Err(BootstrapCredentialInvalid::Unknown.into());
        };
        if matching.revoked_at.is_some() {
            return Err(BootstrapCredentialInvalid::Unavailable.into());
        }
        if matching.consumed_at.is_some() {
            return Err(BootstrapCredentialInvalid::Unknown.into());
        }
        if now >= matching.expires_at {
            return Err(BootstrapCredentialInvalid::Expired.into());
        }
        if matching.proof_key_thumbprint.is_some()
            && matching.proof_key_thumbprint != input.proof_key_thumbprint
        {
            return Err(BootstrapCredentialInvalid::ProofKeyMismatch.into());
        }
        if !scopes_granted(&matching.scopes, &input) {
            return Err(BootstrapCredentialError::ScopeNotGranted);
        }
        if matching.requires_connect_approval && !matching.connect_approved {
            return Err(BootstrapCredentialInvalid::ConnectApprovalPending {
                pairing_link_id: matching.id,
            }
            .into());
        }
        Err(BootstrapCredentialInvalid::Unavailable.into())
    }

    /// A device's open or denied request, reused so retries keep one request and one code.
    pub async fn find_pending_connect(
        &self,
        proof_key_thumbprint: &str,
    ) -> Result<Option<IssuedBootstrapCredential>, BootstrapCredentialError> {
        let row = self
            .links
            .find_pending_connect(proof_key_thumbprint, self.clock.now_millis())
            .await
            .map_err(internal("Failed to look up bootstrap credential state."))?;
        Ok(row.map(|link| IssuedBootstrapCredential {
            id: link.id,
            credential: link.credential,
            label: link.label.filter(|label| !label.is_empty()),
            proof_key_thumbprint: Some(proof_key_thumbprint.to_owned()),
            expires_at: link.expires_at,
        }))
    }

    /// Shows approvers what a waiting device says it is. Only its first description sticks.
    pub async fn record_connect_request_client(
        &self,
        pairing_link_id: &str,
        client: AuthClientMetadata,
    ) -> Result<(), BootstrapCredentialError> {
        let recorded = self
            .links
            .record_connect_request_client(pairing_link_id, client)
            .await
            .map_err(internal("Failed to record-request T3 Connect devices."))?;
        if !recorded {
            return Ok(());
        }
        let row = self
            .links
            .get_active_by_id(pairing_link_id, self.clock.now_millis())
            .await
            .map_err(internal("Failed to look up bootstrap credential state."))?;
        if let Some(row) = row {
            self.emit(BootstrapCredentialChange::PairingLinkUpserted(
                to_pairing_link(&row),
            ));
        }
        Ok(())
    }

    pub async fn trust_connect_device(
        &self,
        proof_key_thumbprint: &str,
        client: AuthClientMetadata,
    ) -> Result<(), BootstrapCredentialError> {
        self.links
            .trust_device(proof_key_thumbprint, Some(client), self.clock.now_millis())
            .await
            .map_err(internal("Failed to trust T3 Connect devices."))?;
        self.emit(BootstrapCredentialChange::ConnectDevicesChanged);
        Ok(())
    }

    /// Trusts the device key behind a waiting request. False when it is gone or not a request.
    pub async fn approve_connect_request(
        &self,
        pairing_link_id: &str,
    ) -> Result<bool, BootstrapCredentialError> {
        let now = self.clock.now_millis();
        let row = self
            .links
            .get_active_by_id(pairing_link_id, now)
            .await
            .map_err(internal("Failed to look up bootstrap credential state."))?;
        let Some((row, thumbprint)) =
            row.filter(|row| row.requires_connect_approval)
                .and_then(|row| {
                    row.proof_key_thumbprint
                        .clone()
                        .map(|thumbprint| (row, thumbprint))
                })
        else {
            return Ok(false);
        };
        self.links
            .trust_device(&thumbprint, row.requested_client, now)
            .await
            .map_err(internal("Failed to trust T3 Connect devices."))?;
        self.emit(BootstrapCredentialChange::PairingLinkRemoved(
            pairing_link_id.to_owned(),
        ));
        self.emit(BootstrapCredentialChange::ConnectDevicesChanged);
        Ok(true)
    }

    pub async fn is_connect_device_trusted(
        &self,
        proof_key_thumbprint: &str,
    ) -> Result<bool, BootstrapCredentialError> {
        self.links
            .is_device_trusted(proof_key_thumbprint)
            .await
            .map_err(internal("Failed to look up bootstrap credential state."))
    }

    pub async fn list_connect_devices(
        &self,
    ) -> Result<Vec<AuthConnectDevice>, BootstrapCredentialError> {
        let rows = self
            .links
            .list_devices()
            .await
            .map_err(internal("Failed to list T3 Connect devices."))?;
        Ok(rows
            .into_iter()
            .map(|row| AuthConnectDevice {
                verification_code: connect_device_verification_code(&row.proof_key_thumbprint),
                proof_key_thumbprint: row.proof_key_thumbprint,
                client: row.client,
                approved_at: format_iso(row.approved_at),
            })
            .collect())
    }

    /// A credential minted before revocation is still spendable; it must die with the trust,
    /// or exchanging it would trust the key again without approval.
    async fn revoke_unspent_links(
        &self,
        input: RevokeUnspentByProofKey,
    ) -> Result<(), BootstrapCredentialError> {
        let ids = self
            .links
            .revoke_unspent_by_proof_key(RevokeUnspentByProofKey {
                revoked_at: self.clock.now_millis(),
                ..input
            })
            .await
            .map_err(internal("Failed to revoke T3 Connect devices."))?;
        for id in ids {
            self.emit(BootstrapCredentialChange::PairingLinkRemoved(id));
        }
        Ok(())
    }

    pub async fn revoke_connect_device(
        &self,
        proof_key_thumbprint: &str,
    ) -> Result<bool, BootstrapCredentialError> {
        self.revoke_unspent_links(RevokeUnspentByProofKey {
            proof_key_thumbprint: Some(proof_key_thumbprint.to_owned()),
            ..Default::default()
        })
        .await?;
        let removed = self
            .links
            .remove_device(proof_key_thumbprint)
            .await
            .map_err(internal("Failed to revoke T3 Connect devices."))?;
        if removed {
            self.emit(BootstrapCredentialChange::ConnectDevicesChanged);
        }
        Ok(removed)
    }

    pub async fn revoke_connect_devices_except(
        &self,
        keep_proof_key_thumbprint: Option<&str>,
    ) -> Result<usize, BootstrapCredentialError> {
        // "Revoke all others" promises every other way in is gone, so unspent codes go too.
        self.revoke_unspent_links(RevokeUnspentByProofKey {
            proof_key_thumbprint: None,
            keep_proof_key_thumbprint: keep_proof_key_thumbprint.map(str::to_owned),
            include_unbound: true,
            revoked_at: 0,
        })
        .await?;
        let removed = self
            .links
            .remove_devices_except(keep_proof_key_thumbprint)
            .await
            .map_err(internal("Failed to revoke T3 Connect devices."))?;
        if removed > 0 {
            self.emit(BootstrapCredentialChange::ConnectDevicesChanged);
        }
        Ok(removed)
    }
}
