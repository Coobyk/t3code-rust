use serde_json::Value;
use t3rs_contracts::{
    CheckpointId, ProviderDriverKind, ProviderSessionId, ProviderThreadId, ProviderTurnId, RunId,
    RuntimeRequestId, ThreadId,
};

use crate::cause::ErrorCause;

/// Only fixed reasons reach failure messages; detail can contain private configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAdapterFailureReason {
    PreviousTurnActive,
    AttachmentUnreadable,
}

impl ProviderAdapterFailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreviousTurnActive => "previous_turn_active",
            Self::AttachmentUnreadable => "attachment_unreadable",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "previous_turn_active" => Some(Self::PreviousTurnActive),
            "attachment_unreadable" => Some(Self::AttachmentUnreadable),
            _ => None,
        }
    }
}

/// Upstream `ProviderAdapterV2Error`.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ProviderAdapterError {
    #[error("Failed to read {driver} provider capabilities.")]
    Capabilities {
        driver: ProviderDriverKind,
        cause: Option<ErrorCause>,
    },
    #[error("Failed to open {driver} provider session {provider_session_id}.")]
    OpenSession {
        driver: ProviderDriverKind,
        provider_session_id: ProviderSessionId,
        requires_sign_in: bool,
        cause: Option<ErrorCause>,
    },
    #[error("Failed to close {driver} provider session {provider_session_id}.")]
    CloseSession {
        driver: ProviderDriverKind,
        provider_session_id: ProviderSessionId,
        cause: Option<ErrorCause>,
    },
    #[error("Failed to resume {driver} provider thread {provider_thread_id}.")]
    ResumeThread {
        driver: ProviderDriverKind,
        provider_session_id: ProviderSessionId,
        provider_thread_id: ProviderThreadId,
        cause: Option<ErrorCause>,
    },
    /// The native thread is live in another process that owns its writes. Starting a
    /// replacement would split the conversation, so callers must not fall back.
    #[error("{detail}")]
    ThreadInUse {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        detail: String,
        cause: ErrorCause,
    },
    #[error("This provider cannot resume without a new message. Send a message to continue.")]
    ResumeUnsupported {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
    },
    /// The user sent `/compact` to a driver whose session has no native compaction.
    #[error("This provider does not support /compact. Start a new thread to continue with a fresh context.")]
    CompactionUnsupported {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
    },
    #[error("Failed to ensure {driver} provider thread for app thread {thread_id}.")]
    EnsureThread {
        driver: ProviderDriverKind,
        thread_id: ThreadId,
        cause: Option<ErrorCause>,
    },
    #[error("Failed to read {driver} provider thread snapshot {provider_thread_id}.")]
    ReadThreadSnapshot {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        cause: Option<ErrorCause>,
    },
    #[error("Failed to roll back {driver} provider thread {provider_thread_id}.")]
    RollbackThread {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        checkpoint_id: Option<CheckpointId>,
        cause: Option<ErrorCause>,
    },
    #[error("Failed to fork {driver} provider thread {provider_thread_id}.")]
    ForkThread {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        cause: Option<ErrorCause>,
    },
    #[error("Failed to start run {run_id} on {driver} provider thread {provider_thread_id}.")]
    TurnStart {
        driver: ProviderDriverKind,
        thread_id: ThreadId,
        provider_thread_id: ProviderThreadId,
        run_id: RunId,
        cause: Option<ErrorCause>,
        /// The agent received no part of the turn, so context staged for it is still unsent.
        refused_before_prompt: bool,
    },
    #[error("{driver} provider thread {provider_thread_id} does not support active-run steering.")]
    SteerRunUnsupported {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
    },
    #[error("The {driver} provider declined to steer turn {provider_turn_id}.")]
    SteerDeclined {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
    },
    #[error("Failed to steer active run {provider_turn_id} on {driver} provider thread {provider_thread_id}.")]
    SteerRun {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
        cause: Option<ErrorCause>,
    },
    #[error("Failed to interrupt {driver} provider turn {provider_turn_id}.")]
    Interrupt {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
        cause: Option<ErrorCause>,
    },
    /// The provider did not confirm a stop in time; its processes may still be running.
    #[error("The {driver} provider did not confirm stopping turn {provider_turn_id} within {timeout_ms} ms.")]
    InterruptTimeout {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
        timeout_ms: u64,
    },
    #[error("Failed to respond to {driver} runtime request {request_id}.")]
    RuntimeRequestResponse {
        driver: ProviderDriverKind,
        request_id: RuntimeRequestId,
        cause: Option<ErrorCause>,
    },
    #[error("Failed while streaming {driver} provider session {provider_session_id} events.")]
    EventStream {
        driver: ProviderDriverKind,
        provider_session_id: ProviderSessionId,
        /// Set when T3 closed the session because this thread detached from it, not the provider.
        detached_thread_id: Option<ThreadId>,
        /// Set when T3 raised this itself; unset when the adapter reported its runtime failing.
        raised_by_t3: bool,
        cause: Option<ErrorCause>,
    },
    #[error("{driver} provider protocol error: {detail}.")]
    Protocol {
        driver: ProviderDriverKind,
        detail: String,
        reason: Option<ProviderAdapterFailureReason>,
        cause: Option<ErrorCause>,
        payload: Option<Value>,
    },
    #[error("No running {driver} session owns this thread.")]
    SessionStopped { driver: ProviderDriverKind },
}

