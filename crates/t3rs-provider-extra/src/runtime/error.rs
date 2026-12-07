//! Adapter errors, mirroring the upstream `ProviderAdapterV2Error` union.

use std::sync::Arc;

use t3rs_contracts::{
    CheckpointId, ProviderDriverKind, ProviderSessionId, ProviderThreadId, ProviderTurnId, RunId,
    RuntimeRequestId, ThreadId,
};

use super::failure::provider_process_exit_guidance;

/// Why a protocol step was refused, when T3 itself knows the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAdapterFailureReason {
    PreviousTurnActive,
    AttachmentUnreadable,
}

impl ProviderAdapterFailureReason {
    fn text(self) -> &'static str {
        match self {
            Self::PreviousTurnActive => "the previous turn is still running",
            Self::AttachmentUnreadable => "an attachment could not be read",
        }
    }
}

/// Underlying reason carried by an adapter error.
///
/// `Known` is text T3 wrote itself and may be shown; everything else can
/// quote provider output and stays in logs.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Cause {
    #[error(transparent)]
    Adapter(Arc<ProviderAdapterError>),
    /// A domain error whose message T3 authored.
    #[error("{0}")]
    Known(String),
    #[error("provider process exited")]
    ProcessExited {
        code: Option<i32>,
        signal: Option<String>,
        stderr: Option<String>,
    },
    /// The provider asked the user to sign in (ACP reserves -32000 for this).
    #[error("provider requires sign in")]
    AuthRequired,
    #[error("history delivery to the provider could not be confirmed")]
    HandoffDeliveryUncertain,
    #[error("timed out after {0} ms")]
    Timeout(u64),
    #[error("{0}")]
    Io(String),
    /// Unvetted provider or transport text. Never shown to a client.
    #[error("{0}")]
    Opaque(String),
}

impl Cause {
    pub fn opaque(value: impl std::fmt::Display) -> Self {
        Self::Opaque(value.to_string())
    }

    pub fn known(value: impl Into<String>) -> Self {
        Self::Known(value.into())
    }
}

impl From<ProviderAdapterError> for Cause {
    fn from(error: ProviderAdapterError) -> Self {
        Self::Adapter(Arc::new(error))
    }
}

impl From<std::io::Error> for Cause {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ProviderAdapterError {
    #[error("Failed to read {driver} provider capabilities.")]
    Capabilities {
        driver: ProviderDriverKind,
        cause: Option<Cause>,
    },
    #[error("Failed to open {driver} provider session {provider_session_id}.")]
    OpenSession {
        driver: ProviderDriverKind,
        provider_session_id: ProviderSessionId,
        requires_sign_in: bool,
        cause: Option<Cause>,
    },
    #[error("Failed to close {driver} provider session {provider_session_id}.")]
    CloseSession {
        driver: ProviderDriverKind,
        provider_session_id: ProviderSessionId,
        cause: Option<Cause>,
    },
    #[error("Failed to resume {driver} provider thread {provider_thread_id}.")]
    ResumeThread {
        driver: ProviderDriverKind,
        provider_session_id: ProviderSessionId,
        provider_thread_id: ProviderThreadId,
        cause: Option<Cause>,
    },
    /// Another process owns the native thread. Callers must never fall back to a fresh thread.
    #[error("{detail}")]
    ThreadInUse {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        detail: String,
    },
    #[error("This provider cannot resume without a new message. Send a message to continue.")]
    ResumeUnsupported {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
    },
    #[error("This provider does not support /compact. Start a new thread to continue with a fresh context.")]
    CompactionUnsupported {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
    },
    #[error("Failed to ensure {driver} provider thread for app thread {thread_id}.")]
    EnsureThread {
        driver: ProviderDriverKind,
        thread_id: ThreadId,
        cause: Option<Cause>,
    },
    #[error("Failed to read {driver} provider thread snapshot {provider_thread_id}.")]
    ReadThreadSnapshot {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        cause: Option<Cause>,
    },
    #[error("Failed to roll back {driver} provider thread {provider_thread_id}.")]
    RollbackThread {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        checkpoint_id: Option<CheckpointId>,
        cause: Option<Cause>,
    },
    #[error("Failed to fork {driver} provider thread {provider_thread_id}.")]
    ForkThread {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        cause: Option<Cause>,
    },
    #[error("Failed to start run {run_id} on {driver} provider thread {provider_thread_id}.")]
    TurnStart {
        driver: ProviderDriverKind,
        thread_id: ThreadId,
        provider_thread_id: ProviderThreadId,
        run_id: RunId,
        /// The provider refused before it could have seen the prompt, so a resend is safe.
        refused_before_prompt: bool,
        cause: Option<Cause>,
    },
    #[error("{driver} provider thread {provider_thread_id} does not support active-run steering.")]
    SteerRunUnsupported {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
    },
    #[error("{driver} declined to steer turn {provider_turn_id}.")]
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
        cause: Option<Cause>,
    },
    #[error("Failed to interrupt {driver} provider turn {provider_turn_id}.")]
    Interrupt {
        driver: ProviderDriverKind,
        provider_thread_id: ProviderThreadId,
        provider_turn_id: ProviderTurnId,
        cause: Option<Cause>,
    },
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
        cause: Option<Cause>,
    },
    #[error("Failed while streaming {driver} provider session {provider_session_id} events.")]
    EventStream {
        driver: ProviderDriverKind,
        provider_session_id: ProviderSessionId,
        detached_thread_id: Option<ThreadId>,
        raised_by_t3: bool,
        cause: Option<Cause>,
    },
    #[error("{driver} provider protocol error: {detail}.")]
    Protocol {
        driver: ProviderDriverKind,
        detail: String,
        reason: Option<ProviderAdapterFailureReason>,
        cause: Option<Cause>,
    },
    #[error("No running {driver} session owns this thread.")]
    SessionStopped { driver: ProviderDriverKind },
}

