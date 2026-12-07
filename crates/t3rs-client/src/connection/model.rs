//! Connection targets, failures and the supervisor's published state.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use t3rs_contracts::{EnvironmentId, ExecutionEnvironmentDescriptor};

/// Where a saved environment is reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum ConnectionTarget {
    /// The environment that served this client or runs beside it on loopback.
    #[serde(rename = "PrimaryConnectionTarget", rename_all = "camelCase")]
    Primary {
        environment_id: EnvironmentId,
        label: String,
        http_base_url: String,
        ws_base_url: String,
    },
    #[serde(rename = "BearerConnectionTarget", rename_all = "camelCase")]
    Bearer {
        environment_id: EnvironmentId,
        label: String,
        connection_id: String,
    },
    #[serde(rename = "RelayConnectionTarget", rename_all = "camelCase")]
    Relay {
        environment_id: EnvironmentId,
        label: String,
    },
    #[serde(rename = "SshConnectionTarget", rename_all = "camelCase")]
    Ssh {
        environment_id: EnvironmentId,
        label: String,
        connection_id: String,
    },
}

impl ConnectionTarget {
    pub fn environment_id(&self) -> &EnvironmentId {
        match self {
            Self::Primary { environment_id, .. }
            | Self::Bearer { environment_id, .. }
            | Self::Relay { environment_id, .. }
            | Self::Ssh { environment_id, .. } => environment_id,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Primary { label, .. }
            | Self::Bearer { label, .. }
            | Self::Relay { label, .. }
            | Self::Ssh { label, .. } => label,
        }
    }

    pub fn with_label(&self, next: &str) -> Self {
        let mut target = self.clone();
        match &mut target {
            Self::Primary { label, .. }
            | Self::Bearer { label, .. }
            | Self::Relay { label, .. }
            | Self::Ssh { label, .. } => *label = next.to_string(),
        }
        target
    }

    pub fn is_primary(&self) -> bool {
        matches!(self, Self::Primary { .. })
    }

