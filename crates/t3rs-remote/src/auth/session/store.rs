//! Issues, verifies, renews and revokes session credentials.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use t3rs_contracts::{
    AuthClientMetadata, AuthClientSession, AuthEnvironmentScope, AuthSessionId,
    AuthWebSocketTicketUse, RuntimeMode, ServerAuthSessionMethod,
};
use tokio::sync::broadcast;

use super::claims::{
    decode_session_token, decode_websocket_token, sign_claims, SessionClaims, TokenDecodeError,
    WebSocketClaims,
};
use super::repository::{AuthSessionRepository, AuthSessionRow, ExtendSession};
use crate::auth::dev_auth::{
    ReusableDevAuth, REUSABLE_DEV_SESSION_EXPIRES_AT, REUSABLE_DEV_SESSION_PREFIX,
};
use crate::auth::error::{AuthError, RepositoryError};
use crate::auth::scopes::{administrative_client_scopes, standard_client_scopes};
use crate::auth::secret_store::{SecretStore, SecretStoreError};
use crate::auth::signer::PayloadSigner;
use crate::auth::utils::default_client_metadata;
use crate::encoding::random_uuid;
use crate::time::{format_iso, is_valid_epoch_millis, EpochMillis, SharedClock, DAY_MS, MINUTE_MS};

pub const SIGNING_SECRET_NAME: &str = "server-signing-key";
pub const DEFAULT_SESSION_TTL_MS: i64 = 30 * DAY_MS;
pub const DEFAULT_WEBSOCKET_TOKEN_TTL_MS: i64 = 5 * MINUTE_MS;

