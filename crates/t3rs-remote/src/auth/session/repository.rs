//! Persistence contract for auth sessions, and an in-memory implementation.
//!
//! `t3rs-store` implements this over the `auth_sessions` table; every method documents the
//! predicate its statement must apply, because revocation and renewal race each other.

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use t3rs_contracts::{
    AuthClientMetadata, AuthEnvironmentScope, AuthSessionId, ServerAuthSessionMethod,
};

use crate::auth::error::RepositoryError;
use crate::time::EpochMillis;

#[derive(Debug, Clone, PartialEq)]
pub struct AuthSessionRow {
    pub session_id: AuthSessionId,
    pub subject: String,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub method: ServerAuthSessionMethod,
    pub client: AuthClientMetadata,
    pub issued_at: EpochMillis,
    pub expires_at: EpochMillis,
    pub last_connected_at: Option<EpochMillis>,
    pub revoked_at: Option<EpochMillis>,
    pub proof_key_thumbprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExtendSession {
    pub session_id: AuthSessionId,
    pub expires_at: EpochMillis,
    pub now: EpochMillis,
    /// Write only when the current expiry is at or before this instant.
    pub only_if_expires_by: Option<EpochMillis>,
}

#[async_trait]
pub trait AuthSessionRepository: Send + Sync + 'static {
    async fn create(&self, session: AuthSessionRow) -> Result<(), RepositoryError>;

    /// Inserts unless the id already exists.
    async fn create_if_absent(&self, session: AuthSessionRow) -> Result<(), RepositoryError>;

    /// In one transaction: revokes the live sessions being replaced, then inserts `session`.
    /// Replaced rows have the same method, are unrevoked and unexpired at `revoked_at`, and match
    /// `replace_session_id` when given, otherwise the new session's subject.
    async fn create_replacing_active(
        &self,
        session: AuthSessionRow,
        revoked_at: EpochMillis,
        replace_session_id: Option<AuthSessionId>,
    ) -> Result<Vec<AuthSessionId>, RepositoryError>;

    async fn get_by_id(
        &self,
        session_id: &AuthSessionId,
    ) -> Result<Option<AuthSessionRow>, RepositoryError>;

    /// Unrevoked sessions that are unexpired or currently connected, newest first
    /// (`issued_at DESC, session_id DESC`).
    async fn list_active(
        &self,
        now: EpochMillis,
        connected: &[AuthSessionId],
    ) -> Result<Vec<AuthSessionRow>, RepositoryError>;

    /// True when an unrevoked row was revoked.
    async fn revoke(
        &self,
        session_id: &AuthSessionId,
        revoked_at: EpochMillis,
    ) -> Result<bool, RepositoryError>;

    /// Compare-and-set on the expiry of a live (unrevoked, unexpired) session.
    async fn extend(&self, input: ExtendSession) -> Result<bool, RepositoryError>;

    /// Ignored for revoked sessions.
    async fn set_last_connected_at(
        &self,
        session_id: &AuthSessionId,
        last_connected_at: EpochMillis,
    ) -> Result<(), RepositoryError>;

    async fn get_proof_key_thumbprint(
        &self,
        session_id: &AuthSessionId,
    ) -> Result<Option<String>, RepositoryError>;

    async fn revoke_by_proof_key(
        &self,
        proof_key_thumbprint: &str,
        revoked_at: EpochMillis,
    ) -> Result<Vec<AuthSessionId>, RepositoryError>;

    async fn revoke_all_except(
        &self,
        current: &AuthSessionId,
        revoked_at: EpochMillis,
    ) -> Result<Vec<AuthSessionId>, RepositoryError>;
}

#[derive(Debug, Default)]
pub struct MemoryAuthSessionRepository {
    rows: Mutex<BTreeMap<AuthSessionId, AuthSessionRow>>,
}

impl MemoryAuthSessionRepository {
    pub fn new() -> Self {
        Self::default()
    }

    fn revoke_where(
        &self,
        revoked_at: EpochMillis,
        predicate: impl Fn(&AuthSessionRow) -> bool,
    ) -> Vec<AuthSessionId> {
        let mut rows = self.rows.lock().unwrap();
        let mut revoked = Vec::new();
        for row in rows.values_mut() {
            if row.revoked_at.is_none() && predicate(row) {
                row.revoked_at = Some(revoked_at);
                revoked.push(row.session_id.clone());
            }
        }
        revoked
    }
}

