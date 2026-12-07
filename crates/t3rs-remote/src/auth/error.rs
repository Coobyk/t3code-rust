//! Errors shared by the auth services.

use t3rs_contracts::DpopFailureReason;

use super::secret_store::SecretStoreError;

/// A failure inside a repository (the SQLite layer in `t3rs-store`, or a fake).
#[derive(Debug, Clone, thiserror::Error)]
#[error("{operation}: {message}")]
pub struct RepositoryError {
    pub operation: String,
    pub message: String,
}

impl RepositoryError {
    pub fn new(operation: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            operation: operation.into(),
            message: message.into(),
        }
    }
}

/// The credential was understood and refused. Maps to HTTP 401.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidCredential {
    /// Internal detail for logs; never sent to the client.
    pub diagnostic: String,
    pub dpop_failure_reason: Option<DpopFailureReason>,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("Invalid credential.")]
    InvalidCredential(InvalidCredential),
    #[error("{0}")]
    Repository(#[from] RepositoryError),
    #[error("{0}")]
    Secret(#[from] SecretStoreError),
    #[error("{0}")]
    Internal(String),
}

impl AuthError {
    pub fn invalid(diagnostic: impl Into<String>) -> Self {
        Self::InvalidCredential(InvalidCredential {
            diagnostic: diagnostic.into(),
            dpop_failure_reason: None,
        })
    }

    pub fn invalid_dpop(diagnostic: impl Into<String>, reason: DpopFailureReason) -> Self {
        Self::InvalidCredential(InvalidCredential {
            diagnostic: diagnostic.into(),
            dpop_failure_reason: Some(reason),
        })
    }

    pub fn is_invalid_credential(&self) -> bool {
        matches!(self, Self::InvalidCredential(_))
    }

    pub fn diagnostic(&self) -> Option<&str> {
        match self {
            Self::InvalidCredential(invalid) => Some(&invalid.diagnostic),
            _ => None,
        }
    }

    pub fn dpop_failure_reason(&self) -> Option<&DpopFailureReason> {
        match self {
            Self::InvalidCredential(invalid) => invalid.dpop_failure_reason.as_ref(),
            _ => None,
        }
    }
}
