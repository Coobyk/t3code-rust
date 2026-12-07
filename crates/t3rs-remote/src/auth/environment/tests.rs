use std::sync::Arc;

use t3rs_contracts::{
    AuthEnvironmentScope as Scope, AuthMcpClientAccess, AuthWebSocketTicketUse,
    ServerAuthSessionMethod,
};

use super::*;
use crate::auth::dev_auth::resolve_reusable_dev_auth;
use crate::auth::dpop::DpopKey;
use crate::auth::pairing::store::{PairingGrantConfig, PairingGrantStore};
use crate::auth::pairing::MemoryPairingRepository;
use crate::auth::policy::auth_descriptor;
use crate::auth::request::AuthRequest;
use crate::auth::scopes::{administrative_client_scopes, standard_client_scopes};
use crate::auth::secret_store::MemorySecretStore;
use crate::auth::session::store::{SessionStore, SessionStoreConfig};
use crate::auth::session::MemoryAuthSessionRepository;
use crate::auth::utils::{default_client_metadata, ServerMode, SessionCookieInput};
use crate::time::{ManualClock, DAY_MS, HOUR_MS, MINUTE_MS};

const NOW: i64 = 1_700_000_000_000;
const COOKIE: &str = "t3_session_1";
const API: &str = "https://env.example/api/auth/session";

struct Fixture {
    auth: EnvironmentAuth,
    clock: ManualClock,
    sessions: Arc<MemoryAuthSessionRepository>,
    links: Arc<MemoryPairingRepository>,
    secrets: Arc<MemorySecretStore>,
}

#[derive(Default)]
struct Options {
    dev_token: Option<&'static str>,
    managed: ManagedLimits,
}

async fn build(
    options: &Options,
    clock: &ManualClock,
    sessions: Arc<MemoryAuthSessionRepository>,
    links: Arc<MemoryPairingRepository>,
    secrets: Arc<MemorySecretStore>,
) -> EnvironmentAuth {
    let session_store = SessionStore::new(
        SessionStoreConfig {
            cookie_name: COOKIE.into(),
            legacy_cookie_name: Some("t3_session".into()),
            dev_auth: resolve_reusable_dev_auth(ServerMode::Web, true, options.dev_token),
        },
        secrets.as_ref(),
        sessions,
        Arc::new(clock.clone()),
    )
    .await
    .unwrap();
    let pairing = PairingGrantStore::new(
        PairingGrantConfig::default(),
        links,
        Arc::new(clock.clone()),
    );
    let descriptor = auth_descriptor(&SessionCookieInput {
        mode: ServerMode::Web,
        port: 1,
        host: Some("0.0.0.0"),
        instance_key: "instance",
        environment_id: "environment",
        development: false,
    });
    EnvironmentAuth::new(
        EnvironmentAuthConfig {
            descriptor,
            trusted_browser_origins: DESKTOP_RENDERER_ORIGINS
                .iter()
                .map(|origin| (*origin).to_owned())
                .collect(),
            managed: options.managed,
        },
        Arc::new(session_store),
        Arc::new(pairing),
        secrets,
        Arc::new(clock.clone()),
    )
    .await
    .unwrap()
}

async fn fixture_with(options: Options) -> Fixture {
    let clock = ManualClock::new(NOW);
    let sessions = Arc::new(MemoryAuthSessionRepository::new());
    let links = Arc::new(MemoryPairingRepository::new());
    let secrets = Arc::new(MemorySecretStore::new());
    let auth = build(
        &options,
        &clock,
        sessions.clone(),
        links.clone(),
        secrets.clone(),
    )
    .await;
    Fixture {
        auth,
        clock,
        sessions,
        links,
        secrets,
    }
}

async fn fixture() -> Fixture {
    fixture_with(Options::default()).await
}

fn get() -> AuthRequest {
    AuthRequest::new("GET", API)
}

fn diagnostic<T: std::fmt::Debug>(result: Result<T, EnvironmentAuthError>) -> String {
    match result {
        Err(EnvironmentAuthError::InvalidCredential(invalid)) => invalid.diagnostic,
        other => panic!("expected an invalid credential, got {other:?}"),
    }
}

impl Fixture {
    async fn pairing_code(&self) -> String {
        self.auth
            .create_pairing_link(CreatePairingLink::default())
            .await
            .unwrap()
            .credential
    }

    async fn bearer(&self) -> String {
        self.auth
            .issue_session(IssueBearerSession::default())
            .await
            .unwrap()
            .token
    }

    async fn browser_cookie(&self) -> String {
        let code = self.pairing_code().await;
        self.auth
            .create_browser_session(&code, default_client_metadata(), None)
            .await
            .unwrap()
            .session_token
    }

