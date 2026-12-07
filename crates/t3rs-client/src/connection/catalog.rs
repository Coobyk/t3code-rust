//! Saved connection profiles, credentials and catalog entries.

use serde::{Deserialize, Serialize};
use t3rs_contracts::EnvironmentId;

use super::model::ConnectionTarget;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshTarget {
    pub alias: String,
    pub hostname: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BearerConnectionProfile {
    pub connection_id: String,
    pub environment_id: EnvironmentId,
    pub label: String,
    pub http_base_url: String,
    pub ws_base_url: String,
    /// Reported by the server over another route rather than paired.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub learned: bool,
    /// Authorized through T3 Connect instead of a paired token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<ProfileAuthorization>,
    /// Set on a learned route the server found on its Tailscale interface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<ProfileNetwork>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileAuthorization {
    #[serde(rename = "t3-connect")]
    T3Connect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProfileNetwork {
    #[serde(rename = "tailscale")]
    Tailscale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshConnectionProfile {
    pub connection_id: String,
    pub environment_id: EnvironmentId,
    pub label: String,
    pub target: SshTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum ConnectionProfile {
    #[serde(rename = "BearerConnectionProfile")]
    Bearer(BearerConnectionProfile),
    #[serde(rename = "SshConnectionProfile")]
    Ssh(SshConnectionProfile),
}

impl ConnectionProfile {
    pub fn as_bearer(&self) -> Option<&BearerConnectionProfile> {
        match self {
            Self::Bearer(profile) => Some(profile),
            Self::Ssh(_) => None,
        }
    }
}

/// One way to reach an environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionRoute {
    pub target: ConnectionTarget,
    pub profile: Option<ConnectionProfile>,
}

/// A saved environment: its first route plus alternates in saved order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionCatalogEntry {
    pub target: ConnectionTarget,
    pub profile: Option<ConnectionProfile>,
    pub alternate_routes: Vec<ConnectionRoute>,
    pub enabled: bool,
    pub pinned: bool,
    pub unsupported_reason: Option<String>,
    pub server_update_required: bool,
}

impl ConnectionCatalogEntry {
    pub fn new(target: ConnectionTarget, profile: Option<ConnectionProfile>) -> Self {
        Self {
            target,
            profile,
            alternate_routes: Vec::new(),
            enabled: true,
            pinned: false,
            unsupported_reason: None,
            server_update_required: false,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum ConnectionCredential {
    #[serde(rename = "BearerConnectionCredential")]
    Bearer { token: String },
    /// A token bound to this device's DPoP key, which the host renews while the device uses it.
    #[serde(rename = "DpopConnectionCredential", rename_all = "camelCase")]
    Dpop {
        access_token: String,
        expires_at_epoch_ms: u64,
    },
}

// Tokens never reach logs.
impl std::fmt::Debug for ConnectionCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer { .. } => f.write_str("Bearer(<redacted>)"),
            Self::Dpop {
                expires_at_epoch_ms,
                ..
            } => write!(f, "Dpop(<redacted>, expires {expires_at_epoch_ms})"),
        }
    }
}

/// Stores credentials by connection id. Implementations keep them out of plain files.
#[async_trait::async_trait]
pub trait ConnectionCredentialStore: Send + Sync {
    async fn get(&self, connection_id: &str) -> Option<ConnectionCredential>;
    async fn set(&self, connection_id: &str, credential: ConnectionCredential);
    async fn remove(&self, connection_id: &str);
}

/// Process-local store for tests and platforms without a keychain.
#[derive(Default)]
pub struct InMemoryCredentialStore {
    entries: std::sync::Mutex<std::collections::HashMap<String, ConnectionCredential>>,
}

#[async_trait::async_trait]
impl ConnectionCredentialStore for InMemoryCredentialStore {
    async fn get(&self, connection_id: &str) -> Option<ConnectionCredential> {
        self.entries.lock().unwrap().get(connection_id).cloned()
    }

    async fn set(&self, connection_id: &str, credential: ConnectionCredential) {
        self.entries
            .lock()
            .unwrap()
            .insert(connection_id.to_string(), credential);
    }

    async fn remove(&self, connection_id: &str) {
        self.entries.lock().unwrap().remove(connection_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_debug_redacts_tokens() {
        let credential = ConnectionCredential::Bearer {
            token: "secret-token".into(),
        };
        assert!(!format!("{credential:?}").contains("secret-token"));
    }

    #[tokio::test]
    async fn in_memory_store_round_trips() {
        let store = InMemoryCredentialStore::default();
        assert!(store.get("a").await.is_none());
        store
            .set("a", ConnectionCredential::Bearer { token: "t".into() })
            .await;
        assert!(store.get("a").await.is_some());
        store.remove("a").await;
        assert!(store.get("a").await.is_none());
    }
}