impl ProviderAdapterError {
    /// The upstream `_tag`, which failure classification keys on.
    pub fn tag(&self) -> &'static str {
        match self {
            Self::Capabilities { .. } => "ProviderAdapterCapabilitiesError",
            Self::OpenSession { .. } => "ProviderAdapterOpenSessionError",
            Self::CloseSession { .. } => "ProviderAdapterCloseSessionError",
            Self::ResumeThread { .. } => "ProviderAdapterResumeThreadError",
            Self::ThreadInUse { .. } => "ProviderAdapterThreadInUseError",
            Self::ResumeUnsupported { .. } => "ProviderResumeUnsupportedError",
            Self::CompactionUnsupported { .. } => "ProviderCompactionUnsupportedError",
            Self::EnsureThread { .. } => "ProviderAdapterEnsureThreadError",
            Self::ReadThreadSnapshot { .. } => "ProviderAdapterReadThreadSnapshotError",
            Self::RollbackThread { .. } => "ProviderAdapterRollbackThreadError",
            Self::ForkThread { .. } => "ProviderAdapterForkThreadError",
            Self::TurnStart { .. } => "ProviderAdapterTurnStartError",
            Self::SteerRunUnsupported { .. } => "ProviderAdapterSteerRunUnsupportedError",
            Self::SteerDeclined { .. } => "ProviderAdapterSteerDeclinedError",
            Self::SteerRun { .. } => "ProviderAdapterSteerRunError",
            Self::Interrupt { .. } => "ProviderAdapterInterruptError",
            Self::InterruptTimeout { .. } => "ProviderAdapterInterruptTimeoutError",
            Self::RuntimeRequestResponse { .. } => "ProviderAdapterRuntimeRequestResponseError",
            Self::EventStream { .. } => "ProviderAdapterEventStreamError",
            Self::Protocol { .. } => "ProviderAdapterProtocolError",
            Self::SessionStopped { .. } => "ProviderAdapterSessionStoppedError",
        }
    }

    pub fn driver(&self) -> &ProviderDriverKind {
        match self {
            Self::Capabilities { driver, .. }
            | Self::OpenSession { driver, .. }
            | Self::CloseSession { driver, .. }
            | Self::ResumeThread { driver, .. }
            | Self::ThreadInUse { driver, .. }
            | Self::ResumeUnsupported { driver, .. }
            | Self::CompactionUnsupported { driver, .. }
            | Self::EnsureThread { driver, .. }
            | Self::ReadThreadSnapshot { driver, .. }
            | Self::RollbackThread { driver, .. }
            | Self::ForkThread { driver, .. }
            | Self::TurnStart { driver, .. }
            | Self::SteerRunUnsupported { driver, .. }
            | Self::SteerDeclined { driver, .. }
            | Self::SteerRun { driver, .. }
            | Self::Interrupt { driver, .. }
            | Self::InterruptTimeout { driver, .. }
            | Self::RuntimeRequestResponse { driver, .. }
            | Self::EventStream { driver, .. }
            | Self::Protocol { driver, .. }
            | Self::SessionStopped { driver } => driver,
        }
    }

    /// The wrapped cause, when this error carries one.
    pub fn cause(&self) -> Option<&ErrorCause> {
        match self {
            Self::ThreadInUse { cause, .. } => Some(cause),
            Self::Capabilities { cause, .. }
            | Self::OpenSession { cause, .. }
            | Self::CloseSession { cause, .. }
            | Self::ResumeThread { cause, .. }
            | Self::EnsureThread { cause, .. }
            | Self::ReadThreadSnapshot { cause, .. }
            | Self::RollbackThread { cause, .. }
            | Self::ForkThread { cause, .. }
            | Self::TurnStart { cause, .. }
            | Self::SteerRun { cause, .. }
            | Self::Interrupt { cause, .. }
            | Self::RuntimeRequestResponse { cause, .. }
            | Self::EventStream { cause, .. }
            | Self::Protocol { cause, .. } => cause.as_ref(),
            Self::ResumeUnsupported { .. }
            | Self::CompactionUnsupported { .. }
            | Self::SteerRunUnsupported { .. }
            | Self::SteerDeclined { .. }
            | Self::InterruptTimeout { .. }
            | Self::SessionStopped { .. } => None,
        }
    }

    /// True when any link of this error is a thread-in-use refusal. Callers must then
    /// never fall back to a fresh native thread.
    pub fn is_thread_in_use(&self) -> bool {
        matches!(self, Self::ThreadInUse { .. })
            || self
                .cause()
                .is_some_and(|cause| cause.has_tag("ProviderAdapterThreadInUseError"))
    }

    /// This error as a structural cause link, for wrapping and failure classification.
    pub fn to_cause(&self) -> ErrorCause {
        let mut link = ErrorCause::tagged(self.tag())
            .with_message(self.to_string())
            .with_field("driver", self.driver().as_str())
            .with_optional_cause(self.cause().cloned());
        if let Self::Protocol {
            reason: Some(reason),
            ..
        } = self
        {
            link = link.with_field("reason", reason.as_str());
        }
        if let Self::OpenSession {
            requires_sign_in: true,
            ..
        } = self
        {
            link = link.with_field("requiresSignIn", true);
        }
        link
    }
}

