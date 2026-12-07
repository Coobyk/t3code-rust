use crate::auth::error::{AuthError, InvalidCredential};
use crate::auth::pairing::store::{BootstrapCredentialError, BootstrapCredentialInvalid};
use crate::auth::session::store::SessionError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpApprovalCodeFailure {
    UnknownOrUsed,
    InsufficientScope,
    NotAPairingCode,
}

impl McpApprovalCodeFailure {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownOrUsed => "unknown_or_used",
            Self::InsufficientScope => "insufficient_scope",
            Self::NotAPairingCode => "not_a_pairing_code",
        }
    }
}

type Cause = Box<dyn std::error::Error + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum EnvironmentAuthError {
    /// 401 with no credential presented.
    #[error("Authentication required.")]
    MissingCredential,
    /// 401. The diagnostic is for logs only.
    #[error("Invalid credential.")]
    InvalidCredential(InvalidCredential),
    #[error("The requested authentication scope was not granted.")]
    ScopeNotGranted,
    #[error("This T3 Connect device is waiting for approval.")]
    ConnectApprovalPending,
    #[error("The approval code was refused: {}.", .0.as_str())]
    McpApprovalCode(McpApprovalCodeFailure),
    #[error("The current session cannot revoke itself.")]
    ForbiddenOperation,
    /// A managed policy forbids clients on other devices.
    #[error("Remote clients are disabled by your organization, {0}.")]
    RemoteClientsRefused(&'static str),
    #[error("{operation}")]
    Internal {
        operation: &'static str,
        #[source]
        cause: Cause,
    },
}

impl EnvironmentAuthError {
    pub fn invalid(diagnostic: impl Into<String>) -> Self {
        Self::InvalidCredential(InvalidCredential {
            diagnostic: diagnostic.into(),
            dpop_failure_reason: None,
        })
    }

    pub(super) fn internal(operation: &'static str) -> impl FnOnce(Cause) -> Self {
        move |cause| Self::Internal { operation, cause }
    }

    /// Missing or refused credentials; everything a client can fix by signing in again.
    pub fn is_credential_error(&self) -> bool {
        matches!(self, Self::MissingCredential | Self::InvalidCredential(_))
    }

    pub fn diagnostic(&self) -> Option<&str> {
        match self {
            Self::InvalidCredential(invalid) => Some(&invalid.diagnostic),
            _ => None,
        }
    }

    pub(super) fn from_session(operation: &'static str) -> impl FnOnce(SessionError) -> Self {
        move |error| match error {
            SessionError::Invalid(invalid) => Self::invalid(invalid.to_string()),
            SessionError::Auth(auth) => Self::from_auth(operation)(*auth),
            other => Self::Internal {
                operation,
                cause: Box::new(other),
            },
        }
    }

    pub(super) fn from_auth(operation: &'static str) -> impl FnOnce(AuthError) -> Self {
        move |error| match error {
            AuthError::InvalidCredential(invalid) => Self::InvalidCredential(invalid),
            other => Self::Internal {
                operation,
                cause: Box::new(other),
            },
        }
    }

    /// Maps everything but a pending Connect approval, which the caller records first.
    pub(super) fn from_bootstrap(
        operation: &'static str,
    ) -> impl FnOnce(BootstrapCredentialError) -> Self {
        move |error| match error {
            BootstrapCredentialError::ScopeNotGranted => Self::ScopeNotGranted,
            BootstrapCredentialError::Invalid(
                BootstrapCredentialInvalid::ConnectApprovalPending { .. },
            ) => Self::ConnectApprovalPending,
            BootstrapCredentialError::Invalid(invalid) => Self::invalid(invalid.to_string()),
            other => Self::Internal {
                operation,
                cause: Box::new(other),
            },
        }
    }
}