/// Curated text found on a cause chain.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CuratedMessages {
    /// Message of a domain error T3 raised itself.
    pub known: Option<String>,
    /// Generic message of the innermost provider wrapper seen.
    pub category: Option<String>,
}

struct Category {
    summary: &'static str,
    guidance: &'static str,
}

impl ProviderAdapterError {
    pub fn protocol(driver: &ProviderDriverKind, detail: impl Into<String>) -> Self {
        Self::Protocol {
            driver: driver.clone(),
            detail: detail.into(),
            reason: None,
            cause: None,
        }
    }

    pub fn cause(&self) -> Option<&Cause> {
        match self {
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
            _ => None,
        }
    }

    fn category(&self) -> Option<Category> {
        match self {
            Self::TurnStart { .. } => Some(Category {
                summary: "The provider could not start this turn",
                guidance:
                    "Retry the turn; if it keeps failing, check the provider setup and server logs.",
            }),
            Self::EventStream { .. } => Some(Category {
                summary: "The provider event stream closed unexpectedly",
                guidance:
                    "Retry the turn; if it keeps failing, check the provider and server logs.",
            }),
            Self::OpenSession { .. } => Some(Category {
                summary: "The provider session could not be opened",
                guidance:
                    "Check that the provider is installed and signed in, then retry the turn.",
            }),
            Self::ResumeThread { .. } => Some(Category {
                summary: "The provider conversation could not be resumed",
                guidance:
                    "Retry the turn; if it keeps failing, check the provider and server logs.",
            }),
            _ => None,
        }
    }

