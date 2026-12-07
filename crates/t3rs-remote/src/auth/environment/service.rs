use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use t3rs_contracts::{
    AuthAccessTokenResult, AuthBrowserSessionResult, AuthClientMetadata,
    AuthClientMetadataDeviceType, AuthClientSession, AuthConnectDevice,
    AuthEnvironmentScope as Scope, AuthMcpClientAccess, AuthPairingCredentialResult,
    AuthPairingLink, AuthSessionId, AuthSessionState, AuthWebSocketTicketResult,
    AuthWebSocketTicketUse, RuntimeMode, ServerAuthBootstrapMethod, ServerAuthDescriptor,
    ServerAuthSessionMethod,
};
use tokio::sync::Mutex;
use url::Url;

use super::error::{EnvironmentAuthError as Error, McpApprovalCodeFailure};
use super::request::{
    is_browser_origin_allowed, parse_bearer_token, parse_dpop_token, select_request_credential,
    websocket_upgrade_query, CredentialSource, RequestCredential,
};
use crate::auth::dev_auth::REUSABLE_DEV_SESSION_EXPIRES_AT;
use crate::auth::dpop::{verify_request_dpop_proof, RequestDpopInput};
use crate::auth::error::{AuthError, InvalidCredential};
use crate::auth::pairing::codes::{MCP_APPROVAL_SUBJECT_PREFIX, PEER_LINK_PAIRING_SUBJECT_PREFIX};
use crate::auth::pairing::store::{
    BootstrapCredentialError, BootstrapCredentialInvalid, ConsumeInput, IssueOneTimeToken,
    IssuePurpose, PairingGrantStore,
};
use crate::auth::request::AuthRequest;
use crate::auth::scopes::{
    administrative_client_scopes, mcp_client_scopes, standard_client_scopes,
};
use crate::auth::secret_store::SecretStore;
use crate::auth::session::store::{
    IssueSessionInput, IssuedSession, SessionError, SessionStore, VerifiedSession,
    WebSocketTokenInput,
};
use crate::host::is_local_loopback_host;
use crate::time::{format_iso, EpochMillis, SharedClock, DAY_MS, HOUR_MS, MINUTE_MS};

pub const INTERNAL_ADMINISTRATIVE_BOOTSTRAP_SUBJECT: &str = "administrative-bootstrap";
/// Sessions and pairing links T3 Connect minted for a device signed in to the linked account.
pub const CLOUD_CONNECT_SUBJECT: &str = "cloud-connect";
/// MCP client tokens are confined to `/mcp`; the HTTP API and RPC would bypass their access cap.
pub const MCP_CLIENT_SUBJECT: &str = "mcp-client";
pub const PAIRING_LINK_SUBJECT: &str = "one-time-token";
const DEFAULT_SESSION_SUBJECT: &str = "cli-issued-session";

pub const MCP_CLIENT_SESSION_TTL_MS: i64 = 30 * DAY_MS;
/// A used peer link's session moves back out to its full lifetime at most once per step.
pub const PEER_LINK_RENEWAL_STEP_MS: i64 = DAY_MS;
/// A device that pairs with a DPoP key renews its own session, so its token can be short.
pub const RENEWABLE_ACCESS_TOKEN_TTL_MS: i64 = HOUR_MS;
pub const RENEWABLE_SESSION_WINDOW_MS: i64 = 30 * DAY_MS;

/// What an organization's managed policy allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagedLimits {
    pub allows_remote_clients: bool,
    pub allows_connect: bool,
}