    pub fn is_relay(&self) -> bool {
        matches!(self, Self::Relay { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkStatus {
    Unknown,
    Offline,
    Online,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConnectionTransientReason {
    Network,
    Timeout,
    Transport,
    EndpointUnavailable,
    RelayUnavailable,
    RemoteUnavailable,
    SessionPending,
    ApprovalPending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConnectionBlockedReason {
    Authentication,
    Configuration,
    Permission,
    Unsupported,
}

/// The hop of the path that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionHop {
    Device,
    Relay,
    Tunnel,
    Server,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionVia {
    Relay,
    Direct,
}

/// Why one connection attempt failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectionAttemptError {
    /// Retried by the supervisor with backoff.
    #[error("{detail}")]
    Transient {
        reason: ConnectionTransientReason,
        detail: String,
        hop: Option<ConnectionHop>,
        via: Option<ConnectionVia>,
    },
    /// Waits for an explicit signal; retrying alone cannot fix it.
    #[error("{detail}")]
    Blocked {
        reason: ConnectionBlockedReason,
        detail: String,
        hop: Option<ConnectionHop>,
        via: Option<ConnectionVia>,
        /// Machine-readable cause such as `clock_skew`.
        failure_cause: Option<String>,
    },
}

impl ConnectionAttemptError {
    pub fn transient(reason: ConnectionTransientReason, detail: impl Into<String>) -> Self {
        Self::Transient {
            reason,
            detail: detail.into(),
            hop: None,
            via: None,
        }
    }

    pub fn blocked(reason: ConnectionBlockedReason, detail: impl Into<String>) -> Self {
        Self::Blocked {
            reason,
            detail: detail.into(),
            hop: None,
            via: None,
            failure_cause: None,
        }
    }

    pub fn at(mut self, at: ConnectionHop, route: Option<ConnectionVia>) -> Self {
        match &mut self {
            Self::Transient { hop, via, .. } | Self::Blocked { hop, via, .. } => {
                *hop = Some(at);
                *via = route;
            }
        }
        self
    }

    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked { .. })
    }

    pub fn detail(&self) -> &str {
        match self {
            Self::Transient { detail, .. } | Self::Blocked { detail, .. } => detail,
        }
    }

    pub fn hop(&self) -> Option<ConnectionHop> {
        match self {
            Self::Transient { hop, .. } | Self::Blocked { hop, .. } => *hop,
        }
    }

    pub fn transient_reason(&self) -> Option<ConnectionTransientReason> {
        match self {
            Self::Transient { reason, .. } => Some(*reason),
            Self::Blocked { .. } => None,
        }
    }

    pub fn blocked_reason(&self) -> Option<ConnectionBlockedReason> {
        match self {
            Self::Blocked { reason, .. } => Some(*reason),
            Self::Transient { .. } => None,
        }
    }

    /// The host itself answered and refused this device's credential, which pairing again fixes.
    pub fn is_host_credential_refusal(&self) -> bool {
        matches!(
            self,
            Self::Blocked {
                reason: ConnectionBlockedReason::Authentication | ConnectionBlockedReason::Permission,
                hop: Some(ConnectionHop::Server),
                failure_cause,
                ..
            } if failure_cause.as_deref() != Some("clock_skew")
        )
    }
}

pub fn profile_missing_error(connection_id: &str) -> ConnectionAttemptError {
    ConnectionAttemptError::blocked(
        ConnectionBlockedReason::Configuration,
        format!("Connection profile {connection_id} is unavailable."),
    )
    .at(ConnectionHop::Device, None)
}

pub fn credential_missing_error(connection_id: &str) -> ConnectionAttemptError {
    ConnectionAttemptError::blocked(
        ConnectionBlockedReason::Authentication,
        format!("Connection credential {connection_id} is unavailable."),
    )
    .at(ConnectionHop::Device, None)
}

pub fn environment_mismatch_error(
    expected: &EnvironmentId,
    actual: &EnvironmentId,
) -> ConnectionAttemptError {
    ConnectionAttemptError::blocked(
        ConnectionBlockedReason::Configuration,
        format!(
            "This address now runs a different T3 Code install ({actual}, not {expected}). Remove this connection and add it again."
        ),
    )
}

/// An authorized route, ready for its websocket to open.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedConnection {
    pub environment_id: EnvironmentId,
    pub label: String,
    pub http_base_url: String,
    pub socket_url: String,
    pub socket_headers: BTreeMap<String, String>,
    pub target: ConnectionTarget,
    pub descriptor: Option<Arc<ExecutionEnvironmentDescriptor>>,
}

impl PreparedConnection {
    pub fn via(&self) -> ConnectionVia {
        if self.target.is_relay() {
            ConnectionVia::Relay
        } else {
            ConnectionVia::Direct
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SupervisorPhase {
    Available,
    Offline,
    Connecting,
    Backoff,
    Connected,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectionAttemptStage {
    Preparing,
    Opening,
    Synchronizing,
}

/// What the supervisor publishes about one environment's connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupervisorConnectionState {
    pub desired: bool,
    pub network: NetworkStatus,
    pub phase: SupervisorPhase,
    pub stage: Option<ConnectionAttemptStage>,
    pub attempt: u32,
    /// Advances each time a session goes live.
    pub generation: u64,
    pub last_failure: Option<ConnectionAttemptError>,
    /// Wall-clock milliseconds of the next retry while backing off.
    pub retry_at: Option<u64>,
    pub refused_route_ids: Arc<[String]>,
    /// Mobile resumes whose probe the live socket answered.
    pub confirmed_resumes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnectionProjectionPhase {
    Disconnected,
    Synchronizing,
    Ready,
}

impl SupervisorConnectionState {
    /// The coarse phase consumers render: only a live session is ready.
    pub fn projection_phase(&self) -> ConnectionProjectionPhase {
        match self.phase {
            SupervisorPhase::Connected => ConnectionProjectionPhase::Ready,
            SupervisorPhase::Connecting => ConnectionProjectionPhase::Synchronizing,
            _ => ConnectionProjectionPhase::Disconnected,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_use_upstream_tags() {
        let target = ConnectionTarget::Bearer {
            environment_id: EnvironmentId::new("env"),
            label: "Box".into(),
            connection_id: "c1".into(),
        };
        let json = serde_json::to_value(&target).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "_tag": "BearerConnectionTarget",
                "environmentId": "env",
                "label": "Box",
                "connectionId": "c1"
            })
        );
        assert_eq!(
            serde_json::from_value::<ConnectionTarget>(json).unwrap(),
            target
        );
        assert_eq!(
            serde_json::to_value(ConnectionTransientReason::EndpointUnavailable).unwrap(),
            "endpoint-unavailable"
        );
    }

    #[test]
    fn credential_refusal_needs_the_server_hop() {
        let refused =
            ConnectionAttemptError::blocked(ConnectionBlockedReason::Authentication, "no")
                .at(ConnectionHop::Server, None);
        assert!(refused.is_host_credential_refusal());
        let relay = ConnectionAttemptError::blocked(ConnectionBlockedReason::Authentication, "no")
            .at(ConnectionHop::Relay, None);
        assert!(!relay.is_host_credential_refusal());
        let skew = ConnectionAttemptError::Blocked {
            reason: ConnectionBlockedReason::Authentication,
            detail: "no".into(),
            hop: Some(ConnectionHop::Server),
            via: None,
            failure_cause: Some("clock_skew".into()),
        };
        assert!(!skew.is_host_credential_refusal());
    }
}
