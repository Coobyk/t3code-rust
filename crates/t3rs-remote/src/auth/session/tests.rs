use std::sync::Arc;
use std::time::Duration;

use t3rs_contracts::{
    AuthEnvironmentScope as Scope, AuthSessionId, AuthWebSocketTicketUse, RuntimeMode,
    ServerAuthSessionMethod,
};

use super::store::*;
use super::{AuthSessionRepository, MemoryAuthSessionRepository};
use crate::auth::dev_auth::resolve_reusable_dev_auth;
use crate::auth::error::AuthError;
use crate::auth::secret_store::MemorySecretStore;
use crate::auth::utils::ServerMode;
use crate::time::{Clock, ManualClock, TokioClock, DAY_MS, HOUR_MS, MINUTE_MS};

const NOW: i64 = 1_700_000_000_000;

struct Fixture {
    store: Arc<SessionStore>,
    clock: ManualClock,
    repo: Arc<MemoryAuthSessionRepository>,
    secrets: MemorySecretStore,
}

async fn fixture_with(dev_token: Option<&str>) -> Fixture {
    let clock = ManualClock::new(NOW);
    let repo = Arc::new(MemoryAuthSessionRepository::new());
    let secrets = MemorySecretStore::new();
    let store = SessionStore::new(
        SessionStoreConfig {
            cookie_name: "t3_session_1".into(),
            legacy_cookie_name: None,
            dev_auth: resolve_reusable_dev_auth(ServerMode::Web, true, dev_token),
        },
        &secrets,
        repo.clone(),
        Arc::new(clock.clone()),
    )
    .await
    .unwrap();
    Fixture {
        store: Arc::new(store),
        clock,
        repo,
        secrets,
    }
}

async fn fixture() -> Fixture {
    fixture_with(None).await
}

fn invalid(error: SessionError) -> SessionCredentialInvalid {
    error
        .invalid()
        .cloned()
        .expect("an invalid-credential error")
}