impl Default for ManagedLimits {
    fn default() -> Self {
        Self {
            allows_remote_clients: true,
            allows_connect: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EnvironmentAuthConfig {
    pub descriptor: ServerAuthDescriptor,
    /// Origins besides this server's own that may present its cookies: the dev URL, the
    /// desktop renderer and any allowed dev origins.
    pub trusted_browser_origins: Vec<String>,
    pub managed: ManagedLimits,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuthenticatedSession {
    pub session_id: AuthSessionId,
    pub subject: String,
    pub method: ServerAuthSessionMethod,
    pub scopes: Vec<Scope>,
    pub proof_key_thumbprint: Option<String>,
    pub expires_at: Option<EpochMillis>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IssuedPairingLink {
    pub id: String,
    pub credential: String,
    pub scopes: Vec<Scope>,
    pub subject: String,
    pub label: Option<String>,
    pub created_at: EpochMillis,
    pub expires_at: EpochMillis,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IssuedBearerSession {
    pub session_id: AuthSessionId,
    pub token: String,
    pub scopes: Vec<Scope>,
    pub subject: String,
    pub client: AuthClientMetadata,
    pub expires_at: EpochMillis,
}

#[derive(Debug, Clone, PartialEq)]
pub struct McpClientSession {
    pub session_id: AuthSessionId,
    pub label: String,
    pub access: AuthMcpClientAccess,
    /// Another environment's link, whose work here stays within it.
    pub peer_link: bool,
    /// When a peer link's session ends unless it is used again.
    pub link_expires_at: Option<EpochMillis>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BrowserSessionExchange {
    pub response: AuthBrowserSessionResult,
    pub session_token: String,
    /// Set when the cookie is not the ordinary session cookie.
    pub cookie_name: Option<String>,
    pub expire_normal_cookie: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CreatePairingLink {
    pub ttl_ms: Option<i64>,
    pub scopes: Option<Vec<Scope>>,
    pub subject: Option<String>,
    pub label: Option<String>,
    pub proof_key_thumbprint: Option<String>,
    pub startup: bool,
    pub mcp_approval: Option<AuthMcpClientAccess>,
    pub requires_connect_approval: bool,
}

#[derive(Debug, Clone, Default)]
pub struct IssuePairingCredential {
    pub scopes: Option<Vec<Scope>>,
    pub label: Option<String>,
    pub access: Option<AuthMcpClientAccess>,
    pub peer_link: bool,
}

#[derive(Debug, Clone, Default)]
pub struct IssueBearerSession {
    pub ttl_ms: Option<i64>,
    pub subject: Option<String>,
    pub scopes: Option<Vec<Scope>>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ExchangeInput {
    pub proof_key_thumbprint: Option<String>,
    pub required_scopes: Option<Vec<Scope>>,
    pub allowed_subject: Option<String>,
}

#[derive(Debug, Clone)]
pub struct IssueMcpClientSession {
    pub access: AuthMcpClientAccess,
    pub label: String,
    pub peer_link: bool,
    pub client: AuthClientMetadata,
    /// Refuses the session if "revoke all others" ran since this count was read.
    pub approved_at_revocation_count: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IssuedMcpClientSession {
    pub session_id: AuthSessionId,
    pub token: String,
    pub expires_at: EpochMillis,
}

#[derive(Debug, Clone, PartialEq)]
enum GrantMethod {
    Bootstrap(ServerAuthBootstrapMethod),
    ReusableDevToken,
}

struct ResolvedGrant {
    method: GrantMethod,
    scopes: Vec<Scope>,
    subject: String,
    label: Option<String>,
}

/// `(scopes, permissions)`: clients that predate fine-grained permissions only decode the
/// original scope set.
pub fn auth_scope_response(scopes: &[Scope]) -> (Vec<Scope>, Vec<Scope>) {
    let legacy = scopes
        .iter()
        .filter(|scope| {
            matches!(
                scope,
                Scope::OrchestrationRead
                    | Scope::OrchestrationOperate
                    | Scope::TerminalOperate
                    | Scope::ReviewWrite
                    | Scope::AccessRead
                    | Scope::AccessWrite
                    | Scope::RelayRead
                    | Scope::RelayWrite
            )
        })
        .cloned()
        .collect();
    (legacy, scopes.to_vec())
}

pub fn encode_oauth_scope(scopes: &[Scope]) -> String {
    scopes
        .iter()
        .map(Scope::as_str)
        .collect::<Vec<_>>()
        .join(" ")
}

/// What Connections calls a client session: its label, or its browser and system.
pub fn client_session_label(client: Option<&AuthClientMetadata>) -> String {
    let Some(client) = client else {
        return "T3 Code client".to_owned();
    };
    if let Some(label) = &client.label {
        return label.clone();
    }
    let parts: Vec<&str> = [client.browser.as_deref(), client.os.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    if parts.is_empty() {
        "T3 Code client".to_owned()
    } else {
        parts.join(" on ")
    }
}

fn normalize_verification_code(code: &str) -> String {
    code.to_uppercase()
        .chars()
        .filter(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
        .collect()
}

/// The level an approval code's subject names, or `None` for any other code.
fn mcp_approval_level(subject: &str) -> Option<AuthMcpClientAccess> {
    let level = AuthMcpClientAccess::from(subject.strip_prefix(MCP_APPROVAL_SUBJECT_PREFIX)?);
    level.is_known().then_some(level)
}

fn to_authenticated(session: VerifiedSession) -> AuthenticatedSession {
    AuthenticatedSession {
        session_id: session.session_id,
        subject: session.subject,
        method: session.method,
        scopes: session.scopes,
        proof_key_thumbprint: session.proof_key_thumbprint.filter(|jkt| !jkt.is_empty()),
        expires_at: session.expires_at,
    }
}

fn reject_mcp_client_audience(session: VerifiedSession) -> Result<VerifiedSession, Error> {
    if session.subject == MCP_CLIENT_SUBJECT {
        tracing::warn!("Rejected an MCP client session outside /mcp.");
        return Err(Error::invalid(
            "MCP client sessions are only accepted by the MCP endpoint.",
        ));
    }
    Ok(session)
}

fn with_label(mut client: AuthClientMetadata, label: Option<String>) -> AuthClientMetadata {
    if let Some(label) = label.filter(|label| !label.is_empty()) {
        client.label = Some(label);
    }
    client
}

fn bot_client(label: Option<String>) -> AuthClientMetadata {
    let mut client = crate::auth::utils::default_client_metadata();
    client.label = label;
    client.device_type = AuthClientMetadataDeviceType::Bot;
    client
}

fn invalid_dpop(diagnostic: &str) -> Error {
    Error::InvalidCredential(InvalidCredential {
        diagnostic: diagnostic.to_owned(),
        dpop_failure_reason: Some(t3rs_contracts::DpopFailureReason::from("invalid_proof")),
    })
}

pub struct EnvironmentAuth {
    config: EnvironmentAuthConfig,
    sessions: Arc<SessionStore>,
    pairing: Arc<PairingGrantStore>,
    secrets: Arc<dyn SecretStore>,
    clock: SharedClock,
    /// T3 Connect credential issuance, DPoP exchanges and device revocation take turns. Two
    /// mints at once would open two requests with one code, and a revoke landing between an
    /// exchange spending its credential and trusting the key would be undone by that exchange.
    connect_trust_lock: Mutex<()>,
    /// Counts "revoke all others" runs. An exchange that began before a run issues its
    /// session under the lock the run holds, so it cannot leave a session behind.
    other_session_revocations: AtomicU64,
}

impl EnvironmentAuth {
    /// Builds the service and revokes clients the managed policy no longer allows.
    pub async fn new(
        config: EnvironmentAuthConfig,
        sessions: Arc<SessionStore>,
        pairing: Arc<PairingGrantStore>,
        secrets: Arc<dyn SecretStore>,
        clock: SharedClock,
    ) -> Result<Self, Error> {
        let auth = Self {
            config,
            sessions,
            pairing,
            secrets,
            clock,
            connect_trust_lock: Mutex::new(()),
            other_session_revocations: AtomicU64::new(0),
        };
        auth.revoke_paired_clients_the_policy_disallows().await?;
        Ok(auth)
    }

    pub fn descriptor(&self) -> &ServerAuthDescriptor {
        &self.config.descriptor
    }

    pub fn sessions(&self) -> &Arc<SessionStore> {
        &self.sessions
    }

    pub fn pairing(&self) -> &Arc<PairingGrantStore> {
        &self.pairing
    }

    pub fn other_session_revocation_count(&self) -> u64 {
        self.other_session_revocations.load(Ordering::SeqCst)
    }

    /// A policy rolled out to a machine that already had phones paired takes effect on start.
    async fn revoke_paired_clients_the_policy_disallows(&self) -> Result<(), Error> {
        let limits = self.config.managed;
        let mut disallowed = Vec::new();
        if !limits.allows_remote_clients {
            disallowed.push(PAIRING_LINK_SUBJECT);
        }
        if !limits.allows_connect {
            disallowed.push(CLOUD_CONNECT_SUBJECT);
        }
        if disallowed.is_empty() {
            return Ok(());
        }
        const OPERATION: &str = "Failed to revoke clients the managed policy disallows.";
        let sessions = self
            .sessions
            .list_active()
            .await
            .map_err(Error::from_session(OPERATION))?;
        let links = self
            .pairing
            .list_active()
            .await
            .map_err(Error::from_bootstrap(OPERATION))?;
        let (mut revoked_sessions, mut revoked_links) = (0usize, 0usize);
        for session in sessions {
            // The startup link also pairs browsers on this machine; only a device elsewhere goes.
            let remote_startup = !limits.allows_remote_clients
                && session.subject == INTERNAL_ADMINISTRATIVE_BOOTSTRAP_SUBJECT
                && session
                    .client
                    .ip_address
                    .as_deref()
                    .is_some_and(|ip| !is_local_loopback_host(ip));
            if disallowed.contains(&session.subject.as_str()) || remote_startup {
                self.sessions
                    .revoke(&session.session_id)
                    .await
                    .map_err(Error::from_session(OPERATION))?;
                revoked_sessions += 1;
            }
        }
        for link in links {
            // Approval codes let an agent elsewhere sign in, as plain codes do.
            let approval = !limits.allows_remote_clients
                && link.subject.starts_with(MCP_APPROVAL_SUBJECT_PREFIX);
            if disallowed.contains(&link.subject.as_str()) || approval {
                self.pairing
                    .revoke(&link.id)
                    .await
                    .map_err(Error::from_bootstrap(OPERATION))?;
                revoked_links += 1;
            }
        }
        if revoked_sessions > 0 || revoked_links > 0 {
            tracing::info!(
                revoked_sessions,
                revoked_links,
                "Revoked clients the managed policy does not allow."
            );
        }
        Ok(())
    }

    async fn verify_session(&self, token: &str) -> Result<VerifiedSession, Error> {
        self.sessions
            .verify(token)
            .await
            .map_err(Error::from_session(
                "Failed to validate session credential.",
            ))
    }

    /// A refused token is `None`; only a store failure is an error.
    async fn verify_session_if_valid(&self, token: &str) -> Result<Option<VerifiedSession>, Error> {
        match self.sessions.verify(token).await {
            Ok(session) => Ok(Some(session)),
            Err(SessionError::Invalid(_)) => Ok(None),
            Err(other) => Err(Error::from_session(
                "Failed to validate session credential.",
            )(other)),
        }
    }

    async fn authenticate_token(&self, token: &str) -> Result<AuthenticatedSession, Error> {
        let session = self.verify_session(token).await.inspect_err(|error| {
            if let Some(reason) = error.diagnostic() {
                tracing::warn!(reason, "Rejected authenticated session credential.");
            }
        })?;
        reject_mcp_client_audience(session).map(to_authenticated)
    }

    /// The dev cookie only counts when the request carries no Authorization header at all.
    fn resolve_request_credential(&self, request: &AuthRequest) -> Option<RequestCredential> {
        select_request_credential(
            request,
            self.sessions.cookie_name(),
            self.sessions.legacy_cookie_name(),
        )
        .or_else(|| {
            let dev = self.sessions.dev_auth()?;
            if request.header("authorization").is_some() {
                return None;
            }
            let token = request.cookie(&dev.cookie_name)?;
            Some(RequestCredential {
                token: token.to_owned(),
                source: CredentialSource::DevCookie,
            })
        })
    }

    async fn verify_dpop(
        &self,
        request: &AuthRequest,
        proof: Option<&str>,
        thumbprint: &str,
        access_token: &str,
    ) -> Result<(), Error> {
        let input = RequestDpopInput {
            proof,
            expected_thumbprint: Some(thumbprint),
            expected_access_token: Some(access_token),
        };
        verify_request_dpop_proof(
            request,
            &input,
            self.clock.now_millis(),
            self.secrets.as_ref(),
        )
        .await
        .map(drop)
        .map_err(Error::from_auth("Failed to record DPoP replay state."))
    }

    pub async fn authenticate_http_request(
        &self,
        request: &AuthRequest,
    ) -> Result<AuthenticatedSession, Error> {
        let dpop_token = parse_dpop_token(request);
        let credential = self
            .resolve_request_credential(request)
            .filter(|credential| !credential.token.is_empty())
            .ok_or(Error::MissingCredential)?;
        // Cookies span ports; refuse cookie-authenticated requests from other same-site origins.
        if credential.source.is_browser_cookie()
            && !is_browser_origin_allowed(request, &self.config.trusted_browser_origins)
        {
            return Err(Error::invalid(
                "Browser sessions are only accepted from the app's own origin.",
            ));
        }
        let session = self.authenticate_token(&credential.token).await?;
        match (&session.proof_key_thumbprint, dpop_token) {
            (Some(thumbprint), Some(dpop_token)) if dpop_token == credential.token => {
                self.verify_dpop(request, None, thumbprint, &dpop_token)
                    .await?;
                Ok(session)
            }
            (Some(_), _) => Err(invalid_dpop(
                "DPoP-bound access token requires DPoP authorization.",
            )),
            (None, Some(_)) => Err(invalid_dpop(
                "DPoP authorization requires a proof-bound access token.",
            )),
            (None, None) => Ok(session),
        }
    }

    /// A ticket in the query wins; without one the upgrade authenticates like any request.
    pub async fn authenticate_websocket_upgrade(
        &self,
        request: &AuthRequest,
        route: &AuthWebSocketTicketUse,
    ) -> Result<AuthenticatedSession, Error> {
        let (ticket, query_proof) = websocket_upgrade_query(request);
        let Some(ticket) = ticket.filter(|ticket| !ticket.trim().is_empty()) else {
            return self.authenticate_http_request(request).await;
        };
        let session = self
            .sessions
            .verify_websocket_token(&ticket)
            .await
            .map_err(Error::from_session(
                "Failed to validate session credential.",
            ))
            .and_then(reject_mcp_client_audience)?;
        if let Some(audience) = session
            .audience
            .as_ref()
            .filter(|audience| *audience != route)
        {
            return Err(Error::invalid(format!(
                "WebSocket ticket was issued for the {} route.",
                audience.as_str()
            )));
        }
        if let Some(thumbprint) = session
            .proof_key_thumbprint
            .as_deref()
            .filter(|jkt| !jkt.is_empty())
        {
            // The proof hashes the ticket, and consuming its jti stops a replay after first use.
            let proof = request
                .header("dpop")
                .map(str::to_owned)
                .or(query_proof)
                .filter(|proof| !proof.is_empty())
                .ok_or_else(|| {
                    invalid_dpop("DPoP-bound WebSocket ticket requires a DPoP proof.")
                })?;
            self.verify_dpop(request, Some(&proof), thumbprint, &ticket)
                .await?;
        }
        Ok(to_authenticated(session))
    }

    pub async fn session_state(&self, request: &AuthRequest) -> Result<AuthSessionState, Error> {
        let auth = self.config.descriptor.clone();
        match self.authenticate_http_request(request).await {
            Ok(session) => {
                let (scopes, permissions) = auth_scope_response(&session.scopes);
                Ok(AuthSessionState {
                    authenticated: true,
                    auth,
                    scopes: Some(scopes),
                    permissions: Some(permissions),
                    session_method: Some(session.method),
                    session_id: Some(session.session_id),
                    expires_at: session.expires_at.map(format_iso),
                })
            }
            Err(error) if error.is_credential_error() => Ok(AuthSessionState {
                authenticated: false,
                auth,
                scopes: None,
                permissions: None,
                session_method: None,
                session_id: None,
                expires_at: None,
            }),
            Err(error) => Err(error),
        }
    }

    /// Runs `issue` under the trust lock unless "revoke all others" ran since `since`.
    async fn issue_unless_others_revoked_since(
        &self,
        since: u64,
        input: IssueSessionInput,
        operation: &'static str,
    ) -> Result<IssuedSession, Error> {
        let _turn = self.connect_trust_lock.lock().await;
        if self.other_session_revocation_count() != since {
            return Err(Error::invalid(
                "All other sessions were revoked before this one was issued.",
            ));
        }
        self.sessions
            .issue(input)
            .await
            .map_err(Error::from_session(operation))
    }

    pub async fn create_browser_session(
        &self,
        credential: &str,
        request_metadata: AuthClientMetadata,
        previous_session_token: Option<&str>,
    ) -> Result<BrowserSessionExchange, Error> {
        let browser_response = |scopes: &[Scope], method, expires_at| {
            let (scopes, permissions) = auth_scope_response(scopes);
            AuthBrowserSessionResult {
                authenticated: true,
                scopes,
                permissions: Some(permissions),
                session_method: method,
                expires_at: format_iso(expires_at),
            }
        };
        if let Some(dev) = self
            .sessions
            .dev_auth()
            .filter(|dev| dev.matches(credential))
        {
            let session = self.verify_session(credential).await?;
            return Ok(BrowserSessionExchange {
                response: browser_response(
                    &session.scopes,
                    session.method,
                    self.clock.now_millis() + 30 * DAY_MS,
                ),
                session_token: credential.to_owned(),
                cookie_name: Some(dev.cookie_name.clone()),
                expire_normal_cookie: true,
            });
        }
        let revocations_at_start = self.other_session_revocation_count();
        let previous = match previous_session_token {
            Some(token) => self.verify_session_if_valid(token).await?,
            None => None,
        };
        let grant = self
            .pairing
            .consume(credential, ConsumeInput::default())
            .await
            .map_err(|error| match error {
                // Nothing records a browser's request, so it is just refused.
                BootstrapCredentialError::Invalid(invalid) => Error::invalid(invalid.to_string()),
                BootstrapCredentialError::ScopeNotGranted => Error::invalid(error.to_string()),
                other => Error::from_bootstrap("Failed to validate bootstrap credential.")(other),
            })?;
        let session = self
            .issue_unless_others_revoked_since(
                revocations_at_start,
                IssueSessionInput {
                    method: Some(ServerAuthSessionMethod::BrowserSessionCookie),
                    subject: Some(grant.subject),
                    scopes: Some(grant.scopes),
                    replace_session_id: previous
                        .filter(|previous| {
                            previous.method == ServerAuthSessionMethod::BrowserSessionCookie
                        })
                        .map(|previous| previous.session_id),
                    client: Some(with_label(request_metadata, grant.label)),
                    ..Default::default()
                },
                "Failed to issue authenticated session.",
            )
            .await?;
        Ok(BrowserSessionExchange {
            response: browser_response(&session.scopes, session.method, session.expires_at),
            session_token: session.token,
            cookie_name: None,
            expire_normal_cookie: false,
        })
    }

    async fn record_connect_request(
        &self,
        pairing_link_id: &str,
        client: Option<AuthClientMetadata>,
    ) -> Result<(), Error> {
        match client {
            None => Ok(()),
            Some(client) => self
                .pairing
                .record_connect_request_client(pairing_link_id, client)
                .await
                .map_err(Error::from_bootstrap(
                    "Failed to update T3 Connect devices.",
                )),
        }
    }

    async fn resolve_bootstrap_grant(
        &self,
        credential: &str,
        input: ConsumeInput,
        request_metadata: Option<AuthClientMetadata>,
    ) -> Result<ResolvedGrant, Error> {
        if !self
            .sessions
            .dev_auth()
            .is_some_and(|dev| dev.matches(credential))
        {
            return match self.pairing.consume(credential, input).await {
                Ok(grant) => Ok(ResolvedGrant {
                    method: GrantMethod::Bootstrap(grant.method),
                    scopes: grant.scopes,
                    subject: grant.subject,
                    label: grant.label,
                }),
                Err(BootstrapCredentialError::Invalid(
                    BootstrapCredentialInvalid::ConnectApprovalPending { pairing_link_id },
                )) => {
                    // Approvers see who is asking.
                    self.record_connect_request(&pairing_link_id, request_metadata)
                        .await?;
                    Err(Error::ConnectApprovalPending)
                }
                Err(other) => Err(Error::from_bootstrap(
                    "Failed to validate bootstrap credential.",
                )(other)),
            };
        }
        let session = self.verify_session(credential).await?;
        if input
            .required_scopes
            .is_some_and(|required| !required.iter().all(|scope| session.scopes.contains(scope)))
        {
            return Err(Error::ScopeNotGranted);
        }
        Ok(ResolvedGrant {
            method: GrantMethod::ReusableDevToken,
            scopes: session.scopes,
            subject: "reusable-dev-token-child".to_owned(),
            label: None,
        })
    }

    fn to_access_token_result(&self, session: IssuedSession) -> AuthAccessTokenResult {
        let bound = session
            .proof_key_thumbprint
            .as_deref()
            .is_some_and(|jkt| !jkt.is_empty());
        AuthAccessTokenResult {
            issued_token_type: Default::default(),
            token_type: if bound { "DPoP" } else { "Bearer" }.into(),
            expires_in: ((session.expires_at - self.clock.now_millis()).div_euclid(1_000)).max(0)
                as f64,
            scope: encode_oauth_scope(&session.scopes),
            access_token: session.token,
        }
    }

    /// Trades a renewable DPoP token for a fresh one. `consume_proof` records the caller's
    /// proof and runs only once the session is known to be renewable.
    pub async fn renew_access_token<F>(
        &self,
        access_token: &str,
        proof_key_thumbprint: &str,
        consume_proof: F,
    ) -> Result<AuthAccessTokenResult, Error>
    where
        F: std::future::Future<Output = Result<(), AuthError>>,
    {
        let session = self
            .sessions
            .renew(
                access_token,
                proof_key_thumbprint,
                RENEWABLE_ACCESS_TOKEN_TTL_MS,
                RENEWABLE_SESSION_WINDOW_MS,
                consume_proof,
            )
            .await
            .map_err(Error::from_session(
                "Failed to validate session credential.",
            ))?;
        Ok(self.to_access_token_result(session))
    }

    pub async fn exchange_bootstrap_credential_for_access_token(
        &self,
        credential: &str,
        requested_scopes: Option<Vec<Scope>>,
        request_metadata: AuthClientMetadata,
        input: ExchangeInput,
    ) -> Result<AuthAccessTokenResult, Error> {
        let revocations_at_start = self.other_session_revocation_count();
        let proof_key = input
            .proof_key_thumbprint
            .clone()
            .filter(|jkt| !jkt.is_empty());
        // A proof-key exchange holds the lock from before it spends its credential.
        let turn = match proof_key {
            Some(_) => Some(self.connect_trust_lock.lock().await),
            None => None,
        };
        let grant = self
            .resolve_bootstrap_grant(
                credential,
                ConsumeInput {
                    proof_key_thumbprint: proof_key.clone(),
                    requested_scopes: requested_scopes.clone(),
                    required_scopes: input.required_scopes,
                    allowed_subject: input.allowed_subject,
                },
                Some(request_metadata.clone()),
            )
            .await?;
        // Every T3 Connect key that gets in is remembered, so turning approval on later keeps
        // the devices already in use and lists them for review.
        if let (CLOUD_CONNECT_SUBJECT, Some(thumbprint)) = (grant.subject.as_str(), &proof_key) {
            self.pairing
                .trust_connect_device(thumbprint, request_metadata.clone())
                .await
                .map_err(Error::from_bootstrap(
                    "Failed to update T3 Connect devices.",
                ))?;
        }
        let granted: Vec<Scope> = match requested_scopes {
            None => grant.scopes.clone(),
            Some(requested) => {
                let mut granted = Vec::new();
                for scope in requested {
                    if grant.scopes.contains(&scope) && !granted.contains(&scope) {
                        granted.push(scope);
                    }
                }
                granted
            }
        };
        if granted.is_empty() {
            return Err(Error::ScopeNotGranted);
        }
        // Only plain pairing links renew. T3 Connect, CLI, desktop and peer sessions keep their
        // own lifetimes, so unlinking Connect or rotating a credential still cuts off.
        let renewable = proof_key.is_some()
            && grant.method == GrantMethod::Bootstrap(ServerAuthBootstrapMethod::OneTimeToken)
            && grant.subject == PAIRING_LINK_SUBJECT;
        let issue = IssueSessionInput {
            method: Some(if proof_key.is_some() {
                ServerAuthSessionMethod::DpopAccessToken
            } else {
                ServerAuthSessionMethod::BearerAccessToken
            }),
            subject: Some(grant.subject),
            scopes: Some(granted),
            ttl_ms: proof_key.as_ref().map(|_| RENEWABLE_ACCESS_TOKEN_TTL_MS),
            proof_key_thumbprint: proof_key,
            renewal_window_ms: renewable.then_some(RENEWABLE_SESSION_WINDOW_MS),
            replace_active_for_subject_and_method: grant.method
                == GrantMethod::Bootstrap(ServerAuthBootstrapMethod::DesktopBootstrap),
            client: Some(with_label(request_metadata, grant.label)),
            ..Default::default()
        };
        const OPERATION: &str = "Failed to issue authenticated access token.";
        let session = match turn {
            Some(_turn) => self
                .sessions
                .issue(issue)
                .await
                .map_err(Error::from_session(OPERATION))?,
            None => {
                self.issue_unless_others_revoked_since(revocations_at_start, issue, OPERATION)
                    .await?
            }
        };
        Ok(self.to_access_token_result(session))
    }

    async fn issue_pairing_link(
        &self,
        input: CreatePairingLink,
    ) -> Result<IssuedPairingLink, Error> {
        let created_at = self.clock.now_millis();
        let scopes = input.scopes.unwrap_or_else(standard_client_scopes);
        let subject = input
            .subject
            .unwrap_or_else(|| PAIRING_LINK_SUBJECT.to_owned());
        let issued = self
            .pairing
            .issue_one_time_token(IssueOneTimeToken {
                ttl_ms: input.ttl_ms,
                scopes: Some(scopes.clone()),
                subject: Some(subject.clone()),
                label: input.label,
                proof_key_thumbprint: input.proof_key_thumbprint,
                purpose: input.startup.then_some(IssuePurpose::Startup),
                mcp_approval: input.mcp_approval,
                requires_connect_approval: input.requires_connect_approval,
            })
            .await
            .map_err(Error::from_bootstrap("Failed to create pairing link."))?;
        Ok(IssuedPairingLink {
            id: issued.id,
            credential: issued.credential,
            scopes,
            subject,
            label: issued.label,
            created_at,
            expires_at: issued.expires_at,
        })
    }

    pub async fn create_pairing_link(
        &self,
        input: CreatePairingLink,
    ) -> Result<IssuedPairingLink, Error> {
        if !input.startup && !self.config.managed.allows_remote_clients {
            return Err(Error::RemoteClientsRefused(
                "so this server cannot create pairing links",
            ));
        }
        self.issue_pairing_link(input).await
    }

    /// Active links newest first. Internal startup links and agent approval codes stay hidden
    /// unless `exclude_subjects` says otherwise.
    pub async fn list_pairing_links(
        &self,
        exclude_subjects: Option<&[&str]>,
    ) -> Result<Vec<AuthPairingLink>, Error> {
        let excluded = exclude_subjects.unwrap_or(&[INTERNAL_ADMINISTRATIVE_BOOTSTRAP_SUBJECT]);
        let mut links: Vec<AuthPairingLink> = self
            .pairing
            .list_active()
            .await
            .map_err(Error::from_bootstrap("Failed to list pairing links."))?
            .into_iter()
            .filter(|link| {
                !excluded.contains(&link.subject.as_str())
                    && !link.subject.starts_with(MCP_APPROVAL_SUBJECT_PREFIX)
            })
            .map(|mut link| {
                let (scopes, permissions) = auth_scope_response(&link.scopes);
                link.scopes = scopes;
                link.permissions = Some(permissions);
                link
            })
            .collect();
        links.sort_by(|left, right| right.created_at.cmp(&left.created_at));
        Ok(links)
    }

    pub async fn revoke_pairing_link(&self, id: &str) -> Result<bool, Error> {
        self.pairing
            .revoke(id)
            .await
            .map_err(Error::from_bootstrap("Failed to revoke pairing link."))
    }

    /// The credential T3 Connect hands a device. A device that must wait for approval gets
    /// the request it already has rather than a second one.
    pub async fn issue_connect_credential(
        &self,
        proof_key_thumbprint: &str,
        require_approval: bool,
    ) -> Result<(String, EpochMillis), Error> {
        const OPERATION: &str = "Failed to update T3 Connect devices.";
        let _turn = self.connect_trust_lock.lock().await;
        let must_wait = require_approval
            && !self
                .pairing
                .is_connect_device_trusted(proof_key_thumbprint)
                .await
                .map_err(Error::from_bootstrap(OPERATION))?;
        if must_wait {
            let pending = self
                .pairing
                .find_pending_connect(proof_key_thumbprint)
                .await
                .map_err(Error::from_bootstrap(OPERATION))?;
            if let Some(pending) = pending {
                return Ok((pending.credential, pending.expires_at));
            }
        }
        let issued = self
            .create_pairing_link(CreatePairingLink {
                scopes: Some(standard_client_scopes()),
                subject: Some(CLOUD_CONNECT_SUBJECT.to_owned()),
                ttl_ms: Some(if must_wait {
                    10 * MINUTE_MS
                } else {
                    2 * MINUTE_MS
                }),
                label: Some("T3 Connect".to_owned()),
                proof_key_thumbprint: Some(proof_key_thumbprint.to_owned()),
                requires_connect_approval: must_wait,
                ..Default::default()
            })
            .await?;
        Ok((issued.credential, issued.expires_at))
    }

    pub async fn approve_connect_device(&self, pairing_link_id: &str) -> Result<bool, Error> {
        self.pairing
            .approve_connect_request(pairing_link_id)
            .await
            .map_err(Error::from_bootstrap(
                "Failed to update T3 Connect devices.",
            ))
    }

    /// Ids of waiting requests whose device shows `verification_code`.
    pub async fn connect_requests_showing_code(
        &self,
        verification_code: &str,
    ) -> Result<Vec<String>, Error> {
        let wanted = normalize_verification_code(verification_code);
        let links = self
            .pairing
            .list_active()
            .await
            .map_err(Error::from_bootstrap("Failed to list pairing links."))?;
        Ok(links
            .into_iter()
            .filter(|link| {
                link.connect_device_request.as_ref().is_some_and(|request| {
                    normalize_verification_code(&request.verification_code) == wanted
                })
            })
            .map(|link| link.id)
            .collect())
    }

    pub async fn list_connect_devices(&self) -> Result<Vec<AuthConnectDevice>, Error> {
        self.pairing
            .list_connect_devices()
            .await
            .map_err(Error::from_bootstrap(
                "Failed to update T3 Connect devices.",
            ))
    }

    pub async fn connect_devices_showing_code(
        &self,
        verification_code: &str,
    ) -> Result<Vec<AuthConnectDevice>, Error> {
        let wanted = normalize_verification_code(verification_code);
        let mut devices = self.list_connect_devices().await?;
        devices.retain(|device| normalize_verification_code(&device.verification_code) == wanted);
        Ok(devices)
    }

    async fn revoke_connect_device_locked(
        &self,
        proof_key_thumbprint: &str,
    ) -> Result<bool, Error> {
        let removed = self
            .pairing
            .revoke_connect_device(proof_key_thumbprint)
            .await
            .map_err(Error::from_bootstrap(
                "Failed to update T3 Connect devices.",
            ))?;
        let revoked = self
            .sessions
            .revoke_by_proof_key(proof_key_thumbprint)
            .await
            .map_err(Error::from_session("Failed to revoke session."))?;
        Ok(removed || revoked > 0)
    }

    /// Forgets a device key and ends every session bound to it.
    pub async fn revoke_connect_device(&self, proof_key_thumbprint: &str) -> Result<bool, Error> {
        let _turn = self.connect_trust_lock.lock().await;
        self.revoke_connect_device_locked(proof_key_thumbprint)
            .await
    }

    pub async fn issue_session(
        &self,
        input: IssueBearerSession,
    ) -> Result<IssuedBearerSession, Error> {
        let subject = input
            .subject
            .unwrap_or_else(|| DEFAULT_SESSION_SUBJECT.to_owned());
        let issued = self
            .sessions
            .issue(IssueSessionInput {
                subject: Some(subject.clone()),
                method: Some(ServerAuthSessionMethod::BearerAccessToken),
                scopes: Some(input.scopes.unwrap_or_else(standard_client_scopes)),
                client: Some(bot_client(input.label.filter(|label| !label.is_empty()))),
                ttl_ms: input.ttl_ms,
                ..Default::default()
            })
            .await
            .map_err(Error::from_session("Failed to issue session token."))?;
        Ok(IssuedBearerSession {
            session_id: issued.session_id,
            token: issued.token,
            scopes: issued.scopes,
            subject,
            client: issued.client,
            expires_at: issued.expires_at,
        })
    }

    /// Sessions that can manage access first, then connected ones, then newest.
    pub async fn list_sessions(&self) -> Result<Vec<AuthClientSession>, Error> {
        let mut sessions = self
            .sessions
            .list_active()
            .await
            .map_err(Error::from_session("Failed to list sessions."))?;
        sessions.sort_by(|left, right| {
            let manages =
                |session: &AuthClientSession| session.scopes.contains(&Scope::AccessWrite);
            manages(right)
                .cmp(&manages(left))
                .then(right.connected.cmp(&left.connected))
                .then(right.issued_at.cmp(&left.issued_at))
        });
        Ok(sessions)
    }

    pub async fn revoke_session(&self, session_id: &AuthSessionId) -> Result<bool, Error> {
        self.sessions
            .revoke(session_id)
            .await
            .map_err(Error::from_session("Failed to revoke session."))
    }

    pub async fn list_client_sessions(
        &self,
        current: &AuthSessionId,
    ) -> Result<Vec<AuthClientSession>, Error> {
        let mut sessions = self.list_sessions().await?;
        for session in &mut sessions {
            let (scopes, permissions) = auth_scope_response(&session.scopes);
            session.scopes = scopes;
            session.permissions = Some(permissions);
            session.current = session.session_id == *current;
        }
        Ok(sessions)
    }

    async fn proof_key_of(&self, session_id: &AuthSessionId) -> Result<Option<String>, Error> {
        self.sessions
            .proof_key_thumbprint_of(session_id)
            .await
            .map_err(Error::from_session("Failed to revoke session."))
    }

    /// Ends a client: a session bound to a device key takes the whole device with it.
    pub async fn revoke_client(&self, session_id: &AuthSessionId) -> Result<bool, Error> {
        match self.proof_key_of(session_id).await? {
            Some(thumbprint) => self.revoke_connect_device(&thumbprint).await,
            None => self.revoke_session(session_id).await,
        }
    }

    pub async fn revoke_client_session(
        &self,
        current: &AuthSessionId,
        target: &AuthSessionId,
    ) -> Result<bool, Error> {
        if current == target {
            return Err(Error::ForbiddenOperation);
        }
        // A sibling session on the caller's own device key ends alone, or the caller would go too.
        let target_key = self.proof_key_of(target).await?;
        if target_key.is_some() && self.proof_key_of(current).await? == target_key {
            return self.revoke_session(target).await;
        }
        self.revoke_client(target).await
    }

    pub async fn revoke_other_client_sessions(
        &self,
        current: &AuthSessionId,
    ) -> Result<usize, Error> {
        const OPERATION: &str = "Failed to revoke other sessions.";
        let current_key = self
            .sessions
            .proof_key_thumbprint_of(current)
            .await
            .map_err(Error::from_session(OPERATION))?;
        let _turn = self.connect_trust_lock.lock().await;
        let result = async {
            self.pairing
                .revoke_connect_devices_except(current_key.as_deref())
                .await
                .map_err(Error::from_bootstrap(
                    "Failed to update T3 Connect devices.",
                ))?;
            self.sessions
                .revoke_all_except(current)
                .await
                .map_err(Error::from_session(OPERATION))
        }
        .await;
        self.other_session_revocations
            .fetch_add(1, Ordering::SeqCst);
        result
    }

    pub async fn issue_pairing_credential(
        &self,
        input: IssuePairingCredential,
    ) -> Result<AuthPairingCredentialResult, Error> {
        let peer_access = input.access.clone().filter(|_| input.peer_link);
        let issued = self
            .create_pairing_link(CreatePairingLink {
                scopes: Some(match &input.access {
                    Some(access) => mcp_client_scopes(access),
                    None => input.scopes.unwrap_or_else(standard_client_scopes),
                }),
                subject: peer_access
                    .as_ref()
                    .map(|access| format!("{PEER_LINK_PAIRING_SUBJECT_PREFIX}{}", access.as_str())),
                label: input.label,
                mcp_approval: input.access.clone().filter(|_| !input.peer_link),
                ..Default::default()
            })
            .await?;
        Ok(AuthPairingCredentialResult {
            id: issued.id,
            credential: issued.credential,
            label: issued.label,
            expires_at: format_iso(issued.expires_at),
            purpose: peer_access.is_some().then(Default::default),
            access: input.access,
        })
    }

    /// The link printed at startup. A dev server with a reusable token hands that out instead.
    pub async fn issue_startup_pairing_credential(
        &self,
    ) -> Result<AuthPairingCredentialResult, Error> {
        if let Some(dev) = self.sessions.dev_auth() {
            match self.sessions.verify(dev.credential()).await {
                Ok(session) => {
                    return Ok(AuthPairingCredentialResult {
                        id: session.session_id.to_string(),
                        credential: dev.credential().to_owned(),
                        label: Some("Reusable dev token".to_owned()),
                        expires_at: format_iso(
                            session
                                .expires_at
                                .unwrap_or(REUSABLE_DEV_SESSION_EXPIRES_AT),
                        ),
                        purpose: None,
                        access: None,
                    })
                }
                Err(SessionError::Invalid(_)) => {}
                Err(other) => {
                    return Err(Error::from_session("Failed to create pairing link.")(other))
                }
            }
        }
        let issued = self
            .issue_pairing_link(CreatePairingLink {
                scopes: Some(administrative_client_scopes()),
                subject: Some(INTERNAL_ADMINISTRATIVE_BOOTSTRAP_SUBJECT.to_owned()),
                startup: true,
                ..Default::default()
            })
            .await?;
        Ok(AuthPairingCredentialResult {
            id: issued.id,
            credential: issued.credential,
            label: issued.label,
            expires_at: format_iso(issued.expires_at),
            purpose: None,
            access: None,
        })
    }

    /// `<base>/pair#token=…`: the fragment keeps the credential out of server logs.
    pub async fn issue_startup_pairing_url(&self, base_url: &str) -> Result<String, Error> {
        let mut url = Url::parse(base_url)
            .map_err(|error| Error::internal("Failed to create pairing link.")(Box::new(error)))?;
        let issued = self.issue_startup_pairing_credential().await?;
        url.set_path("/pair");
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(name, _)| name != "token")
            .map(|(n, v)| (n.into_owned(), v.into_owned()))
            .collect();
        if kept.is_empty() {
            url.set_query(None);
        } else {
            url.query_pairs_mut().clear().extend_pairs(kept);
        }
        let fragment = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("token", &issued.credential)
            .finish();
        url.set_fragment(Some(&fragment));
        Ok(url.to_string())
    }

    pub fn issue_websocket_ticket(
        &self,
        session: &AuthenticatedSession,
        route: Option<AuthWebSocketTicketUse>,
    ) -> Result<AuthWebSocketTicketResult, Error> {
        // Only the RPC socket carries a proof; other routes take the ticket alone.
        let proof_key_thumbprint = match route {
            Some(AuthWebSocketTicketUse::Rpc) => session.proof_key_thumbprint.clone(),
            _ => None,
        };
        let issued = self
            .sessions
            .issue_websocket_token(
                &session.session_id,
                WebSocketTokenInput {
                    ttl_ms: None,
                    audience: route,
                    proof_key_thumbprint,
                },
            )
            .map_err(Error::from_session("Failed to issue websocket token."))?;
        Ok(AuthWebSocketTicketResult {
            ticket: issued.token,
            expires_at: format_iso(issued.expires_at),
        })
    }

    /// The expiry of a verified peer link session, moved out when this use finds it a step short.
    async fn renew_peer_link_session(
        &self,
        session_id: &AuthSessionId,
        expires_at: EpochMillis,
    ) -> Result<EpochMillis, Error> {
        let renewed = self.clock.now_millis() + MCP_CLIENT_SESSION_TTL_MS;
        if (renewed - expires_at).abs() < PEER_LINK_RENEWAL_STEP_MS {
            return Ok(expires_at);
        }
        self.sessions
            .extend(session_id, renewed, PEER_LINK_RENEWAL_STEP_MS)
            .await
            .map_err(Error::from_session(
                "Failed to validate session credential.",
            ))?
            // A revoke can land between the verification and the update.
            .ok_or_else(|| {
                Error::invalid("The peer link session ended before it could be renewed.")
            })
    }

    /// Authenticates `/mcp`: only Bearer tokens of MCP client sessions are accepted there.
    pub async fn authenticate_mcp_client(
        &self,
        request: &AuthRequest,
    ) -> Result<McpClientSession, Error> {
        let token = parse_bearer_token(request).ok_or(Error::MissingCredential)?;
        let session = self.verify_session(&token).await?;
        if session.subject != MCP_CLIENT_SUBJECT
            || session.method != ServerAuthSessionMethod::BearerAccessToken
        {
            return Err(Error::invalid(
                "Only MCP client sessions are accepted here.",
            ));
        }
        let access = if session.scopes.contains(&Scope::OrchestrationOperate) {
            match &session.runtime_mode_ceiling {
                Some(ceiling) => AuthMcpClientAccess::from(ceiling.as_str()),
                None => AuthMcpClientAccess::ApprovalRequired,
            }
        } else {
            AuthMcpClientAccess::ReadOnly
        };
        let link_expires_at = match session.expires_at {
            Some(expires_at) if session.peer_link => Some(
                self.renew_peer_link_session(&session.session_id, expires_at)
                    .await?,
            ),
            _ => None,
        };
        Ok(McpClientSession {
            session_id: session.session_id,
            label: session
                .client
                .label
                .unwrap_or_else(|| "MCP client".to_owned()),
            access,
            peer_link: session.peer_link,
            link_expires_at,
        })
    }

    /// Revokes the session behind an MCP client token; any other token is left alone.
    pub async fn revoke_mcp_client_token(&self, token: &str) -> Result<bool, Error> {
        match self.verify_session_if_valid(token).await? {
            Some(session)
                if session.subject == MCP_CLIENT_SUBJECT
                    && session.method == ServerAuthSessionMethod::BearerAccessToken =>
            {
                self.revoke_session(&session.session_id).await
            }
            _ => Ok(false),
        }
    }

    pub async fn issue_mcp_client_session(
        &self,
        input: IssueMcpClientSession,
    ) -> Result<IssuedMcpClientSession, Error> {
        const OPERATION: &str = "Failed to issue session token.";
        let mut client = input.client;
        client.label = Some(input.label);
        client.device_type = AuthClientMetadataDeviceType::Bot;
        let issue = IssueSessionInput {
            subject: Some(MCP_CLIENT_SUBJECT.to_owned()),
            method: Some(ServerAuthSessionMethod::BearerAccessToken),
            scopes: Some(mcp_client_scopes(&input.access)),
            ttl_ms: Some(MCP_CLIENT_SESSION_TTL_MS),
            runtime_mode_ceiling: (input.access != AuthMcpClientAccess::ReadOnly)
                .then(|| RuntimeMode::from(input.access.as_str())),
            peer_link: input.peer_link,
            client: Some(client),
            ..Default::default()
        };
        let issued = match input.approved_at_revocation_count {
            Some(since) => {
                self.issue_unless_others_revoked_since(since, issue, OPERATION)
                    .await?
            }
            None => self
                .sessions
                .issue(issue)
                .await
                .map_err(Error::from_session(OPERATION))?,
        };
        Ok(IssuedMcpClientSession {
            session_id: issued.session_id,
            token: issued.token,
            expires_at: issued.expires_at,
        })
    }

    /// Spends a code that approves an agent sign-in and returns the level it grants.
    pub async fn consume_mcp_approval_code(
        &self,
        code: &str,
        access: &AuthMcpClientAccess,
        peer_link: bool,
    ) -> Result<AuthMcpClientAccess, Error> {
        let prefix = if peer_link {
            PEER_LINK_PAIRING_SUBJECT_PREFIX
        } else {
            MCP_APPROVAL_SUBJECT_PREFIX
        };
        let grant = self
            .resolve_bootstrap_grant(
                code.trim(),
                ConsumeInput {
                    required_scopes: Some(mcp_client_scopes(access)),
                    allowed_subject: Some(format!("{prefix}{}", access.as_str())),
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|error| match error {
                Error::InvalidCredential(_) | Error::ConnectApprovalPending => {
                    Error::McpApprovalCode(McpApprovalCodeFailure::UnknownOrUsed)
                }
                Error::ScopeNotGranted => {
                    Error::McpApprovalCode(McpApprovalCodeFailure::InsufficientScope)
                }
                other => other,
            })?;
        match grant.method {
            GrantMethod::Bootstrap(ServerAuthBootstrapMethod::OneTimeToken)
            | GrantMethod::ReusableDevToken => {
                Ok(mcp_approval_level(&grant.subject).unwrap_or_else(|| access.clone()))
            }
            _ => Err(Error::McpApprovalCode(
                McpApprovalCodeFailure::NotAPairingCode,
            )),
        }
    }
}