    async fn dpop_token(&self, key: &DpopKey) -> String {
        let code = self.pairing_code().await;
        self.auth
            .exchange_bootstrap_credential_for_access_token(
                &code,
                None,
                default_client_metadata(),
                ExchangeInput {
                    proof_key_thumbprint: Some(key.thumbprint()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .access_token
    }
}

#[tokio::test]
async fn a_request_without_a_credential_is_missing_not_invalid() {
    let f = fixture().await;
    assert!(matches!(
        f.auth.authenticate_http_request(&get()).await,
        Err(EnvironmentAuthError::MissingCredential)
    ));
    let state = f.auth.session_state(&get()).await.unwrap();
    assert!(!state.authenticated);
    assert!(state.scopes.is_none());
}

#[tokio::test]
async fn the_session_cookie_wins_over_bearer_and_the_legacy_cookie_comes_last() {
    let f = fixture().await;
    let cookie = f.browser_cookie().await;
    let bearer = f.bearer().await;
    let cookie_id = f
        .auth
        .authenticate_http_request(&get().with_cookie(COOKIE, &cookie))
        .await
        .unwrap()
        .session_id;
    let bearer_request = get().with_header("Authorization", format!("bearer {bearer}"));
    let bearer_id = f
        .auth
        .authenticate_http_request(&bearer_request)
        .await
        .unwrap()
        .session_id;
    assert_ne!(cookie_id, bearer_id);

    let both = bearer_request.clone().with_cookie(COOKIE, &cookie);
    assert_eq!(
        f.auth
            .authenticate_http_request(&both)
            .await
            .unwrap()
            .session_id,
        cookie_id
    );
    let legacy_and_bearer = bearer_request.with_cookie("t3_session", &cookie);
    assert_eq!(
        f.auth
            .authenticate_http_request(&legacy_and_bearer)
            .await
            .unwrap()
            .session_id,
        bearer_id
    );
    let legacy_only = get().with_cookie("t3_session", &cookie);
    assert_eq!(
        f.auth
            .authenticate_http_request(&legacy_only)
            .await
            .unwrap()
            .session_id,
        cookie_id
    );
    // A bad cookie is refused rather than skipped for the valid bearer behind it.
    let bad_cookie = get()
        .with_cookie(COOKIE, "garbage")
        .with_header("authorization", format!("Bearer {bearer}"));
    assert_eq!(
        diagnostic(f.auth.authenticate_http_request(&bad_cookie).await),
        "Malformed session token."
    );
}

#[tokio::test]
async fn cookies_are_only_accepted_from_the_apps_own_origin() {
    let f = fixture().await;
    let cookie = f.browser_cookie().await;
    let request = || {
        get()
            .with_cookie(COOKIE, &cookie)
            .with_header("host", "env.example")
    };
    let from = |origin: &str| request().with_header("origin", origin);
    assert!(f
        .auth
        .authenticate_http_request(&from("https://env.example"))
        .await
        .is_ok());
    assert!(f
        .auth
        .authenticate_http_request(&from("t3code://app"))
        .await
        .is_ok());
    assert!(f
        .auth
        .authenticate_http_request(
            &from("https://evil.example").with_header("sec-fetch-site", "same-origin")
        )
        .await
        .is_ok());
    let proxied =
        from("https://public.example").with_header("x-forwarded-host", "Public.Example, inner");
    assert!(f.auth.authenticate_http_request(&proxied).await.is_ok());
    for origin in ["https://env.example:8443", "https://evil.example", "null"] {
        assert_eq!(
            diagnostic(f.auth.authenticate_http_request(&from(origin)).await),
            "Browser sessions are only accepted from the app's own origin."
        );
    }
    // Header credentials are not sent by the browser on its own, so origin does not matter.
    let bearer = f.bearer().await;
    let cross = get()
        .with_header("authorization", format!("Bearer {bearer}"))
        .with_header("origin", "https://evil.example");
    assert!(f.auth.authenticate_http_request(&cross).await.is_ok());
}

#[tokio::test]
async fn a_dpop_bound_token_needs_its_proof_and_never_falls_back() {
    let f = fixture().await;
    let key = DpopKey::generate();
    let token = f.dpop_token(&key).await;
    let with_proof = |proof: String| {
        get()
            .with_header("authorization", format!("DPoP {token}"))
            .with_header("dpop", proof)
    };

    let proof = key.create_proof("GET", API, Some(&token), NOW);
    let session = f
        .auth
        .authenticate_http_request(&with_proof(proof.clone()))
        .await
        .unwrap();
    assert_eq!(session.method, ServerAuthSessionMethod::DpopAccessToken);
    assert_eq!(session.proof_key_thumbprint, Some(key.thumbprint()));
    // The same proof cannot be used twice.
    assert!(f
        .auth
        .authenticate_http_request(&with_proof(proof))
        .await
        .unwrap_err()
        .is_credential_error());

    // Presented as a bearer token or cookie, the bound token is refused.
    let as_bearer = get().with_header("authorization", format!("Bearer {token}"));
    assert_eq!(
        diagnostic(f.auth.authenticate_http_request(&as_bearer).await),
        "DPoP-bound access token requires DPoP authorization."
    );
    let no_proof = get().with_header("authorization", format!("DPoP {token}"));
    assert!(f
        .auth
        .authenticate_http_request(&no_proof)
        .await
        .unwrap_err()
        .is_credential_error());
    let other_key = DpopKey::generate().create_proof("GET", API, Some(&token), NOW);
    assert!(f
        .auth
        .authenticate_http_request(&with_proof(other_key))
        .await
        .unwrap_err()
        .is_credential_error());

    // A failing DPoP credential does not fall back to a valid legacy cookie.
    let cookie = f.browser_cookie().await;
    let fallback = no_proof.with_cookie("t3_session", &cookie);
    assert!(f
        .auth
        .authenticate_http_request(&fallback)
        .await
        .unwrap_err()
        .is_credential_error());

    // An unbound token cannot be upgraded by claiming DPoP.
    let bearer = f.bearer().await;
    let claimed = get()
        .with_header("authorization", format!("DPoP {bearer}"))
        .with_header("dpop", key.create_proof("GET", API, Some(&bearer), NOW));
    assert_eq!(
        diagnostic(f.auth.authenticate_http_request(&claimed).await),
        "DPoP authorization requires a proof-bound access token."
    );
}

#[tokio::test]
async fn pairing_link_dpop_sessions_are_short_and_renewable() {
    let f = fixture().await;
    let key = DpopKey::generate();
    let code = f.pairing_code().await;
    let result = f
        .auth
        .exchange_bootstrap_credential_for_access_token(
            &code,
            Some(vec![
                Scope::OrchestrationRead,
                Scope::OrchestrationRead,
                Scope::RelayConfigure,
            ]),
            default_client_metadata(),
            ExchangeInput {
                proof_key_thumbprint: Some(key.thumbprint()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.token_type.as_str(), "DPoP");
    assert_eq!(result.expires_in, 3600.0);
    // Requested scopes only narrow, and duplicates collapse.
    assert_eq!(result.scope, "orchestration:read");

    f.clock.advance(2 * HOUR_MS);
    let renewed = f
        .auth
        .renew_access_token(&result.access_token, &key.thumbprint(), async { Ok(()) })
        .await
        .unwrap();
    assert_eq!(renewed.expires_in, 3600.0);
    let wrong_key = f
        .auth
        .renew_access_token(&renewed.access_token, "other", async { Ok(()) })
        .await;
    assert!(wrong_key.unwrap_err().is_credential_error());

    // A bearer exchange is not renewable and lives the full session lifetime.
    let code = f.pairing_code().await;
    let bearer = f
        .auth
        .exchange_bootstrap_credential_for_access_token(
            &code,
            None,
            default_client_metadata(),
            ExchangeInput::default(),
        )
        .await
        .unwrap();
    assert_eq!(bearer.token_type.as_str(), "Bearer");
    assert_eq!(bearer.expires_in, (30 * DAY_MS / 1000) as f64);
    assert!(f
        .auth
        .renew_access_token(&bearer.access_token, "k", async { Ok(()) })
        .await
        .is_err());

    // Asking only for scopes the link lacks spends nothing and grants nothing.
    let link = f
        .auth
        .create_pairing_link(CreatePairingLink {
            scopes: Some(vec![Scope::OrchestrationRead]),
            ..Default::default()
        })
        .await
        .unwrap();
    let refused = f
        .auth
        .exchange_bootstrap_credential_for_access_token(
            &link.credential,
            Some(vec![Scope::TerminalOperate]),
            default_client_metadata(),
            ExchangeInput::default(),
        )
        .await;
    assert!(matches!(
        refused,
        Err(EnvironmentAuthError::ScopeNotGranted)
    ));
    assert_eq!(f.auth.list_pairing_links(None).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_browser_session_replaces_the_one_it_came_from() {
    let f = fixture().await;
    let first = f.browser_cookie().await;
    let first_id = f
        .auth
        .authenticate_http_request(&get().with_cookie(COOKIE, &first))
        .await
        .unwrap()
        .session_id;
    let code = f.pairing_code().await;
    let exchange = f
        .auth
        .create_browser_session(&code, default_client_metadata(), Some(&first))
        .await
        .unwrap();
    assert!(exchange.response.authenticated);
    assert_eq!(
        exchange.response.permissions.as_deref(),
        Some(&standard_client_scopes()[..])
    );
    assert!(!exchange.response.scopes.contains(&Scope::SettingsWrite));
    let sessions = f.auth.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_ne!(sessions[0].session_id, first_id);
    assert!(f
        .auth
        .authenticate_http_request(&get().with_cookie(COOKIE, &first))
        .await
        .is_err());
    // The code is spent.
    assert!(f
        .auth
        .create_browser_session(&code, default_client_metadata(), None)
        .await
        .is_err());
}

#[tokio::test]
async fn revoke_all_others_refuses_an_exchange_that_started_before_it() {
    let f = fixture().await;
    let current = f
        .auth
        .issue_session(IssueBearerSession::default())
        .await
        .unwrap();
    let approved_at = f.auth.other_session_revocation_count();
    f.bearer().await;
    assert_eq!(
        f.auth
            .revoke_other_client_sessions(&current.session_id)
            .await
            .unwrap(),
        1
    );
    assert_eq!(f.auth.other_session_revocation_count(), approved_at + 1);
    let late = f
        .auth
        .issue_mcp_client_session(IssueMcpClientSession {
            access: AuthMcpClientAccess::ReadOnly,
            label: "Agent".into(),
            peer_link: false,
            client: default_client_metadata(),
            approved_at_revocation_count: Some(approved_at),
        })
        .await;
    assert_eq!(
        diagnostic(late),
        "All other sessions were revoked before this one was issued."
    );
    assert_eq!(f.auth.list_sessions().await.unwrap().len(), 1);
    assert!(matches!(
        f.auth
            .revoke_client_session(&current.session_id, &current.session_id)
            .await,
        Err(EnvironmentAuthError::ForbiddenOperation)
    ));
}

#[tokio::test]
async fn websocket_tickets_are_bound_to_their_route_and_proof_key() {
    let f = fixture().await;
    let rpc = AuthWebSocketTicketUse::Rpc;
    let bearer = f.bearer().await;
    let session = f
        .auth
        .authenticate_http_request(&get().with_header("authorization", format!("Bearer {bearer}")))
        .await
        .unwrap();
    let ticket = f
        .auth
        .issue_websocket_ticket(&session, Some(rpc.clone()))
        .unwrap()
        .ticket;
    let upgrade = |path: &str, ticket: &str| {
        AuthRequest::new(
            "GET",
            format!("https://env.example{path}?wsTicket={ticket}"),
        )
    };
    let upgraded = f
        .auth
        .authenticate_websocket_upgrade(&upgrade("/ws", &ticket), &rpc)
        .await
        .unwrap();
    assert_eq!(upgraded.session_id, session.session_id);
    let other_route = AuthWebSocketTicketUse::Media;
    assert_eq!(
        diagnostic(
            f.auth
                .authenticate_websocket_upgrade(&upgrade("/ws", &ticket), &other_route)
                .await
        ),
        "WebSocket ticket was issued for the rpc route."
    );
    f.clock.advance(5 * MINUTE_MS + 1);
    assert!(f
        .auth
        .authenticate_websocket_upgrade(&upgrade("/ws", &ticket), &rpc)
        .await
        .is_err());
    // Without a ticket the upgrade authenticates like any request.
    let plain = AuthRequest::new("GET", "https://env.example/ws")
        .with_header("authorization", format!("Bearer {bearer}"));
    assert!(f
        .auth
        .authenticate_websocket_upgrade(&plain, &rpc)
        .await
        .is_ok());

    let key = DpopKey::generate();
    let token = f.dpop_token(&key).await;
    let now = crate::time::Clock::now_millis(&f.clock);
    let request = get()
        .with_header("authorization", format!("DPoP {token}"))
        .with_header("dpop", key.create_proof("GET", API, Some(&token), now));
    let bound = f.auth.authenticate_http_request(&request).await.unwrap();
    let ticket = f
        .auth
        .issue_websocket_ticket(&bound, Some(rpc.clone()))
        .unwrap()
        .ticket;
    let url = format!("https://env.example/ws?wsTicket={ticket}");
    assert_eq!(
        diagnostic(
            f.auth
                .authenticate_websocket_upgrade(&AuthRequest::new("GET", url.clone()), &rpc)
                .await
        ),
        "DPoP-bound WebSocket ticket requires a DPoP proof."
    );
    // The proof signs the socket URL without its query and hashes the ticket.
    let proof = key.create_proof("GET", "https://env.example/ws", Some(&ticket), now);
    let with_proof = AuthRequest::new("GET", format!("{url}&dpop={proof}"));
    assert!(f
        .auth
        .authenticate_websocket_upgrade(&with_proof, &rpc)
        .await
        .is_ok());
    assert!(f
        .auth
        .authenticate_websocket_upgrade(&with_proof, &rpc)
        .await
        .is_err());
    // Other routes take the ticket alone.
    let unbound = f
        .auth
        .issue_websocket_ticket(&bound, Some(other_route.clone()))
        .unwrap()
        .ticket;
    assert!(f
        .auth
        .authenticate_websocket_upgrade(&upgrade("/media", &unbound), &other_route)
        .await
        .is_ok());
}

#[tokio::test]
async fn mcp_client_sessions_are_confined_to_the_mcp_endpoint() {
    let f = fixture().await;
    let issue = |access, peer_link| IssueMcpClientSession {
        access,
        label: "Agent".into(),
        peer_link,
        client: default_client_metadata(),
        approved_at_revocation_count: None,
    };
    let agent = f
        .auth
        .issue_mcp_client_session(issue(AuthMcpClientAccess::AutoAcceptEdits, false))
        .await
        .unwrap();
    assert_eq!(agent.expires_at, NOW + 30 * DAY_MS);
    let bearer = |token: &str| get().with_header("authorization", format!("Bearer {token}"));
    assert_eq!(
        diagnostic(
            f.auth
                .authenticate_http_request(&bearer(&agent.token))
                .await
        ),
        "MCP client sessions are only accepted by the MCP endpoint."
    );
    let session = f.auth.session_state(&bearer(&agent.token)).await.unwrap();
    assert!(!session.authenticated);
    let ticket_owner = AuthenticatedSession {
        session_id: agent.session_id.clone(),
        subject: MCP_CLIENT_SUBJECT.into(),
        method: ServerAuthSessionMethod::BearerAccessToken,
        scopes: vec![],
        proof_key_thumbprint: None,
        expires_at: None,
    };
    let ticket = f
        .auth
        .issue_websocket_ticket(&ticket_owner, None)
        .unwrap()
        .ticket;
    let upgrade = AuthRequest::new("GET", format!("https://env.example/ws?wsTicket={ticket}"));
    assert!(f
        .auth
        .authenticate_websocket_upgrade(&upgrade, &AuthWebSocketTicketUse::Rpc)
        .await
        .is_err());

    let client = f
        .auth
        .authenticate_mcp_client(&bearer(&agent.token))
        .await
        .unwrap();
    assert_eq!(client.access, AuthMcpClientAccess::AutoAcceptEdits);
    assert_eq!(client.label, "Agent");
    assert_eq!(client.link_expires_at, None);
    let reader = f
        .auth
        .issue_mcp_client_session(issue(AuthMcpClientAccess::ReadOnly, false))
        .await
        .unwrap();
    assert_eq!(
        f.auth
            .authenticate_mcp_client(&bearer(&reader.token))
            .await
            .unwrap()
            .access,
        AuthMcpClientAccess::ReadOnly
    );

    // Ordinary sessions are not MCP clients, and cookies do not reach /mcp.
    let user = f.bearer().await;
    assert_eq!(
        diagnostic(f.auth.authenticate_mcp_client(&bearer(&user)).await),
        "Only MCP client sessions are accepted here."
    );
    assert!(matches!(
        f.auth
            .authenticate_mcp_client(&get().with_cookie(COOKIE, &agent.token))
            .await,
        Err(EnvironmentAuthError::MissingCredential)
    ));
    assert!(!f.auth.revoke_mcp_client_token(&user).await.unwrap());
    assert!(!f.auth.revoke_mcp_client_token("garbage").await.unwrap());
    assert!(f.auth.revoke_mcp_client_token(&agent.token).await.unwrap());
    assert!(f
        .auth
        .authenticate_mcp_client(&bearer(&agent.token))
        .await
        .is_err());
}

#[tokio::test]
async fn a_used_peer_link_session_moves_its_expiry_out_a_step_at_a_time() {
    let f = fixture().await;
    let link = f
        .auth
        .issue_mcp_client_session(IssueMcpClientSession {
            access: AuthMcpClientAccess::FullAccess,
            label: "Laptop".into(),
            peer_link: true,
            client: default_client_metadata(),
            approved_at_revocation_count: None,
        })
        .await
        .unwrap();
    let request = get().with_header("authorization", format!("Bearer {}", link.token));
    let first = f.auth.authenticate_mcp_client(&request).await.unwrap();
    assert!(first.peer_link);
    assert_eq!(first.link_expires_at, Some(NOW + 30 * DAY_MS));
    f.clock.advance(DAY_MS - 1);
    assert_eq!(
        f.auth
            .authenticate_mcp_client(&request)
            .await
            .unwrap()
            .link_expires_at,
        Some(NOW + 30 * DAY_MS)
    );
    f.clock.advance(1);
    assert_eq!(
        f.auth
            .authenticate_mcp_client(&request)
            .await
            .unwrap()
            .link_expires_at,
        Some(NOW + 31 * DAY_MS)
    );
    // Past the token's own signed expiry the moved row still carries the session.
    f.clock.advance(30 * DAY_MS - 1);
    assert_eq!(
        f.auth
            .authenticate_mcp_client(&request)
            .await
            .unwrap()
            .link_expires_at,
        Some(NOW + 61 * DAY_MS - 1)
    );
}

#[tokio::test]
async fn approval_codes_are_spent_only_by_their_own_kind_and_level() {
    let f = fixture().await;
    let level = AuthMcpClientAccess::Auto;
    let issue = |access: AuthMcpClientAccess, peer_link| {
        f.auth.issue_pairing_credential(IssuePairingCredential {
            access: Some(access),
            peer_link,
            ..Default::default()
        })
    };
    let failure = |result: Result<AuthMcpClientAccess, EnvironmentAuthError>| match result {
        Err(EnvironmentAuthError::McpApprovalCode(failure)) => failure,
        other => panic!("expected an approval code failure, got {other:?}"),
    };
    let code = issue(level.clone(), false).await.unwrap();
    assert_eq!(code.access, Some(level.clone()));
    assert!(code.purpose.is_none());
    // Hidden from the pairing-link list, and useless as an ordinary pairing code.
    assert!(f.auth.list_pairing_links(None).await.unwrap().is_empty());
    assert!(f
        .auth
        .create_browser_session(&code.credential, default_client_metadata(), None)
        .await
        .is_err());
    assert_eq!(
        failure(
            f.auth
                .consume_mcp_approval_code(
                    &code.credential,
                    &AuthMcpClientAccess::FullAccess,
                    false
                )
                .await
        )
        .as_str(),
        "insufficient_scope"
    );
    assert_eq!(
        failure(
            f.auth
                .consume_mcp_approval_code(&code.credential, &level, true)
                .await
        ),
        McpApprovalCodeFailure::UnknownOrUsed
    );
    let padded = format!("  {}\n", code.credential);
    assert_eq!(
        f.auth
            .consume_mcp_approval_code(&padded, &level, false)
            .await
            .unwrap(),
        level
    );
    assert_eq!(
        failure(
            f.auth
                .consume_mcp_approval_code(&code.credential, &level, false)
                .await
        ),
        McpApprovalCodeFailure::UnknownOrUsed
    );

    let peer = issue(level.clone(), true).await.unwrap();
    assert!(peer.purpose.is_some());
    assert_eq!(
        failure(
            f.auth
                .consume_mcp_approval_code(&peer.credential, &level, false)
                .await
        ),
        McpApprovalCodeFailure::UnknownOrUsed
    );
    assert_eq!(
        f.auth
            .consume_mcp_approval_code(&peer.credential, &level, true)
            .await
            .unwrap(),
        level
    );

    // A plain pairing code approves any level its scopes cover.
    let plain = f.pairing_code().await;
    assert_eq!(
        f.auth
            .consume_mcp_approval_code(&plain, &level, false)
            .await
            .unwrap(),
        level
    );
}

#[tokio::test]
async fn a_connect_device_waits_for_approval_and_is_cut_off_when_revoked() {
    let f = fixture().await;
    let key = DpopKey::generate();
    let jkt = key.thumbprint();
    let exchange = |credential: String| {
        let jkt = jkt.clone();
        let auth = &f.auth;
        async move {
            let mut client = default_client_metadata();
            client.os = Some("iOS".into());
            auth.exchange_bootstrap_credential_for_access_token(
                &credential,
                None,
                client,
                ExchangeInput {
                    proof_key_thumbprint: Some(jkt),
                    ..Default::default()
                },
            )
            .await
        }
    };
    let (credential, expires_at) = f.auth.issue_connect_credential(&jkt, true).await.unwrap();
    assert_eq!(expires_at, NOW + 10 * MINUTE_MS);
    // Asking again returns the request that is already waiting.
    assert_eq!(
        f.auth.issue_connect_credential(&jkt, true).await.unwrap().0,
        credential
    );
    assert!(matches!(
        exchange(credential.clone()).await,
        Err(EnvironmentAuthError::ConnectApprovalPending)
    ));

    let waiting = f.auth.list_pairing_links(None).await.unwrap();
    let request = waiting[0].connect_device_request.clone().unwrap();
    assert_eq!(request.client.unwrap().os.as_deref(), Some("iOS"));
    let shown = request.verification_code.to_lowercase().replace('-', " ");
    let ids = f.auth.connect_requests_showing_code(&shown).await.unwrap();
    assert_eq!(ids, vec![waiting[0].id.clone()]);
    assert!(f
        .auth
        .connect_requests_showing_code("0000-0")
        .await
        .unwrap()
        .is_empty());

    assert!(f.auth.approve_connect_device(&ids[0]).await.unwrap());
    let token = exchange(credential).await.unwrap();
    assert_eq!(token.expires_in, 3600.0);
    assert_eq!(
        f.auth
            .connect_devices_showing_code(&shown)
            .await
            .unwrap()
            .len(),
        1
    );
    // T3 Connect sessions do not renew themselves; unlinking must still cut them off.
    assert!(f
        .auth
        .renew_access_token(&token.access_token, &jkt, async { Ok(()) })
        .await
        .is_err());
    // A trusted device gets a short credential it can spend at once.
    let (again, expires_at) = f.auth.issue_connect_credential(&jkt, true).await.unwrap();
    assert_eq!(expires_at, NOW + 2 * MINUTE_MS);
    let second = exchange(again).await.unwrap();

    // Revoking one of the device's sessions from elsewhere takes the device and its siblings.
    let admin = f
        .auth
        .issue_session(IssueBearerSession::default())
        .await
        .unwrap();
    let device_sessions: Vec<_> = f
        .auth
        .list_client_sessions(&admin.session_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|session| session.subject == CLOUD_CONNECT_SUBJECT)
        .collect();
    assert_eq!(device_sessions.len(), 2);
    assert!(f
        .auth
        .revoke_client_session(&admin.session_id, &device_sessions[0].session_id)
        .await
        .unwrap());
    assert!(f.auth.list_connect_devices().await.unwrap().is_empty());
    for token in [&token.access_token, &second.access_token] {
        let request = get()
            .with_header("authorization", format!("DPoP {token}"))
            .with_header("dpop", key.create_proof("GET", API, Some(token), NOW));
        assert!(f.auth.authenticate_http_request(&request).await.is_err());
    }
    // The key must be approved again.
    let (credential, _) = f.auth.issue_connect_credential(&jkt, true).await.unwrap();
    assert!(matches!(
        exchange(credential).await,
        Err(EnvironmentAuthError::ConnectApprovalPending)
    ));
}

#[tokio::test]
async fn a_sibling_session_on_the_callers_own_device_ends_alone() {
    let f = fixture().await;
    let key = DpopKey::generate();
    let jkt = key.thumbprint();
    for _ in 0..2 {
        let (credential, _) = f.auth.issue_connect_credential(&jkt, false).await.unwrap();
        f.auth
            .exchange_bootstrap_credential_for_access_token(
                &credential,
                None,
                default_client_metadata(),
                ExchangeInput {
                    proof_key_thumbprint: Some(jkt.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let sessions = f.auth.list_sessions().await.unwrap();
    assert!(f
        .auth
        .revoke_client_session(&sessions[0].session_id, &sessions[1].session_id)
        .await
        .unwrap());
    assert_eq!(f.auth.list_sessions().await.unwrap().len(), 1);
    assert_eq!(f.auth.list_connect_devices().await.unwrap().len(), 1);
    // "Revoke all others" keeps the caller's own device key trusted.
    f.auth
        .revoke_other_client_sessions(&sessions[0].session_id)
        .await
        .unwrap();
    assert_eq!(f.auth.list_connect_devices().await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_startup_link_is_administrative_and_hidden() {
    let f = fixture().await;
    let url = f
        .auth
        .issue_startup_pairing_url("http://localhost:3773/some/path?token=old&x=1")
        .await
        .unwrap();
    let (base, token) = url.split_once("#token=").unwrap();
    assert_eq!(base, "http://localhost:3773/pair?x=1");
    assert!(f.auth.list_pairing_links(None).await.unwrap().is_empty());
    assert_eq!(f.auth.list_pairing_links(Some(&[])).await.unwrap().len(), 1);
    let exchange = f
        .auth
        .create_browser_session(token, default_client_metadata(), None)
        .await
        .unwrap();
    assert_eq!(
        exchange.response.permissions,
        Some(administrative_client_scopes())
    );
}

#[tokio::test]
async fn the_reusable_dev_token_is_a_credential_cookie_and_startup_link() {
    let f = fixture_with(Options {
        dev_token: Some("dev-secret"),
        ..Default::default()
    })
    .await;
    let startup = f.auth.issue_startup_pairing_credential().await.unwrap();
    assert_eq!(startup.credential, "dev-secret");
    assert_eq!(startup.label.as_deref(), Some("Reusable dev token"));
    let exchange = f
        .auth
        .create_browser_session("dev-secret", default_client_metadata(), None)
        .await
        .unwrap();
    assert_eq!(exchange.session_token, "dev-secret");
    assert!(exchange.expire_normal_cookie);
    let cookie_name = exchange.cookie_name.unwrap();
    assert!(cookie_name.starts_with("t3_dev_session_"));
    // It can be exchanged any number of times.
    assert!(f
        .auth
        .create_browser_session("dev-secret", default_client_metadata(), None)
        .await
        .is_ok());

    let with_cookie = get().with_cookie(&cookie_name, "dev-secret");
    assert!(f.auth.authenticate_http_request(&with_cookie).await.is_ok());
    // Any Authorization header takes the dev cookie out of play.
    let with_header = with_cookie.with_header("authorization", "Basic abc");
    assert!(matches!(
        f.auth.authenticate_http_request(&with_header).await,
        Err(EnvironmentAuthError::MissingCredential)
    ));

    let child = f
        .auth
        .exchange_bootstrap_credential_for_access_token(
            "dev-secret",
            None,
            default_client_metadata(),
            ExchangeInput::default(),
        )
        .await
        .unwrap();
    let child_session = f
        .auth
        .authenticate_http_request(
            &get().with_header("authorization", format!("Bearer {}", child.access_token)),
        )
        .await
        .unwrap();
    assert_eq!(child_session.subject, "reusable-dev-token-child");
    assert_eq!(
        f.auth
            .consume_mcp_approval_code("dev-secret", &AuthMcpClientAccess::FullAccess, false)
            .await
            .unwrap(),
        AuthMcpClientAccess::FullAccess
    );
}

#[tokio::test]
async fn a_managed_policy_refuses_and_revokes_remote_pairing() {
    let f = fixture().await;
    let paired = f.bearer_from_link().await;
    let cli = f.bearer().await;
    f.pairing_code().await;
    f.auth
        .issue_pairing_credential(IssuePairingCredential {
            access: Some(AuthMcpClientAccess::ReadOnly),
            ..Default::default()
        })
        .await
        .unwrap();
    let startup = f
        .auth
        .issue_startup_pairing_credential()
        .await
        .unwrap()
        .credential;
    let mut elsewhere = default_client_metadata();
    elsewhere.ip_address = Some("203.0.113.7".into());
    let remote_admin = f
        .auth
        .create_browser_session(&startup, elsewhere, None)
        .await
        .unwrap()
        .session_token;
    let startup = f
        .auth
        .issue_startup_pairing_credential()
        .await
        .unwrap()
        .credential;
    let mut here = default_client_metadata();
    here.ip_address = Some("127.0.0.1".into());
    let local_admin = f
        .auth
        .create_browser_session(&startup, here, None)
        .await
        .unwrap()
        .session_token;

    let options = Options {
        managed: ManagedLimits {
            allows_remote_clients: false,
            allows_connect: true,
        },
        ..Default::default()
    };
    let restarted = build(
        &options,
        &f.clock,
        f.sessions.clone(),
        f.links.clone(),
        f.secrets.clone(),
    )
    .await;
    let bearer = |token: &str| get().with_header("authorization", format!("Bearer {token}"));
    assert!(restarted
        .authenticate_http_request(&bearer(&paired))
        .await
        .is_err());
    assert!(restarted
        .authenticate_http_request(&bearer(&cli))
        .await
        .is_ok());
    assert!(restarted
        .authenticate_http_request(&get().with_cookie(COOKIE, &remote_admin))
        .await
        .is_err());
    assert!(restarted
        .authenticate_http_request(&get().with_cookie(COOKIE, &local_admin))
        .await
        .is_ok());
    assert!(restarted
        .list_pairing_links(Some(&[]))
        .await
        .unwrap()
        .is_empty());
    assert!(matches!(
        restarted
            .create_pairing_link(CreatePairingLink::default())
            .await,
        Err(EnvironmentAuthError::RemoteClientsRefused(_))
    ));
    // The link printed at startup still works for a browser on this machine.
    assert!(restarted.issue_startup_pairing_credential().await.is_ok());
}

impl Fixture {
    async fn bearer_from_link(&self) -> String {
        let code = self.pairing_code().await;
        self.auth
            .exchange_bootstrap_credential_for_access_token(
                &code,
                None,
                default_client_metadata(),
                ExchangeInput::default(),
            )
            .await
            .unwrap()
            .access_token
    }
}

#[test]
fn client_labels_fall_back_to_browser_and_system() {
    let mut client = default_client_metadata();
    assert_eq!(client_session_label(None), "T3 Code client");
    assert_eq!(client_session_label(Some(&client)), "T3 Code client");
    client.os = Some("macOS".into());
    assert_eq!(client_session_label(Some(&client)), "macOS");
    client.browser = Some("Safari".into());
    assert_eq!(client_session_label(Some(&client)), "Safari on macOS");
    client.label = Some("Work laptop".into());
    assert_eq!(client_session_label(Some(&client)), "Work laptop");
}
