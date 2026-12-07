//! Connection vocabulary shared by the supervisor and the views.

use serde::{Deserialize, Serialize};

/// What the operating system says about the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkStatus {
    #[default]
    Unknown,
    Offline,
    Online,
}

/// How an environment is reached. Only saved targets believe an OS offline report:
/// the primary (loopback) server stays reachable without a network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetKind {
    Primary,
    Bearer,
    Relay,
    Ssh,
}

impl TargetKind {
    pub fn trusts_offline_report(self) -> bool {
        !matches!(self, TargetKind::Primary)
    }
}

/// A failure the supervisor retries on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransientReason {
    Network,
    Timeout,
    Transport,
    EndpointUnavailable,
    RelayUnavailable,
    RemoteUnavailable,
    SessionPending,
    ApprovalPending,
}

/// A failure that needs the user (or new credentials) before another attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BlockedReason {
    Authentication,
    Configuration,
    Permission,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureReason {
    Transient(TransientReason),
    Blocked(BlockedReason),
}

/// Why an attempt or a live session ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionFailure {
    pub reason: FailureReason,
    pub detail: String,
    pub trace_id: Option<String>,
    /// The code this device shows while the host decides whether to trust it.
    pub verification_code: Option<String>,
}

impl ConnectionFailure {
    pub fn transient(reason: TransientReason, detail: impl Into<String>) -> Self {
        Self {
            reason: FailureReason::Transient(reason),
            detail: detail.into(),
            trace_id: None,
            verification_code: None,
        }
    }

    pub fn blocked(reason: BlockedReason, detail: impl Into<String>) -> Self {
        Self {
            reason: FailureReason::Blocked(reason),
            detail: detail.into(),
            trace_id: None,
            verification_code: None,
        }
    }

    pub fn is_approval_pending(&self) -> bool {
        self.reason == FailureReason::Transient(TransientReason::ApprovalPending)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Available,
    Offline,
    Connecting,
    Backoff,
    Connected,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptStage {
    Preparing,
    Opening,
    Synchronizing,
}

/// The supervisor's published state. Views read this and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionState {
    pub desired: bool,
    pub network: NetworkStatus,
    pub phase: Phase,
    pub stage: Option<AttemptStage>,
    pub attempt: u32,
    pub generation: u64,
    pub last_failure: Option<ConnectionFailure>,
    /// Milliseconds on the supervisor's clock.
    pub retry_at: Option<u64>,
    /// Returns from the background after which the live socket answered its probe.
    pub confirmed_resumes: u32,
}

impl Default for ConnectionState {
    fn default() -> Self {
        Self {
            desired: false,
            network: NetworkStatus::Unknown,
            phase: Phase::Available,
            stage: None,
            attempt: 0,
            generation: 0,
            last_failure: None,
            retry_at: None,
            confirmed_resumes: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionPhase {
    Disconnected,
    Synchronizing,
    Ready,
}

pub fn projection_phase(state: &ConnectionState) -> ProjectionPhase {
    match state.phase {
        Phase::Connecting => ProjectionPhase::Synchronizing,
        Phase::Connected => ProjectionPhase::Ready,
        Phase::Available | Phase::Offline | Phase::Backoff | Phase::Blocked => {
            ProjectionPhase::Disconnected
        }
    }
}