fn dpop_input(jkt: &str) -> IssueSessionInput {
    IssueSessionInput {
        ttl_ms: Some(HOUR_MS),
        renewal_window_ms: Some(30 * DAY_MS),
        method: Some(ServerAuthSessionMethod::DpopAccessToken),
        proof_key_thumbprint: Some(jkt.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn issues_and_verifies_with_defaults() {
    let f = fixture().await;
    let issued = f.store.issue(IssueSessionInput::default()).await.unwrap();
    assert_eq!(issued.expires_at, NOW + 30 * DAY_MS);
    assert_eq!(issued.method, ServerAuthSessionMethod::BrowserSessionCookie);
    let verified = f.store.verify(&issued.token).await.unwrap();
    assert_eq!(verified.session_id, issued.session_id);
    assert_eq!(verified.subject, "browser");
    assert_eq!(
        verified.scopes,
        crate::auth::scopes::standard_client_scopes()
    );
    assert_eq!(verified.expires_at, Some(issued.expires_at));
    assert!(!verified.peer_link && verified.runtime_mode_ceiling.is_none());

    f.clock.advance(30 * DAY_MS);
    assert!(matches!(
        invalid(f.store.verify(&issued.token).await.unwrap_err()),
        SessionCredentialInvalid::SessionTokenExpired { .. }
    ));
}

#[tokio::test]
async fn a_second_store_on_the_same_secrets_accepts_the_token() {
    let f = fixture().await;
    let issued = f.store.issue(IssueSessionInput::default()).await.unwrap();
    let config = SessionStoreConfig {
        cookie_name: "c".into(),
        legacy_cookie_name: None,
        dev_auth: None,
    };
    let again = SessionStore::new(
        config.clone(),
        &f.secrets,
        f.repo.clone(),
        Arc::new(f.clock.clone()),
    )
    .await
    .unwrap();
    assert!(again.verify(&issued.token).await.is_ok());
    let foreign = SessionStore::new(
        config,
        &MemorySecretStore::new(),
        f.repo.clone(),
        Arc::new(f.clock.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        invalid(foreign.verify(&issued.token).await.unwrap_err()),
        SessionCredentialInvalid::InvalidSessionTokenSignature
    );
}

#[tokio::test]
async fn rejects_malformed_unknown_and_revoked_tokens() {
    let f = fixture().await;
    assert_eq!(
        invalid(f.store.verify("garbage").await.unwrap_err()),
        SessionCredentialInvalid::MalformedSessionToken
    );
    let issued = f.store.issue(IssueSessionInput::default()).await.unwrap();
    assert!(f.store.revoke(&issued.session_id).await.unwrap());
    assert!(!f.store.revoke(&issued.session_id).await.unwrap());
    assert!(matches!(
        invalid(f.store.verify(&issued.token).await.unwrap_err()),
        SessionCredentialInvalid::SessionTokenRevoked { .. }
    ));
    // A token whose row was never written (a different database) is unknown.
    let other = fixture().await;
    let config = SessionStoreConfig {
        cookie_name: "c".into(),
        legacy_cookie_name: None,
        dev_auth: None,
    };
    let shared = SessionStore::new(
        config,
        &f.secrets,
        other.repo.clone(),
        Arc::new(f.clock.clone()),
    )
    .await
    .unwrap();
    let orphan = f.store.issue(IssueSessionInput::default()).await.unwrap();
    assert!(matches!(
        invalid(shared.verify(&orphan.token).await.unwrap_err()),
        SessionCredentialInvalid::UnknownSessionToken { .. }
    ));
}

#[tokio::test]
async fn scopes_come_from_the_row_and_signed_claims_carry_limits() {
    let f = fixture().await;
    let issued = f
        .store
        .issue(IssueSessionInput {
            subject: Some("mcp-client".into()),
            scopes: Some(vec![Scope::OrchestrationRead]),
            runtime_mode_ceiling: Some(RuntimeMode::AutoAcceptEdits),
            peer_link: true,
            proof_key_thumbprint: Some("jkt-1".into()),
            method: Some(ServerAuthSessionMethod::DpopAccessToken),
            ..Default::default()
        })
        .await
        .unwrap();
    let verified = f.store.verify(&issued.token).await.unwrap();
    assert_eq!(verified.scopes, vec![Scope::OrchestrationRead]);
    assert_eq!(
        verified.runtime_mode_ceiling,
        Some(RuntimeMode::AutoAcceptEdits)
    );
    assert!(verified.peer_link);
    assert_eq!(verified.proof_key_thumbprint.as_deref(), Some("jkt-1"));
    assert_eq!(
        f.store
            .proof_key_thumbprint_of(&issued.session_id)
            .await
            .unwrap()
            .as_deref(),
        Some("jkt-1")
    );
}

#[tokio::test]
async fn a_peer_link_session_follows_the_row_deadline() {
    let f = fixture().await;
    let issued = f
        .store
        .issue(IssueSessionInput {
            ttl_ms: Some(HOUR_MS),
            peer_link: true,
            ..Default::default()
        })
        .await
        .unwrap();
    // Within a step of the target nothing is written.
    assert_eq!(
        f.store
            .extend(&issued.session_id, NOW + HOUR_MS + MINUTE_MS, DAY_MS)
            .await
            .unwrap(),
        Some(NOW + HOUR_MS)
    );
    let target = NOW + 7 * DAY_MS;
    assert_eq!(
        f.store
            .extend(&issued.session_id, target, DAY_MS)
            .await
            .unwrap(),
        Some(target)
    );
    // The token's own exp has passed, but the row keeps the peer link alive.
    f.clock.advance(2 * HOUR_MS);
    assert_eq!(
        f.store.verify(&issued.token).await.unwrap().expires_at,
        Some(target)
    );
    f.clock.set(target);
    assert!(matches!(
        invalid(f.store.verify(&issued.token).await.unwrap_err()),
        SessionCredentialInvalid::SessionTokenExpired { .. }
    ));
    assert_eq!(
        f.store
            .extend(&issued.session_id, target + DAY_MS, DAY_MS)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        f.store
            .extend(&AuthSessionId::new("missing"), target, DAY_MS)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn replacement_revokes_by_subject_and_method_or_by_id() {
    let f = fixture().await;
    let bearer = |subject: &str| IssueSessionInput {
        subject: Some(subject.into()),
        method: Some(ServerAuthSessionMethod::BearerAccessToken),
        ..Default::default()
    };
    let first = f.store.issue(bearer("desktop")).await.unwrap();
    let cookie = f
        .store
        .issue(IssueSessionInput {
            subject: Some("desktop".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let other = f.store.issue(bearer("phone")).await.unwrap();
    let mut changes = f.store.subscribe();
    let second = f
        .store
        .issue(IssueSessionInput {
            replace_active_for_subject_and_method: true,
            ..bearer("desktop")
        })
        .await
        .unwrap();
    assert!(f.store.verify(&first.token).await.is_err());
    for kept in [&cookie, &other, &second] {
        assert!(f.store.verify(&kept.token).await.is_ok());
    }
    assert_eq!(
        changes.recv().await.unwrap(),
        SessionCredentialChange::ClientRemoved(first.session_id.clone())
    );
    assert!(
        matches!(changes.recv().await.unwrap(), SessionCredentialChange::ClientUpserted(session) if session.session_id == second.session_id)
    );

    // Replacing by id ignores the subject but still requires the same method.
    let third = f
        .store
        .issue(IssueSessionInput {
            replace_session_id: Some(other.session_id.clone()),
            ..bearer("tablet")
        })
        .await
        .unwrap();
    assert!(f.store.verify(&other.token).await.is_err());
    assert!(f.store.verify(&second.token).await.is_ok());
    let _ = f
        .store
        .issue(IssueSessionInput {
            replace_session_id: Some(cookie.session_id.clone()),
            ..bearer("tablet")
        })
        .await
        .unwrap();
    assert!(f.store.verify(&cookie.token).await.is_ok());
    assert!(f.store.verify(&third.token).await.is_ok());
}

#[tokio::test]
async fn renewal_requires_the_flag_the_key_and_a_live_row() {
    let f = fixture().await;
    let issued = f.store.issue(dpop_input("jkt-1")).await.unwrap();
    assert_eq!(issued.expires_at, NOW + HOUR_MS);
    let ok = || async { Ok::<(), AuthError>(()) };

    // The token expires after an hour, but the session can still renew.
    f.clock.advance(2 * HOUR_MS);
    assert!(f.store.verify(&issued.token).await.is_err());
    let wrong_key = f
        .store
        .renew(&issued.token, "jkt-2", HOUR_MS, 30 * DAY_MS, ok())
        .await
        .unwrap_err();
    assert!(matches!(
        invalid(wrong_key),
        SessionCredentialInvalid::SessionTokenNotRenewable { .. }
    ));

    let renewed = f
        .store
        .renew(&issued.token, "jkt-1", HOUR_MS, 30 * DAY_MS, ok())
        .await
        .unwrap();
    assert_eq!(renewed.session_id, issued.session_id);
    assert_eq!(renewed.expires_at, NOW + 3 * HOUR_MS);
    let verified = f.store.verify(&renewed.token).await.unwrap();
    assert_eq!(verified.proof_key_thumbprint.as_deref(), Some("jkt-1"));
    let row = f.repo.get_by_id(&issued.session_id).await.unwrap().unwrap();
    assert_eq!(row.expires_at, NOW + 2 * HOUR_MS + 30 * DAY_MS);
    // The renewed token is itself renewable.
    assert!(f
        .store
        .renew(&renewed.token, "jkt-1", HOUR_MS, 30 * DAY_MS, ok())
        .await
        .is_ok());

    let plain = f
        .store
        .issue(IssueSessionInput {
            proof_key_thumbprint: Some("jkt-1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let not_renewable = f
        .store
        .renew(&plain.token, "jkt-1", HOUR_MS, DAY_MS, ok())
        .await
        .unwrap_err();
    assert!(matches!(
        invalid(not_renewable),
        SessionCredentialInvalid::SessionTokenNotRenewable { .. }
    ));
}

#[tokio::test]
async fn a_refused_renewal_does_not_consume_the_proof() {
    let f = fixture().await;
    let issued = f.store.issue(dpop_input("jkt-1")).await.unwrap();
    let consumed = std::sync::atomic::AtomicUsize::new(0);
    let consume = || async {
        consumed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok::<(), AuthError>(())
    };
    f.store.revoke(&issued.session_id).await.unwrap();
    let revoked = f
        .store
        .renew(&issued.token, "jkt-1", HOUR_MS, DAY_MS, consume())
        .await
        .unwrap_err();
    assert!(matches!(
        invalid(revoked),
        SessionCredentialInvalid::SessionTokenRevoked { .. }
    ));

    let expired = f.store.issue(dpop_input("jkt-1")).await.unwrap();
    f.clock.advance(30 * DAY_MS);
    let error = f
        .store
        .renew(&expired.token, "jkt-1", HOUR_MS, DAY_MS, consume())
        .await
        .unwrap_err();
    assert!(matches!(
        invalid(error),
        SessionCredentialInvalid::SessionTokenExpired { .. }
    ));
    assert_eq!(consumed.load(std::sync::atomic::Ordering::SeqCst), 0);

    // A replayed proof stops the renewal and leaves the row alone.
    let live = f.store.issue(dpop_input("jkt-1")).await.unwrap();
    let before = f
        .repo
        .get_by_id(&live.session_id)
        .await
        .unwrap()
        .unwrap()
        .expires_at;
    f.clock.advance(HOUR_MS);
    let replay = f
        .store
        .renew(&live.token, "jkt-1", HOUR_MS, 60 * DAY_MS, async {
            Err(AuthError::invalid("DPoP proof replayed."))
        })
        .await
        .unwrap_err();
    assert!(matches!(replay, SessionError::Auth(_)));
    assert_eq!(
        f.repo
            .get_by_id(&live.session_id)
            .await
            .unwrap()
            .unwrap()
            .expires_at,
        before
    );
}

#[tokio::test]
async fn websocket_tickets_are_short_lived_and_follow_the_session() {
    let f = fixture().await;
    let issued = f.store.issue(IssueSessionInput::default()).await.unwrap();
    let ticket = f
        .store
        .issue_websocket_token(
            &issued.session_id,
            WebSocketTokenInput {
                audience: Some(AuthWebSocketTicketUse::Media),
                proof_key_thumbprint: Some("jkt".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(ticket.expires_at, NOW + 5 * MINUTE_MS);
    let verified = f.store.verify_websocket_token(&ticket.token).await.unwrap();
    assert_eq!(verified.audience, Some(AuthWebSocketTicketUse::Media));
    assert_eq!(verified.proof_key_thumbprint.as_deref(), Some("jkt"));
    // The two token kinds are not interchangeable.
    assert_eq!(
        invalid(f.store.verify(&ticket.token).await.unwrap_err()),
        SessionCredentialInvalid::InvalidSessionTokenPayload
    );
    assert_eq!(
        invalid(
            f.store
                .verify_websocket_token(&issued.token)
                .await
                .unwrap_err()
        ),
        SessionCredentialInvalid::InvalidWebSocketTokenPayload
    );
    f.clock.advance(5 * MINUTE_MS);
    assert!(matches!(
        invalid(
            f.store
                .verify_websocket_token(&ticket.token)
                .await
                .unwrap_err()
        ),
        SessionCredentialInvalid::WebSocketTokenExpired { .. }
    ));
    let fresh = f
        .store
        .issue_websocket_token(&issued.session_id, WebSocketTokenInput::default())
        .unwrap();
    f.store.revoke(&issued.session_id).await.unwrap();
    assert!(matches!(
        invalid(
            f.store
                .verify_websocket_token(&fresh.token)
                .await
                .unwrap_err()
        ),
        SessionCredentialInvalid::WebSocketSessionRevoked { .. }
    ));
    let unknown = f
        .store
        .issue_websocket_token(&AuthSessionId::new("nope"), WebSocketTokenInput::default())
        .unwrap();
    assert!(matches!(
        invalid(
            f.store
                .verify_websocket_token(&unknown.token)
                .await
                .unwrap_err()
        ),
        SessionCredentialInvalid::UnknownWebSocketSession { .. }
    ));
}

#[tokio::test]
async fn the_dev_token_is_a_session_and_foreign_dev_tickets_are_refused() {
    let f = fixture_with(Some("dev-token")).await;
    let verified = f.store.verify("dev-token").await.unwrap();
    assert_eq!(verified.subject, "reusable-dev-token");
    assert_eq!(
        verified.scopes,
        crate::auth::scopes::administrative_client_scopes()
    );
    let dev_id = f.store.dev_auth().unwrap().session_id.clone();
    let ticket = f
        .store
        .issue_websocket_token(&dev_id, WebSocketTokenInput::default())
        .unwrap();
    assert!(f.store.verify_websocket_token(&ticket.token).await.is_ok());
    let foreign = f
        .store
        .issue_websocket_token(
            &AuthSessionId::new("dev-auth-other"),
            WebSocketTokenInput::default(),
        )
        .unwrap();
    assert!(matches!(
        invalid(
            f.store
                .verify_websocket_token(&foreign.token)
                .await
                .unwrap_err()
        ),
        SessionCredentialInvalid::UnknownWebSocketSession { .. }
    ));
    f.store.revoke(&dev_id).await.unwrap();
    assert!(matches!(
        invalid(f.store.verify("dev-token").await.unwrap_err()),
        SessionCredentialInvalid::SessionTokenRevoked { .. }
    ));
}

#[tokio::test]
async fn listing_keeps_connected_sessions_past_expiry() {
    let f = fixture().await;
    let short = f
        .store
        .issue(IssueSessionInput {
            ttl_ms: Some(HOUR_MS),
            ..Default::default()
        })
        .await
        .unwrap();
    f.clock.advance(1);
    let long = f.store.issue(IssueSessionInput::default()).await.unwrap();
    f.store.mark_connected(&short.session_id).await;
    f.store.mark_connected(&short.session_id).await;
    let listed = f.store.list_active().await.unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|s| s.session_id.clone())
            .collect::<Vec<_>>(),
        vec![long.session_id.clone(), short.session_id.clone()]
    );
    assert!(listed[1].connected && listed[1].last_connected_at.is_some());
    assert!(!listed[0].connected);

    f.clock.advance(2 * HOUR_MS);
    assert_eq!(f.store.list_active().await.unwrap().len(), 2);
    let mut changes = f.store.subscribe();
    f.store.mark_disconnected(&short.session_id).await;
    assert!(
        matches!(changes.recv().await.unwrap(), SessionCredentialChange::ClientUpserted(s) if s.connected)
    );
    f.store.mark_disconnected(&short.session_id).await;
    assert_eq!(
        changes.recv().await.unwrap(),
        SessionCredentialChange::ClientRemoved(short.session_id.clone())
    );
    assert_eq!(f.store.list_active().await.unwrap().len(), 1);
}

#[tokio::test]
async fn bulk_revocation_reports_counts() {
    let f = fixture().await;
    let keep = f.store.issue(IssueSessionInput::default()).await.unwrap();
    let a = f.store.issue(dpop_input("jkt-a")).await.unwrap();
    let b = f.store.issue(dpop_input("jkt-a")).await.unwrap();
    let c = f.store.issue(dpop_input("jkt-c")).await.unwrap();
    assert_eq!(f.store.revoke_by_proof_key("jkt-a").await.unwrap(), 2);
    assert!(f.store.verify(&a.token).await.is_err() && f.store.verify(&b.token).await.is_err());
    assert!(f.store.verify(&c.token).await.is_ok());
    assert_eq!(
        f.store.revoke_all_except(&keep.session_id).await.unwrap(),
        1
    );
    assert!(f.store.verify(&keep.token).await.is_ok());
    assert_eq!(
        f.store.revoke_all_except(&keep.session_id).await.unwrap(),
        0
    );
}

async fn paused_fixture() -> (Arc<SessionStore>, Arc<MemoryAuthSessionRepository>) {
    let repo = Arc::new(MemoryAuthSessionRepository::new());
    let store = SessionStore::new(
        SessionStoreConfig {
            cookie_name: "c".into(),
            legacy_cookie_name: None,
            dev_auth: None,
        },
        &MemorySecretStore::new(),
        repo.clone(),
        Arc::new(TokioClock::starting_at(NOW)),
    )
    .await
    .unwrap();
    (Arc::new(store), repo)
}

fn watch(
    store: &Arc<SessionStore>,
    session_id: &AuthSessionId,
    key: Option<&str>,
) -> tokio::task::JoinHandle<()> {
    let store = store.clone();
    let session_id = session_id.clone();
    let key = key.map(str::to_owned);
    tokio::spawn(async move {
        store
            .await_invalidation(&session_id, key.as_deref())
            .await
            .unwrap()
    })
}

async fn settle() {
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn invalidation_fires_on_revocation_and_on_expiry() {
    let (store, _) = paused_fixture().await;
    let revoked = store.issue(IssueSessionInput::default()).await.unwrap();
    let handle = watch(&store, &revoked.session_id, None);
    settle().await;
    assert!(!handle.is_finished());
    store.revoke(&revoked.session_id).await.unwrap();
    handle.await.unwrap();

    let expiring = store
        .issue(IssueSessionInput {
            ttl_ms: Some(HOUR_MS),
            ..Default::default()
        })
        .await
        .unwrap();
    let handle = watch(&store, &expiring.session_id, None);
    tokio::time::sleep(Duration::from_millis(HOUR_MS as u64 - 1000)).await;
    settle().await;
    assert!(!handle.is_finished());
    tokio::time::sleep(Duration::from_millis(2000)).await;
    handle.await.unwrap();
    // A missing session is already invalid.
    store
        .await_invalidation(&AuthSessionId::new("missing"), None)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_socket_survives_in_place_renewal_and_moves_to_a_successor_session() {
    let (store, _) = paused_fixture().await;
    let first = store
        .issue(IssueSessionInput {
            renewal_window_ms: Some(HOUR_MS),
            ..dpop_input("jkt-1")
        })
        .await
        .unwrap();
    let handle = watch(&store, &first.session_id, Some("jkt-1"));
    tokio::time::sleep(Duration::from_millis(30 * MINUTE_MS as u64)).await;
    // Renewal moves the row's expiry in place.
    store
        .renew(&first.token, "jkt-1", HOUR_MS, 2 * HOUR_MS, async {
            Ok(())
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(HOUR_MS as u64)).await;
    settle().await;
    assert!(!handle.is_finished());
    // A fresh session for the same key takes over when the first one runs out.
    let second = store.issue(dpop_input("jkt-1")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2 * HOUR_MS as u64)).await;
    settle().await;
    assert!(!handle.is_finished());
    // Revoking the successor closes the socket that moved onto it.
    store.revoke(&second.session_id).await.unwrap();
    handle.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_successor_with_fewer_scopes_or_another_subject_does_not_keep_the_socket() {
    let (store, _) = paused_fixture().await;
    let first = store
        .issue(IssueSessionInput {
            renewal_window_ms: Some(HOUR_MS),
            ..dpop_input("jkt-1")
        })
        .await
        .unwrap();
    let handle = watch(&store, &first.session_id, None);
    store
        .issue(IssueSessionInput {
            scopes: Some(vec![Scope::OrchestrationRead]),
            ..dpop_input("jkt-1")
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(HOUR_MS as u64 + 1)).await;
    handle.await.unwrap();

    let third = store
        .issue(IssueSessionInput {
            renewal_window_ms: Some(HOUR_MS),
            ..dpop_input("jkt-2")
        })
        .await
        .unwrap();
    let handle = watch(&store, &third.session_id, None);
    store
        .issue(IssueSessionInput {
            subject: Some("someone-else".into()),
            ..dpop_input("jkt-2")
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(HOUR_MS as u64 + 1)).await;
    handle.await.unwrap();
    let _ = TokioClock::starting_at(0).now_millis();
}
