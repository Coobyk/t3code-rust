//! What a connection state reads as in the interface.

use super::model::{BlockedReason, ConnectionState, FailureReason, Phase};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentedPhase {
    Available,
    Offline,
    Connecting,
    Reconnecting,
    Connected,
    Error,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionPresentation {
    pub phase: PresentedPhase,
    pub error: Option<String>,
    pub trace_id: Option<String>,
    /// Reconnecting because the host has not approved this device yet; `error` is guidance.
    pub awaiting_approval: bool,
}

impl ConnectionPresentation {
    fn plain(phase: PresentedPhase) -> Self {
        Self {
            phase,
            error: None,
            trace_id: None,
            awaiting_approval: false,
        }
    }

    fn failed(phase: PresentedPhase, state: &ConnectionState) -> Self {
        Self {
            phase,
            error: state.last_failure.as_ref().map(|f| f.detail.clone()),
            trace_id: state.last_failure.as_ref().and_then(|f| f.trace_id.clone()),
            awaiting_approval: false,
        }
    }
}

pub fn present(state: &ConnectionState) -> ConnectionPresentation {
    if matches!(state.phase, Phase::Connecting | Phase::Backoff)
        && state
            .last_failure
            .as_ref()
            .is_some_and(|f| f.is_approval_pending())
    {
        return ConnectionPresentation {
            awaiting_approval: true,
            ..ConnectionPresentation::failed(PresentedPhase::Reconnecting, state)
        };
    }
    match state.phase {
        Phase::Available => ConnectionPresentation::plain(PresentedPhase::Available),
        Phase::Offline => ConnectionPresentation::plain(PresentedPhase::Offline),
        Phase::Connecting => {
            let first = state.attempt <= 1 && state.last_failure.is_none();
            ConnectionPresentation::failed(
                if first {
                    PresentedPhase::Connecting
                } else {
                    PresentedPhase::Reconnecting
                },
                state,
            )
        }
        Phase::Connected => ConnectionPresentation::plain(PresentedPhase::Connected),
        Phase::Backoff => ConnectionPresentation::failed(PresentedPhase::Reconnecting, state),
        Phase::Blocked => {
            let unsupported = state
                .last_failure
                .as_ref()
                .is_some_and(|f| f.reason == FailureReason::Blocked(BlockedReason::Unsupported));
            ConnectionPresentation::failed(
                if unsupported {
                    PresentedPhase::Unsupported
                } else {
                    PresentedPhase::Error
                },
                state,
            )
        }
    }
}

pub fn status_text(connection: &ConnectionPresentation) -> String {
    let error = connection.error.as_deref();
    match connection.phase {
        PresentedPhase::Available => "Available".into(),
        PresentedPhase::Offline => "Offline".into(),
        PresentedPhase::Connecting => "Connecting...".into(),
        PresentedPhase::Reconnecting if connection.awaiting_approval => error
            .map(str::to_owned)
            .unwrap_or_else(|| "Waiting for approval on the host".into()),
        PresentedPhase::Reconnecting => match error {
            Some(error) => format!("Failed to connect. Reconnecting... Reason: {error}"),
            None => "Reconnecting...".into(),
        },
        PresentedPhase::Connected => "Connected".into(),
        PresentedPhase::Unsupported => "Client not supported".into(),
        PresentedPhase::Error => match error {
            Some(error) => format!("Connection failed. Reason: {error}"),
            None => "Connection failed".into(),
        },
    }
}