#[async_trait]
impl AuthSessionRepository for MemoryAuthSessionRepository {
    async fn create(&self, session: AuthSessionRow) -> Result<(), RepositoryError> {
        let mut rows = self.rows.lock().unwrap();
        if rows.contains_key(&session.session_id) {
            return Err(RepositoryError::new(
                "AuthSessionRepository.create",
                "UNIQUE constraint failed: auth_sessions.session_id",
            ));
        }
        rows.insert(session.session_id.clone(), session);
        Ok(())
    }

    async fn create_if_absent(&self, session: AuthSessionRow) -> Result<(), RepositoryError> {
        self.rows
            .lock()
            .unwrap()
            .entry(session.session_id.clone())
            .or_insert(session);
        Ok(())
    }

    async fn create_replacing_active(
        &self,
        session: AuthSessionRow,
        revoked_at: EpochMillis,
        replace_session_id: Option<AuthSessionId>,
    ) -> Result<Vec<AuthSessionId>, RepositoryError> {
        let replaced = self.revoke_where(revoked_at, |row| {
            row.method == session.method
                && row.expires_at > revoked_at
                && match &replace_session_id {
                    Some(id) => &row.session_id == id,
                    None => row.subject == session.subject,
                }
        });
        self.create(session).await?;
        Ok(replaced)
    }

    async fn get_by_id(
        &self,
        session_id: &AuthSessionId,
    ) -> Result<Option<AuthSessionRow>, RepositoryError> {
        Ok(self.rows.lock().unwrap().get(session_id).cloned())
    }

    async fn list_active(
        &self,
        now: EpochMillis,
        connected: &[AuthSessionId],
    ) -> Result<Vec<AuthSessionRow>, RepositoryError> {
        let mut rows: Vec<AuthSessionRow> = self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|row| {
                row.revoked_at.is_none()
                    && (row.expires_at > now || connected.contains(&row.session_id))
            })
            .cloned()
            .collect();
        rows.sort_by(|left, right| {
            (right.issued_at, &right.session_id).cmp(&(left.issued_at, &left.session_id))
        });
        Ok(rows)
    }

    async fn revoke(
        &self,
        session_id: &AuthSessionId,
        revoked_at: EpochMillis,
    ) -> Result<bool, RepositoryError> {
        Ok(!self
            .revoke_where(revoked_at, |row| &row.session_id == session_id)
            .is_empty())
    }

    async fn extend(&self, input: ExtendSession) -> Result<bool, RepositoryError> {
        let mut rows = self.rows.lock().unwrap();
        match rows.get_mut(&input.session_id) {
            Some(row)
                if row.revoked_at.is_none()
                    && row.expires_at > input.now
                    && input
                        .only_if_expires_by
                        .is_none_or(|limit| row.expires_at <= limit) =>
            {
                row.expires_at = input.expires_at;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn set_last_connected_at(
        &self,
        session_id: &AuthSessionId,
        last_connected_at: EpochMillis,
    ) -> Result<(), RepositoryError> {
        if let Some(row) = self.rows.lock().unwrap().get_mut(session_id) {
            if row.revoked_at.is_none() {
                row.last_connected_at = Some(last_connected_at);
            }
        }
        Ok(())
    }

    async fn get_proof_key_thumbprint(
        &self,
        session_id: &AuthSessionId,
    ) -> Result<Option<String>, RepositoryError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .get(session_id)
            .and_then(|row| row.proof_key_thumbprint.clone()))
    }

    async fn revoke_by_proof_key(
        &self,
        proof_key_thumbprint: &str,
        revoked_at: EpochMillis,
    ) -> Result<Vec<AuthSessionId>, RepositoryError> {
        Ok(self.revoke_where(revoked_at, |row| {
            row.proof_key_thumbprint.as_deref() == Some(proof_key_thumbprint)
        }))
    }

    async fn revoke_all_except(
        &self,
        current: &AuthSessionId,
        revoked_at: EpochMillis,
    ) -> Result<Vec<AuthSessionId>, RepositoryError> {
        Ok(self.revoke_where(revoked_at, |row| &row.session_id != current))
    }
}
