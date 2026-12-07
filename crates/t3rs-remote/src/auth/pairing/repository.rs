//! Persistence contract for pairing links and trusted T3 Connect devices.
//!
//! Both tables sit behind one trait because the consume statement reads device trust in the
//! same statement that spends the link.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use t3rs_contracts::{AuthClientMetadata, AuthEnvironmentScope, ServerAuthBootstrapMethod};

use super::codes::MCP_APPROVAL_SUBJECT_PREFIX;
use crate::auth::error::RepositoryError;
use crate::time::EpochMillis;

#[derive(Debug, Clone, PartialEq)]
pub struct PairingLinkRow {
    pub id: String,
    pub credential: String,
    pub method: ServerAuthBootstrapMethod,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub subject: String,
    pub label: Option<String>,
    pub proof_key_thumbprint: Option<String>,
    pub created_at: EpochMillis,
    pub expires_at: EpochMillis,
    pub consumed_at: Option<EpochMillis>,
    pub revoked_at: Option<EpochMillis>,
    pub requires_connect_approval: bool,
    /// Derived on read: the link's proof key is a trusted device.
    pub connect_approved: bool,
    pub requested_client: Option<AuthClientMetadata>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreatePairingLink {
    pub id: String,
    pub credential: String,
    pub method: ServerAuthBootstrapMethod,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub subject: String,
    pub label: Option<String>,
    pub proof_key_thumbprint: Option<String>,
    pub requires_connect_approval: bool,
    pub created_at: EpochMillis,
    pub expires_at: EpochMillis,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ConsumePairingLink {
    pub credential: String,
    pub proof_key_thumbprint: Option<String>,
    /// At least one must be granted (OAuth asks for a set and accepts a subset).
    pub requested_scopes: Option<Vec<AuthEnvironmentScope>>,
    /// All must be granted.
    pub required_scopes: Option<Vec<AuthEnvironmentScope>>,
    /// The one purpose-bound subject this caller may spend.
    pub allowed_subject: Option<String>,
    pub now: EpochMillis,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RevokeUnspentByProofKey {
    /// Limit to links bound to this key; `None` means every bound link.
    pub proof_key_thumbprint: Option<String>,
    pub keep_proof_key_thumbprint: Option<String>,
    /// Also revoke links bound to no key.
    pub include_unbound: bool,
    pub revoked_at: EpochMillis,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConnectDeviceRow {
    pub proof_key_thumbprint: String,
    pub client: Option<AuthClientMetadata>,
    pub approved_at: EpochMillis,
}

#[async_trait]
pub trait PairingRepository: Send + Sync + 'static {
    async fn create_link(&self, input: CreatePairingLink) -> Result<(), RepositoryError>;

    /// Spends a link in one statement. Every condition is part of the update so a refused
    /// request cannot spend a one-time link: unrevoked, unconsumed, unexpired; a reserved
    /// (`mcp-approval:`) subject only when it equals `allowed_subject`; an unbound link or a
    /// matching proof key; no pending connect approval; and the scope checks.
    async fn consume_available(
        &self,
        input: ConsumePairingLink,
    ) -> Result<Option<PairingLinkRow>, RepositoryError>;

    async fn get_by_credential(
        &self,
        credential: &str,
    ) -> Result<Option<PairingLinkRow>, RepositoryError>;

    /// Unrevoked, unconsumed and unexpired.
    async fn get_active_by_id(
        &self,
        id: &str,
        now: EpochMillis,
    ) -> Result<Option<PairingLinkRow>, RepositoryError>;

    /// Active links, newest first (`created_at DESC, id DESC`).
    async fn list_active(&self, now: EpochMillis) -> Result<Vec<PairingLinkRow>, RepositoryError>;

    /// Revokes an unspent link. Revoking a waiting approval request records a denial. An
    /// already approved request is answered and cannot be revoked.
    async fn revoke_link(&self, id: &str, revoked_at: EpochMillis)
        -> Result<bool, RepositoryError>;

    /// A device's newest open or denied approval request that has not expired. A denied request
    /// stays the device's answer until it expires, so retries do not prompt the approver again.
    async fn find_pending_connect(
        &self,
        proof_key_thumbprint: &str,
        now: EpochMillis,
    ) -> Result<Option<PairingLinkRow>, RepositoryError>;

    /// Records what a waiting device says it is. Only the first description sticks.
    async fn record_connect_request_client(
        &self,
        id: &str,
        client: AuthClientMetadata,
    ) -> Result<bool, RepositoryError>;

    async fn revoke_unspent_by_proof_key(
        &self,
        input: RevokeUnspentByProofKey,
    ) -> Result<Vec<String>, RepositoryError>;

    /// Upserts trust. An existing device keeps its client description when none is given.
    async fn trust_device(
        &self,
        proof_key_thumbprint: &str,
        client: Option<AuthClientMetadata>,
        approved_at: EpochMillis,
    ) -> Result<(), RepositoryError>;

    async fn is_device_trusted(&self, proof_key_thumbprint: &str) -> Result<bool, RepositoryError>;

    /// Newest approval first (`approved_at DESC, proof_key_thumbprint`).
    async fn list_devices(&self) -> Result<Vec<ConnectDeviceRow>, RepositoryError>;

    async fn remove_device(&self, proof_key_thumbprint: &str) -> Result<bool, RepositoryError>;

    async fn remove_devices_except(
        &self,
        keep_proof_key_thumbprint: Option<&str>,
    ) -> Result<usize, RepositoryError>;
}

#[derive(Debug, Clone)]
struct StoredLink {
    row: PairingLinkRow,
    connect_denied: bool,
}

#[derive(Debug, Default)]
struct State {
    links: BTreeMap<String, StoredLink>,
    devices: BTreeMap<String, ConnectDeviceRow>,
}

impl State {
    fn is_trusted(&self, thumbprint: Option<&str>) -> bool {
        thumbprint.is_some_and(|thumbprint| self.devices.contains_key(thumbprint))
    }

    fn view(&self, link: &StoredLink) -> PairingLinkRow {
        PairingLinkRow {
            connect_approved: self.is_trusted(link.row.proof_key_thumbprint.as_deref()),
            ..link.row.clone()
        }
    }
}

fn is_active(row: &PairingLinkRow, now: EpochMillis) -> bool {
    row.revoked_at.is_none() && row.consumed_at.is_none() && row.expires_at > now
}

#[derive(Debug, Default)]
pub struct MemoryPairingRepository {
    state: Mutex<State>,
}

impl MemoryPairingRepository {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl PairingRepository for MemoryPairingRepository {
    async fn create_link(&self, input: CreatePairingLink) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().unwrap();
        if state.links.contains_key(&input.id)
            || state
                .links
                .values()
                .any(|link| link.row.credential == input.credential)
        {
            return Err(RepositoryError::new(
                "AuthPairingLinkRepository.create",
                "UNIQUE constraint failed: auth_pairing_links",
            ));
        }
        state.links.insert(
            input.id.clone(),
            StoredLink {
                row: PairingLinkRow {
                    id: input.id,
                    credential: input.credential,
                    method: input.method,
                    scopes: input.scopes,
                    subject: input.subject,
                    label: input.label,
                    proof_key_thumbprint: input.proof_key_thumbprint,
                    created_at: input.created_at,
                    expires_at: input.expires_at,
                    consumed_at: None,
                    revoked_at: None,
                    requires_connect_approval: input.requires_connect_approval,
                    connect_approved: false,
                    requested_client: None,
                },
                connect_denied: false,
            },
        );
        Ok(())
    }

    async fn consume_available(
        &self,
        input: ConsumePairingLink,
    ) -> Result<Option<PairingLinkRow>, RepositoryError> {
        let mut state = self.state.lock().unwrap();
        let Some(id) = state
            .links
            .values()
            .find(|link| link.row.credential == input.credential)
            .map(|link| link.row.id.clone())
        else {
            return Ok(None);
        };
        let row = &state.links[&id].row;
        let subject_allowed = !row.subject.starts_with(MCP_APPROVAL_SUBJECT_PREFIX)
            || input.allowed_subject.as_deref() == Some(row.subject.as_str());
        let key_matches = row.proof_key_thumbprint.is_none()
            || row.proof_key_thumbprint == input.proof_key_thumbprint;
        let approved =
            !row.requires_connect_approval || state.is_trusted(row.proof_key_thumbprint.as_deref());
        let requested_ok = input
            .requested_scopes
            .as_ref()
            .is_none_or(|requested| requested.iter().any(|scope| row.scopes.contains(scope)));
        let required_ok = input
            .required_scopes
            .as_ref()
            .is_none_or(|required| required.iter().all(|scope| row.scopes.contains(scope)));
        if !(is_active(row, input.now)
            && subject_allowed
            && key_matches
            && approved
            && requested_ok
            && required_ok)
        {
            return Ok(None);
        }
        state
            .links
            .get_mut(&id)
            .expect("link exists")
            .row
            .consumed_at = Some(input.now);
        Ok(Some(state.view(&state.links[&id])))
    }

    async fn get_by_credential(
        &self,
        credential: &str,
    ) -> Result<Option<PairingLinkRow>, RepositoryError> {
        let state = self.state.lock().unwrap();
        Ok(state
            .links
            .values()
            .find(|link| link.row.credential == credential)
            .map(|link| state.view(link)))
    }

    async fn get_active_by_id(
        &self,
        id: &str,
        now: EpochMillis,
    ) -> Result<Option<PairingLinkRow>, RepositoryError> {
        let state = self.state.lock().unwrap();
        Ok(state
            .links
            .get(id)
            .filter(|link| is_active(&link.row, now))
            .map(|link| state.view(link)))
    }

    async fn list_active(&self, now: EpochMillis) -> Result<Vec<PairingLinkRow>, RepositoryError> {
        let state = self.state.lock().unwrap();
        let mut rows: Vec<PairingLinkRow> = state
            .links
            .values()
            .filter(|link| is_active(&link.row, now))
            .map(|link| state.view(link))
            .collect();
        rows.sort_by(|left, right| (right.created_at, &right.id).cmp(&(left.created_at, &left.id)));
        Ok(rows)
    }

    async fn revoke_link(
        &self,
        id: &str,
        revoked_at: EpochMillis,
    ) -> Result<bool, RepositoryError> {
        let mut state = self.state.lock().unwrap();
        let Some(link) = state.links.get(id) else {
            return Ok(false);
        };
        let answered = link.row.requires_connect_approval
            && state.is_trusted(link.row.proof_key_thumbprint.as_deref());
        if link.row.revoked_at.is_some() || link.row.consumed_at.is_some() || answered {
            return Ok(false);
        }
        let link = state.links.get_mut(id).expect("link exists");
        link.row.revoked_at = Some(revoked_at);
        link.connect_denied = link.row.requires_connect_approval;
        Ok(true)
    }

    async fn find_pending_connect(
        &self,
        proof_key_thumbprint: &str,
        now: EpochMillis,
    ) -> Result<Option<PairingLinkRow>, RepositoryError> {
        let state = self.state.lock().unwrap();
        Ok(state
            .links
            .values()
            .filter(|link| {
                link.row.proof_key_thumbprint.as_deref() == Some(proof_key_thumbprint)
                    && link.row.requires_connect_approval
                    && (link.row.revoked_at.is_none() || link.connect_denied)
                    && link.row.consumed_at.is_none()
                    && link.row.expires_at > now
            })
            .max_by(|left, right| {
                (left.row.created_at, &left.row.id).cmp(&(right.row.created_at, &right.row.id))
            })
            .map(|link| state.view(link)))
    }

    async fn record_connect_request_client(
        &self,
        id: &str,
        client: AuthClientMetadata,
    ) -> Result<bool, RepositoryError> {
        let mut state = self.state.lock().unwrap();
        match state.links.get_mut(id) {
            Some(link)
                if link.row.requires_connect_approval && link.row.requested_client.is_none() =>
            {
                link.row.requested_client = Some(client);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn revoke_unspent_by_proof_key(
        &self,
        input: RevokeUnspentByProofKey,
    ) -> Result<Vec<String>, RepositoryError> {
        let mut state = self.state.lock().unwrap();
        let mut revoked = Vec::new();
        for link in state.links.values_mut() {
            if link.row.revoked_at.is_some() || link.row.consumed_at.is_some() {
                continue;
            }
            let matches = match &link.row.proof_key_thumbprint {
                Some(bound) => {
                    input
                        .proof_key_thumbprint
                        .as_ref()
                        .is_none_or(|only| only == bound)
                        && input.keep_proof_key_thumbprint.as_ref() != Some(bound)
                }
                None => input.include_unbound,
            };
            if matches {
                link.row.revoked_at = Some(input.revoked_at);
                revoked.push(link.row.id.clone());
            }
        }
        Ok(revoked)
    }

    async fn trust_device(
        &self,
        proof_key_thumbprint: &str,
        client: Option<AuthClientMetadata>,
        approved_at: EpochMillis,
    ) -> Result<(), RepositoryError> {
        let mut state = self.state.lock().unwrap();
        match state.devices.get_mut(proof_key_thumbprint) {
            Some(existing) => {
                if client.is_some() {
                    existing.client = client;
                }
            }
            None => {
                state.devices.insert(
                    proof_key_thumbprint.to_owned(),
                    ConnectDeviceRow {
                        proof_key_thumbprint: proof_key_thumbprint.to_owned(),
                        client,
                        approved_at,
                    },
                );
            }
        }
        Ok(())
    }

    async fn is_device_trusted(&self, proof_key_thumbprint: &str) -> Result<bool, RepositoryError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .devices
            .contains_key(proof_key_thumbprint))
    }

    async fn list_devices(&self) -> Result<Vec<ConnectDeviceRow>, RepositoryError> {
        let mut rows: Vec<ConnectDeviceRow> = self
            .state
            .lock()
            .unwrap()
            .devices
            .values()
            .cloned()
            .collect();
        rows.sort_by(|left, right| {
            right
                .approved_at
                .cmp(&left.approved_at)
                .then_with(|| left.proof_key_thumbprint.cmp(&right.proof_key_thumbprint))
        });
        Ok(rows)
    }

    async fn remove_device(&self, proof_key_thumbprint: &str) -> Result<bool, RepositoryError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .devices
            .remove(proof_key_thumbprint)
            .is_some())
    }

    async fn remove_devices_except(
        &self,
        keep_proof_key_thumbprint: Option<&str>,
    ) -> Result<usize, RepositoryError> {
        let mut state = self.state.lock().unwrap();
        let before = state.devices.len();
        state
            .devices
            .retain(|thumbprint, _| Some(thumbprint.as_str()) == keep_proof_key_thumbprint);
        Ok(before - state.devices.len())
    }
}