/// A presented session credential was refused. Each variant is a distinct 401 diagnostic.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SessionCredentialInvalid {
    #[error("Malformed session token.")]
    MalformedSessionToken,
    #[error("Invalid session token signature.")]
    InvalidSessionTokenSignature,
    #[error("Invalid session token payload.")]
    InvalidSessionTokenPayload,
    #[error("Session token expired.")]
    SessionTokenExpired {
        session_id: AuthSessionId,
        expires_at: EpochMillis,
        observed_at: EpochMillis,
    },
    #[error("Unknown session token.")]
    UnknownSessionToken { session_id: AuthSessionId },
    #[error("Session token revoked.")]
    SessionTokenRevoked {
        session_id: AuthSessionId,
        revoked_at: EpochMillis,
    },
    #[error("Session token is not renewable.")]
    SessionTokenNotRenewable { session_id: AuthSessionId },
    #[error("Invalid session expiration claim.")]
    InvalidSessionExpirationClaim { session_id: AuthSessionId },
    #[error("Malformed websocket token.")]
    MalformedWebSocketToken,
    #[error("Invalid websocket token signature.")]
    InvalidWebSocketTokenSignature,
    #[error("Invalid websocket token payload.")]
    InvalidWebSocketTokenPayload,
    #[error("Websocket token expired.")]
    WebSocketTokenExpired {
        session_id: AuthSessionId,
        expires_at: EpochMillis,
        observed_at: EpochMillis,
    },
    #[error("Unknown websocket session.")]
    UnknownWebSocketSession { session_id: AuthSessionId },
    #[error("Websocket session expired.")]
    WebSocketSessionExpired {
        session_id: AuthSessionId,
        expires_at: EpochMillis,
        observed_at: EpochMillis,
    },
    #[error("Websocket session revoked.")]
    WebSocketSessionRevoked {
        session_id: AuthSessionId,
        revoked_at: EpochMillis,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Invalid(#[from] SessionCredentialInvalid),
    #[error("{operation}")]
    Repository {
        operation: &'static str,
        #[source]
        cause: RepositoryError,
    },
    #[error("Failed to encode claims")]
    Encoding(#[source] serde_json::Error),
    #[error(transparent)]
    Secret(#[from] SecretStoreError),
    /// The caller-supplied proof consumption failed during a renewal.
    #[error(transparent)]
    Auth(Box<AuthError>),
}

impl SessionError {
    pub fn invalid(&self) -> Option<&SessionCredentialInvalid> {
        match self {
            Self::Invalid(invalid) => Some(invalid),
            _ => None,
        }
    }
}

impl From<SessionError> for AuthError {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::Invalid(invalid) => AuthError::invalid(invalid.to_string()),
            SessionError::Repository { cause, .. } => AuthError::Repository(cause),
            SessionError::Encoding(cause) => AuthError::Internal(cause.to_string()),
            SessionError::Secret(cause) => AuthError::Secret(cause),
            SessionError::Auth(error) => *error,
        }
    }
}

fn repo(operation: &'static str) -> impl FnOnce(RepositoryError) -> SessionError {
    move |cause| SessionError::Repository { operation, cause }
}

#[derive(Debug, Clone, Default)]
pub struct IssueSessionInput {
    pub ttl_ms: Option<i64>,
    pub subject: Option<String>,
    pub method: Option<ServerAuthSessionMethod>,
    pub scopes: Option<Vec<AuthEnvironmentScope>>,
    pub client: Option<AuthClientMetadata>,
    pub proof_key_thumbprint: Option<String>,
    pub runtime_mode_ceiling: Option<RuntimeMode>,
    pub peer_link: bool,
    pub replace_active_for_subject_and_method: bool,
    pub replace_session_id: Option<AuthSessionId>,
    /// Keeps the session alive this long past each renewal; `ttl_ms` then bounds only the token.
    pub renewal_window_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IssuedSession {
    pub session_id: AuthSessionId,
    pub token: String,
    pub method: ServerAuthSessionMethod,
    pub client: AuthClientMetadata,
    /// When the token stops working (the session row may live longer when renewable).
    pub expires_at: EpochMillis,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub proof_key_thumbprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedSession {
    pub session_id: AuthSessionId,
    pub token: String,
    pub method: ServerAuthSessionMethod,
    pub client: AuthClientMetadata,
    pub expires_at: Option<EpochMillis>,
    pub subject: String,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub proof_key_thumbprint: Option<String>,
    pub runtime_mode_ceiling: Option<RuntimeMode>,
    /// An MCP client that is another environment's peer link.
    pub peer_link: bool,
    /// Set only for WebSocket tickets.
    pub audience: Option<AuthWebSocketTicketUse>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IssuedWebSocketToken {
    pub token: String,
    pub expires_at: EpochMillis,
}

#[derive(Debug, Clone, Default)]
pub struct WebSocketTokenInput {
    pub ttl_ms: Option<i64>,
    pub audience: Option<AuthWebSocketTicketUse>,
    pub proof_key_thumbprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SessionCredentialChange {
    ClientUpserted(AuthClientSession),
    ClientRemoved(AuthSessionId),
}

#[derive(Debug, Clone)]
pub struct SessionStoreConfig {
    pub cookie_name: String,
    pub legacy_cookie_name: Option<String>,
    pub dev_auth: Option<ReusableDevAuth>,
}

pub struct SessionStore {
    config: SessionStoreConfig,
    signer: PayloadSigner,
    sessions: Arc<dyn AuthSessionRepository>,
    clock: SharedClock,
    /// Open socket count per session.
    connected: Mutex<HashMap<AuthSessionId, usize>>,
    /// Newest session per DPoP key. A live socket moves to it at expiry, so a client that renews
    /// its short-lived token keeps its socket.
    latest_by_proof_key: Mutex<HashMap<String, AuthSessionId>>,
    changes: broadcast::Sender<SessionCredentialChange>,
}

fn to_client_session(row: &AuthSessionRow, connected: bool) -> AuthClientSession {
    AuthClientSession {
        session_id: row.session_id.clone(),
        subject: row.subject.clone(),
        scopes: row.scopes.clone(),
        permissions: None,
        method: row.method.clone(),
        client: row.client.clone(),
        issued_at: format_iso(row.issued_at),
        expires_at: format_iso(row.expires_at),
        last_connected_at: row.last_connected_at.map(format_iso),
        connected,
        current: false,
    }
}

impl SessionStore {
    pub async fn new(
        config: SessionStoreConfig,
        secrets: &dyn SecretStore,
        sessions: Arc<dyn AuthSessionRepository>,
        clock: SharedClock,
    ) -> Result<Self, SessionError> {
        let signer = PayloadSigner::from_secret(
            secrets
                .get_or_create_random(SIGNING_SECRET_NAME, 32)
                .await?,
        );
        if let Some(dev_auth) = &config.dev_auth {
            sessions
                .create_if_absent(AuthSessionRow {
                    session_id: dev_auth.session_id.clone(),
                    subject: "reusable-dev-token".to_owned(),
                    scopes: administrative_client_scopes(),
                    method: ServerAuthSessionMethod::BrowserSessionCookie,
                    client: AuthClientMetadata {
                        label: Some("Reusable dev token".to_owned()),
                        ..default_client_metadata()
                    },
                    issued_at: clock.now_millis(),
                    expires_at: REUSABLE_DEV_SESSION_EXPIRES_AT,
                    last_connected_at: None,
                    revoked_at: None,
                    proof_key_thumbprint: None,
                })
                .await
                .map_err(repo("Failed to issue session credential."))?;
        }
        let (changes, _) = broadcast::channel(256);
        Ok(Self {
            config,
            signer,
            sessions,
            clock,
            connected: Mutex::new(HashMap::new()),
            latest_by_proof_key: Mutex::new(HashMap::new()),
            changes,
        })
    }

    pub fn cookie_name(&self) -> &str {
        &self.config.cookie_name
    }

    pub fn legacy_cookie_name(&self) -> Option<&str> {
        self.config.legacy_cookie_name.as_deref()
    }

    pub fn dev_auth(&self) -> Option<&ReusableDevAuth> {
        self.config.dev_auth.as_ref()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SessionCredentialChange> {
        self.changes.subscribe()
    }

    fn emit(&self, change: SessionCredentialChange) {
        let _ = self.changes.send(change);
    }

    fn is_connected(&self, session_id: &AuthSessionId) -> bool {
        self.connected.lock().unwrap().contains_key(session_id)
    }

    fn forget_connections(&self, session_ids: &[AuthSessionId]) {
        let mut connected = self.connected.lock().unwrap();
        for session_id in session_ids {
            connected.remove(session_id);
        }
    }

    /// The session as clients list it: unrevoked, and unexpired unless a socket still holds it.
    async fn load_active(
        &self,
        session_id: &AuthSessionId,
    ) -> Result<Option<AuthClientSession>, RepositoryError> {
        let Some(row) = self.sessions.get_by_id(session_id).await? else {
            return Ok(None);
        };
        if row.revoked_at.is_some() {
            return Ok(None);
        }
        let connected = self.is_connected(session_id);
        if !connected && row.expires_at <= self.clock.now_millis() {
            return Ok(None);
        }
        Ok(Some(to_client_session(&row, connected)))
    }

    pub async fn issue(&self, input: IssueSessionInput) -> Result<IssuedSession, SessionError> {
        let session_id = AuthSessionId::new(random_uuid());
        let issued_at = self.clock.now_millis();
        let expires_at = issued_at + input.ttl_ms.unwrap_or(DEFAULT_SESSION_TTL_MS);
        let session_expires_at = input
            .renewal_window_ms
            .map_or(expires_at, |window| issued_at + window);
        let proof_key_thumbprint = input.proof_key_thumbprint.filter(|jkt| !jkt.is_empty());
        let claims = SessionClaims {
            v: 1,
            kind: "session".to_owned(),
            sid: session_id.clone(),
            sub: input.subject.unwrap_or_else(|| "browser".to_owned()),
            scopes: input.scopes.unwrap_or_else(standard_client_scopes),
            method: input
                .method
                .unwrap_or(ServerAuthSessionMethod::BrowserSessionCookie),
            jkt: proof_key_thumbprint.clone(),
            rtc: input.runtime_mode_ceiling,
            plk: input.peer_link.then_some(1),
            rnw: input.renewal_window_ms.map(|_| 1),
            iat: issued_at as f64,
            exp: expires_at as f64,
        };
        let token = sign_claims(&self.signer, &claims).map_err(SessionError::Encoding)?;
        let client = input.client.unwrap_or_else(default_client_metadata);
        let row = AuthSessionRow {
            session_id: session_id.clone(),
            subject: claims.sub.clone(),
            scopes: claims.scopes.clone(),
            method: claims.method.clone(),
            client: client.clone(),
            issued_at,
            expires_at: session_expires_at,
            last_connected_at: None,
            revoked_at: None,
            proof_key_thumbprint: proof_key_thumbprint.clone(),
        };
        let client_session = to_client_session(&row, false);
        let replaced =
            if input.replace_session_id.is_some() || input.replace_active_for_subject_and_method {
                self.sessions
                    .create_replacing_active(row, issued_at, input.replace_session_id)
                    .await
            } else {
                self.sessions.create(row).await.map(|()| Vec::new())
            }
            .map_err(repo("Failed to issue session credential."))?;
        if let Some(jkt) = &proof_key_thumbprint {
            self.latest_by_proof_key
                .lock()
                .unwrap()
                .insert(jkt.clone(), session_id.clone());
        }
        if !replaced.is_empty() {
            self.forget_connections(&replaced);
            for replaced_id in replaced {
                self.emit(SessionCredentialChange::ClientRemoved(replaced_id));
            }
        }
        self.emit(SessionCredentialChange::ClientUpserted(client_session));
        Ok(IssuedSession {
            session_id,
            token,
            method: claims.method,
            client,
            expires_at,
            scopes: claims.scopes,
            proof_key_thumbprint,
        })
    }

    fn decode_session(&self, token: &str) -> Result<SessionClaims, SessionCredentialInvalid> {
        decode_session_token(&self.signer, token).map_err(|error| match error {
            TokenDecodeError::Malformed => SessionCredentialInvalid::MalformedSessionToken,
            TokenDecodeError::InvalidSignature => {
                SessionCredentialInvalid::InvalidSessionTokenSignature
            }
            TokenDecodeError::InvalidPayload => {
                SessionCredentialInvalid::InvalidSessionTokenPayload
            }
        })
    }

    async fn verify_dev_session(
        &self,
        dev_auth: &ReusableDevAuth,
        token: &str,
    ) -> Result<VerifiedSession, SessionError> {
        let session_id = dev_auth.session_id.clone();
        let row = self
            .sessions
            .get_by_id(&session_id)
            .await
            .map_err(repo("Failed to verify session credential."))?
            .ok_or(SessionCredentialInvalid::UnknownSessionToken {
                session_id: session_id.clone(),
            })?;
        if let Some(revoked_at) = row.revoked_at {
            return Err(SessionCredentialInvalid::SessionTokenRevoked {
                session_id,
                revoked_at,
            }
            .into());
        }
        let observed_at = self.clock.now_millis();
        if row.expires_at <= observed_at {
            return Err(SessionCredentialInvalid::SessionTokenExpired {
                session_id,
                expires_at: row.expires_at,
                observed_at,
            }
            .into());
        }
        Ok(VerifiedSession {
            session_id: row.session_id,
            token: token.to_owned(),
            method: row.method,
            client: row.client,
            expires_at: Some(row.expires_at),
            subject: row.subject,
            scopes: row.scopes,
            proof_key_thumbprint: None,
            runtime_mode_ceiling: None,
            peer_link: false,
            audience: None,
        })
    }

    pub async fn verify(&self, token: &str) -> Result<VerifiedSession, SessionError> {
        if let Some(dev_auth) = self
            .config
            .dev_auth
            .as_ref()
            .filter(|dev_auth| dev_auth.matches(token))
        {
            return self.verify_dev_session(dev_auth, token).await;
        }
        let claims = self.decode_session(token)?;
        let session_id = claims.sid.clone();
        let observed_at = self.clock.now_millis();
        if !is_valid_epoch_millis(claims.exp) {
            return Err(
                SessionCredentialInvalid::InvalidSessionExpirationClaim { session_id }.into(),
            );
        }
        let token_expires_at = claims.exp as EpochMillis;
        // A peer link's session renews while it is used and its token is never reissued, so the
        // session row holds its deadline, not the token.
        let row_holds_deadline = claims.is_peer_link();
        if !row_holds_deadline && claims.exp <= observed_at as f64 {
            return Err(SessionCredentialInvalid::SessionTokenExpired {
                session_id,
                expires_at: token_expires_at,
                observed_at,
            }
            .into());
        }
        let row = self
            .sessions
            .get_by_id(&session_id)
            .await
            .map_err(repo("Failed to verify session credential."))?
            .ok_or(SessionCredentialInvalid::UnknownSessionToken {
                session_id: session_id.clone(),
            })?;
        if let Some(revoked_at) = row.revoked_at {
            return Err(SessionCredentialInvalid::SessionTokenRevoked {
                session_id,
                revoked_at,
            }
            .into());
        }
        if row_holds_deadline && row.expires_at <= observed_at {
            return Err(SessionCredentialInvalid::SessionTokenExpired {
                session_id,
                expires_at: row.expires_at,
                observed_at,
            }
            .into());
        }
        Ok(VerifiedSession {
            session_id,
            token: token.to_owned(),
            method: claims.method.clone(),
            client: row.client,
            expires_at: Some(if row_holds_deadline {
                row.expires_at
            } else {
                token_expires_at
            }),
            subject: claims.sub.clone(),
            scopes: row.scopes,
            proof_key_thumbprint: claims.jkt.clone().filter(|jkt| !jkt.is_empty()),
            peer_link: claims.is_peer_link(),
            runtime_mode_ceiling: claims.rtc,
            audience: None,
        })
    }

    /// Moves a live session's expiry to `expires_at` unless it is already within `step_ms` of it,
    /// and returns the expiry it now has. `None` when it is revoked, expired or missing.
    pub async fn extend(
        &self,
        session_id: &AuthSessionId,
        expires_at: EpochMillis,
        step_ms: i64,
    ) -> Result<Option<EpochMillis>, SessionError> {
        let failed = "Failed to verify session credential.";
        let now = self.clock.now_millis();
        // The step is checked in the update, so of two uses that read the same expiry one writes.
        let extended = self
            .sessions
            .extend(ExtendSession {
                session_id: session_id.clone(),
                expires_at,
                now,
                only_if_expires_by: Some(expires_at - step_ms),
            })
            .await
            .map_err(repo(failed))?;
        if !extended {
            let row = self
                .sessions
                .get_by_id(session_id)
                .await
                .map_err(repo(failed))?;
            return Ok(row
                .filter(|row| row.revoked_at.is_none() && row.expires_at > now)
                .map(|row| row.expires_at));
        }
        if let Some(session) = self.load_active(session_id).await.map_err(repo(failed))? {
            self.emit(SessionCredentialChange::ClientUpserted(session));
        }
        Ok(Some(expires_at))
    }

    /// Trades a renewable token, even an expired one, for a fresh token on the same session.
    /// `consume_proof` records the caller's DPoP proof; it runs only once the session is known
    /// to be renewable, so a refused renewal does not burn the proof.
    pub async fn renew<F>(
        &self,
        token: &str,
        proof_key_thumbprint: &str,
        ttl_ms: i64,
        renewal_window_ms: i64,
        consume_proof: F,
    ) -> Result<IssuedSession, SessionError>
    where
        F: Future<Output = Result<(), AuthError>>,
    {
        let claims = self.decode_session(token)?;
        let session_id = claims.sid.clone();
        // The token's own expiry is ignored here: the session row's expiry is the renewal window.
        if !claims.is_renewable() || claims.jkt.as_deref() != Some(proof_key_thumbprint) {
            return Err(SessionCredentialInvalid::SessionTokenNotRenewable { session_id }.into());
        }
        let row = self
            .sessions
            .get_by_id(&session_id)
            .await
            .map_err(repo("Failed to verify session credential."))?
            .ok_or(SessionCredentialInvalid::UnknownSessionToken {
                session_id: session_id.clone(),
            })?;
        if let Some(revoked_at) = row.revoked_at {
            return Err(SessionCredentialInvalid::SessionTokenRevoked {
                session_id,
                revoked_at,
            }
            .into());
        }
        let now = self.clock.now_millis();
        if row.expires_at <= now {
            return Err(SessionCredentialInvalid::SessionTokenExpired {
                session_id,
                expires_at: row.expires_at,
                observed_at: now,
            }
            .into());
        }
        consume_proof
            .await
            .map_err(|error| SessionError::Auth(Box::new(error)))?;
        let expires_at = now + ttl_ms;
        let extended = self
            .sessions
            .extend(ExtendSession {
                session_id: session_id.clone(),
                expires_at: now + renewal_window_ms,
                now,
                only_if_expires_by: None,
            })
            .await
            .map_err(repo("Failed to issue session credential."))?;
        // A revoke can land between the read above and the update.
        if !extended {
            return Err(SessionCredentialInvalid::SessionTokenNotRenewable { session_id }.into());
        }
        let method = claims.method.clone();
        let renewed = SessionClaims {
            iat: now as f64,
            exp: expires_at as f64,
            ..claims
        };
        let renewed_token = sign_claims(&self.signer, &renewed).map_err(SessionError::Encoding)?;
        if let Some(session) = self
            .load_active(&session_id)
            .await
            .map_err(repo("Failed to verify session credential."))?
        {
            self.emit(SessionCredentialChange::ClientUpserted(session));
        }
        Ok(IssuedSession {
            session_id,
            token: renewed_token,
            method,
            client: row.client,
            expires_at,
            scopes: row.scopes,
            proof_key_thumbprint: Some(proof_key_thumbprint.to_owned()),
        })
    }

    pub fn issue_websocket_token(
        &self,
        session_id: &AuthSessionId,
        input: WebSocketTokenInput,
    ) -> Result<IssuedWebSocketToken, SessionError> {
        let issued_at = self.clock.now_millis();
        let expires_at = issued_at + input.ttl_ms.unwrap_or(DEFAULT_WEBSOCKET_TOKEN_TTL_MS);
        let claims = WebSocketClaims {
            v: 1,
            kind: "websocket".to_owned(),
            sid: session_id.clone(),
            aud: input.audience,
            jkt: input.proof_key_thumbprint.filter(|jkt| !jkt.is_empty()),
            iat: issued_at as f64,
            exp: expires_at as f64,
        };
        let token = sign_claims(&self.signer, &claims).map_err(SessionError::Encoding)?;
        Ok(IssuedWebSocketToken { token, expires_at })
    }

    pub async fn verify_websocket_token(
        &self,
        token: &str,
    ) -> Result<VerifiedSession, SessionError> {
        let claims = decode_websocket_token(&self.signer, token).map_err(|error| match error {
            TokenDecodeError::Malformed => SessionCredentialInvalid::MalformedWebSocketToken,
            TokenDecodeError::InvalidSignature => {
                SessionCredentialInvalid::InvalidWebSocketTokenSignature
            }
            TokenDecodeError::InvalidPayload => {
                SessionCredentialInvalid::InvalidWebSocketTokenPayload
            }
        })?;
        let session_id = claims.sid.clone();
        // A ticket for some other dev token's session must not open this server.
        let is_configured_dev_session = self
            .config
            .dev_auth
            .as_ref()
            .is_some_and(|dev_auth| dev_auth.session_id == session_id);
        if session_id.as_str().starts_with(REUSABLE_DEV_SESSION_PREFIX)
            && !is_configured_dev_session
        {
            return Err(SessionCredentialInvalid::UnknownWebSocketSession { session_id }.into());
        }
        let observed_at = self.clock.now_millis();
        if !is_valid_epoch_millis(claims.exp) {
            return Err(
                SessionCredentialInvalid::InvalidSessionExpirationClaim { session_id }.into(),
            );
        }
        if claims.exp <= observed_at as f64 {
            return Err(SessionCredentialInvalid::WebSocketTokenExpired {
                session_id,
                expires_at: claims.exp as EpochMillis,
                observed_at,
            }
            .into());
        }
        let row = self
            .sessions
            .get_by_id(&session_id)
            .await
            .map_err(repo("Failed to verify websocket token."))?
            .ok_or(SessionCredentialInvalid::UnknownWebSocketSession {
                session_id: session_id.clone(),
            })?;
        if row.expires_at <= observed_at {
            return Err(SessionCredentialInvalid::WebSocketSessionExpired {
                session_id,
                expires_at: row.expires_at,
                observed_at,
            }
            .into());
        }
        if let Some(revoked_at) = row.revoked_at {
            return Err(SessionCredentialInvalid::WebSocketSessionRevoked {
                session_id,
                revoked_at,
            }
            .into());
        }
        Ok(VerifiedSession {
            session_id: row.session_id,
            token: token.to_owned(),
            method: row.method,
            client: row.client,
            expires_at: Some(row.expires_at),
            subject: row.subject,
            scopes: row.scopes,
            proof_key_thumbprint: claims.jkt,
            runtime_mode_ceiling: None,
            peer_link: false,
            audience: claims.aud,
        })
    }

    pub async fn list_active(&self) -> Result<Vec<AuthClientSession>, SessionError> {
        let connected: Vec<AuthSessionId> =
            self.connected.lock().unwrap().keys().cloned().collect();
        let rows = self
            .sessions
            .list_active(self.clock.now_millis(), &connected)
            .await
            .map_err(repo("Failed to list active sessions."))?;
        Ok(rows
            .iter()
            .map(|row| to_client_session(row, connected.contains(&row.session_id)))
            .collect())
    }

    pub async fn revoke(&self, session_id: &AuthSessionId) -> Result<bool, SessionError> {
        let revoked = self
            .sessions
            .revoke(session_id, self.clock.now_millis())
            .await
            .map_err(repo("Failed to revoke session."))?;
        if revoked {
            self.forget_connections(std::slice::from_ref(session_id));
            self.emit(SessionCredentialChange::ClientRemoved(session_id.clone()));
        }
        Ok(revoked)
    }

    fn published_revocations(&self, revoked: Vec<AuthSessionId>) -> usize {
        self.forget_connections(&revoked);
        let count = revoked.len();
        for session_id in revoked {
            self.emit(SessionCredentialChange::ClientRemoved(session_id));
        }
        count
    }

    pub async fn revoke_all_except(
        &self,
        session_id: &AuthSessionId,
    ) -> Result<usize, SessionError> {
        let revoked = self
            .sessions
            .revoke_all_except(session_id, self.clock.now_millis())
            .await
            .map_err(repo("Failed to revoke other sessions."))?;
        Ok(self.published_revocations(revoked))
    }

    pub async fn proof_key_thumbprint_of(
        &self,
        session_id: &AuthSessionId,
    ) -> Result<Option<String>, SessionError> {
        self.sessions
            .get_proof_key_thumbprint(session_id)
            .await
            .map_err(repo("Failed to lookup sessions by proof key."))
    }

    /// Revokes every session bound to this DPoP key, so a device it belongs to is cut off now.
    pub async fn revoke_by_proof_key(
        &self,
        proof_key_thumbprint: &str,
    ) -> Result<usize, SessionError> {
        let revoked = self
            .sessions
            .revoke_by_proof_key(proof_key_thumbprint, self.clock.now_millis())
            .await
            .map_err(repo("Failed to revoke sessions by proof key."))?;
        Ok(self.published_revocations(revoked))
    }

    /// Counts a socket opening on the session. Failures are logged: presence is best effort.
    pub async fn mark_connected(&self, session_id: &AuthSessionId) {
        let was_disconnected = {
            let mut connected = self.connected.lock().unwrap();
            let count = connected.entry(session_id.clone()).or_insert(0);
            *count += 1;
            *count == 1
        };
        let result: Result<(), RepositoryError> = async {
            if was_disconnected {
                self.sessions
                    .set_last_connected_at(session_id, self.clock.now_millis())
                    .await?;
            }
            if let Some(session) = self.load_active(session_id).await? {
                self.emit(SessionCredentialChange::ClientUpserted(session));
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            tracing::error!(%session_id, %error, "Failed to publish connected-session auth update.");
        }
    }

    pub async fn mark_disconnected(&self, session_id: &AuthSessionId) {
        {
            let mut connected = self.connected.lock().unwrap();
            match connected.get_mut(session_id) {
                Some(count) if *count > 1 => *count -= 1,
                _ => {
                    connected.remove(session_id);
                }
            }
        }
        match self.load_active(session_id).await {
            Ok(Some(session)) => self.emit(SessionCredentialChange::ClientUpserted(session)),
            Ok(None) => self.emit(SessionCredentialChange::ClientRemoved(session_id.clone())),
            Err(error) => {
                tracing::error!(%session_id, %error, "Failed to publish disconnected-session auth update.");
            }
        }
    }

    /// Completes when a live socket's session is revoked, or expires without a renewal for its
    /// DPoP key. The socket's owner closes it then.
    pub async fn await_invalidation(
        &self,
        session_id: &AuthSessionId,
        proof_key_thumbprint: Option<&str>,
    ) -> Result<(), SessionError> {
        let failed = "Failed to verify session credential.";
        // Subscribe before reading: revocation can race with the WebSocket upgrade.
        let mut changes = self.changes.subscribe();
        let Some(original) = self
            .sessions
            .get_by_id(session_id)
            .await
            .map_err(repo(failed))?
        else {
            return Ok(());
        };
        // Media tickets carry no proof key, so their streams follow the session's own.
        let renewal_key = match proof_key_thumbprint {
            Some(key) => Some(key.to_owned()),
            None => self
                .sessions
                .get_proof_key_thumbprint(session_id)
                .await
                .map_err(repo(failed))?,
        };
        // Revoking any session the socket has used closes it. Events only wake this loop and the
        // rows decide: revocations are written before they are published.
        let mut chain = vec![session_id.clone()];
        let mut current = original.clone();
        loop {
            let mut rows = Vec::with_capacity(chain.len());
            for id in &chain {
                match self.sessions.get_by_id(id).await.map_err(repo(failed))? {
                    Some(row) if row.revoked_at.is_none() => rows.push(row),
                    _ => return Ok(()),
                }
            }
            // Renewal moves a session's expiry in place, so the snapshot can be stale.
            if let Some(row) = rows.pop() {
                current = row;
            }
            let remaining = current.expires_at - self.clock.now_millis();
            if remaining > 0 {
                let sleep = tokio::time::sleep(Duration::from_millis(remaining as u64));
                tokio::pin!(sleep);
                loop {
                    tokio::select! {
                        () = &mut sleep => break,
                        change = changes.recv() => match change {
                            Ok(SessionCredentialChange::ClientRemoved(removed)) if chain.contains(&removed) => break,
                            Ok(_) => {}
                            // Missed events may include a removal; reread the rows.
                            Err(broadcast::error::RecvError::Lagged(_)) => break,
                            Err(broadcast::error::RecvError::Closed) => return Ok(()),
                        },
                    }
                }
                continue;
            }
            // A renewal can land between the read above and the clock sample.
            if let Some(latest) = self
                .sessions
                .get_by_id(&current.session_id)
                .await
                .map_err(repo(failed))?
            {
                if latest.expires_at > current.expires_at {
                    current = latest;
                    continue;
                }
            }
            let successor_id = renewal_key
                .as_ref()
                .and_then(|key| self.latest_by_proof_key.lock().unwrap().get(key).cloned());
            let Some(successor_id) = successor_id.filter(|id| id != &current.session_id) else {
                return Ok(());
            };
            // The socket keeps its original scopes, so the renewal must still grant all of them.
            match self
                .sessions
                .get_by_id(&successor_id)
                .await
                .map_err(repo(failed))?
            {
                Some(successor)
                    if successor.subject == original.subject
                        && original
                            .scopes
                            .iter()
                            .all(|scope| successor.scopes.contains(scope)) =>
                {
                    chain.push(successor_id);
                    current = successor;
                }
                _ => return Ok(()),
            }
        }
    }
}