    /// Walks the cause chain (at most 16 links) for text that is safe to show.
    pub fn curated_messages(&self) -> CuratedMessages {
        let mut category: Option<Category> = None;
        let mut reason: Option<&'static str> = None;
        let category_message = |category: &Option<Category>, reason: Option<&str>| {
            category.as_ref().map(|c| match reason {
                Some(reason) => format!("{}: {}. {}", c.summary, reason, c.guidance),
                None => format!("{}. {}", c.summary, c.guidance),
            })
        };
        let mut owned: Option<Arc<ProviderAdapterError>> = None;
        for _ in 0..16 {
            let current: &ProviderAdapterError = owned.as_deref().unwrap_or(self);
            match current {
                Self::ThreadInUse { .. } | Self::CompactionUnsupported { .. } => {
                    return CuratedMessages {
                        known: Some(current.to_string()),
                        category: category_message(&category, reason),
                    };
                }
                Self::Protocol {
                    reason: Some(typed),
                    ..
                } if category.is_some() => {
                    reason.get_or_insert(typed.text());
                }
                _ => {}
            }
            if let Some(next) = current.category() {
                category = Some(next);
                reason = None;
            }
            let known = match current.cause() {
                Some(Cause::Adapter(inner)) => {
                    let next = Arc::clone(inner);
                    owned = Some(next);
                    continue;
                }
                Some(Cause::Known(message)) => Some(message.clone()),
                Some(Cause::ProcessExited {
                    code,
                    signal,
                    stderr,
                }) => {
                    let status = match (signal, code) {
                        (Some(signal), _) if is_signal_name(signal) => {
                            format!(" after signal {signal}")
                        }
                        (_, Some(code)) => format!(" with code {code}"),
                        _ => String::new(),
                    };
                    let exit = format!("provider process exited{status}");
                    let stage = match &category {
                        Some(c) => format!("{}: the {exit}", c.summary),
                        None => format!("The {exit}"),
                    };
                    Some(format!(
                        "{stage}. {}",
                        provider_process_exit_guidance(stderr.as_deref())
                    ))
                }
                Some(Cause::AuthRequired) => Some(
                    "The provider needs you to sign in. Sign in from its provider settings or with its own CLI or app, then retry the turn."
                        .to_owned(),
                ),
                Some(Cause::HandoffDeliveryUncertain) => Some(
                    "T3 could not confirm whether conversation history reached the provider. Retry the turn to recover the session."
                        .to_owned(),
                ),
                _ => None,
            };
            return CuratedMessages {
                known,
                category: category_message(&category, reason),
            };
        }
        CuratedMessages {
            known: None,
            category: category_message(&category, reason),
        }
    }

    /// The curated message of a domain error in this failure's cause chain, if any.
    pub fn known_failure_message(&self) -> Option<String> {
        self.curated_messages().known
    }
}

fn is_signal_name(signal: &str) -> bool {
    signal.strip_prefix("SIG").is_some_and(|rest| {
        (1..=16).contains(&rest.len())
            && rest
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn driver() -> ProviderDriverKind {
        ProviderDriverKind::new("pi")
    }

    #[test]
    fn category_and_typed_reason_combine() {
        let error = ProviderAdapterError::TurnStart {
            driver: driver(),
            thread_id: ThreadId::new("t"),
            provider_thread_id: ProviderThreadId::new("pt"),
            run_id: RunId::new("r"),
            refused_before_prompt: true,
            cause: Some(
                ProviderAdapterError::Protocol {
                    driver: driver(),
                    detail: "raw provider text".into(),
                    reason: Some(ProviderAdapterFailureReason::PreviousTurnActive),
                    cause: None,
                }
                .into(),
            ),
        };
        let curated = error.curated_messages();
        assert_eq!(curated.known, None);
        assert_eq!(
            curated.category.as_deref(),
            Some("The provider could not start this turn: the previous turn is still running. Retry the turn; if it keeps failing, check the provider setup and server logs.")
        );
    }

    #[test]
    fn process_exit_reports_only_structured_status() {
        let error = ProviderAdapterError::OpenSession {
            driver: driver(),
            provider_session_id: ProviderSessionId::new("s"),
            requires_sign_in: false,
            cause: Some(Cause::ProcessExited {
                code: Some(1),
                signal: None,
                stderr: Some("secret EPERM text".into()),
            }),
        };
        let known = error.known_failure_message().unwrap();
        assert!(known.starts_with(
            "The provider session could not be opened: the provider process exited with code 1. It was denied access"
        ));
        assert!(!known.contains("secret"));
    }

    #[test]
    fn opaque_causes_never_surface() {
        let error = ProviderAdapterError::EventStream {
            driver: driver(),
            provider_session_id: ProviderSessionId::new("s"),
            detached_thread_id: None,
            raised_by_t3: false,
            cause: Some(Cause::opaque("token=abc")),
        };
        let curated = error.curated_messages();
        assert_eq!(curated.known, None);
        assert!(curated
            .category
            .unwrap()
            .starts_with("The provider event stream closed"));
    }
}