impl From<&ProviderAdapterError> for ErrorCause {
    fn from(error: &ProviderAdapterError) -> Self {
        error.to_cause()
    }
}

impl From<ProviderAdapterError> for ErrorCause {
    fn from(error: ProviderAdapterError) -> Self {
        error.to_cause()
    }
}

pub type AdapterResult<T> = Result<T, ProviderAdapterError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_match_upstream() {
        let driver = ProviderDriverKind::new("codex");
        assert_eq!(
            ProviderAdapterError::SessionStopped {
                driver: driver.clone()
            }
            .to_string(),
            "No running codex session owns this thread."
        );
        assert_eq!(
            ProviderAdapterError::InterruptTimeout {
                driver: driver.clone(),
                provider_thread_id: ProviderThreadId::new("pt"),
                provider_turn_id: ProviderTurnId::new("turn"),
                timeout_ms: 15_000,
            }
            .to_string(),
            "The codex provider did not confirm stopping turn turn within 15000 ms."
        );
        assert_eq!(
            ProviderAdapterError::Protocol {
                driver,
                detail: "bad frame".into(),
                reason: None,
                cause: None,
                payload: None,
            }
            .to_string(),
            "codex provider protocol error: bad frame."
        );
    }

    #[test]
    fn thread_in_use_is_found_through_wrappers() {
        let driver = ProviderDriverKind::new("claudeAgent");
        let in_use = ProviderAdapterError::ThreadInUse {
            driver: driver.clone(),
            provider_thread_id: ProviderThreadId::new("pt"),
            detail: "Open in another window.".into(),
            cause: ErrorCause::opaque("lock held"),
        };
        assert!(in_use.is_thread_in_use());
        let wrapped = ProviderAdapterError::ResumeThread {
            driver,
            provider_session_id: ProviderSessionId::new("s"),
            provider_thread_id: ProviderThreadId::new("pt"),
            cause: Some(in_use.to_cause()),
        };
        assert!(wrapped.is_thread_in_use());
        assert_eq!(
            wrapped.to_cause().tag(),
            Some("ProviderAdapterResumeThreadError")
        );
    }
}
