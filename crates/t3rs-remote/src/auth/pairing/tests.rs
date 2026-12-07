use std::sync::Arc;

use t3rs_contracts::{
    AuthEnvironmentScope as Scope, AuthMcpClientAccess, ServerAuthBootstrapMethod,
};

use super::codes::current_desktop_bootstrap_token;
use super::store::*;
use super::MemoryPairingRepository;
use crate::auth::scopes::{administrative_client_scopes, standard_client_scopes};
use crate::auth::utils::default_client_metadata;
use crate::time::{ManualClock, DAY_MS, HOUR_MS, MINUTE_MS};

const NOW: i64 = 1_700_000_000_000;

fn store_with(config: PairingGrantConfig) -> (PairingGrantStore, ManualClock) {
    let clock = ManualClock::new(NOW);
    let store = PairingGrantStore::new(
        config,
        Arc::new(MemoryPairingRepository::new()),
        Arc::new(clock.clone()),
    );
    (store, clock)
}

fn store() -> (PairingGrantStore, ManualClock) {
    store_with(PairingGrantConfig::default())
}

fn invalid(result: Result<BootstrapGrant, BootstrapCredentialError>) -> BootstrapCredentialInvalid {
    match result {
        Err(BootstrapCredentialError::Invalid(invalid)) => invalid,
        other => panic!("expected an invalid credential, got {other:?}"),
    }
}

fn lowercase_grouped(code: &str) -> String {
    let lower = code.to_ascii_lowercase();
    format!("{}-{} {}", &lower[..4], &lower[4..8], &lower[8..])
}

#[tokio::test]
async fn a_one_time_token_is_spent_once() {
    let (store, _) = store();
    let mut changes = store.subscribe();
    let issued = store
        .issue_one_time_token(IssueOneTimeToken::default())
        .await
        .unwrap();
    assert_eq!(issued.expires_at, NOW + 5 * MINUTE_MS);
    assert!(
        matches!(changes.recv().await.unwrap(), BootstrapCredentialChange::PairingLinkUpserted(link) if link.id == issued.id)
    );
    assert_eq!(store.list_active().await.unwrap().len(), 1);

    // Codes are typed by hand: case and grouping do not matter.
    let grant = store
        .consume(
            &lowercase_grouped(&issued.credential),
            ConsumeInput::default(),
        )
        .await
        .unwrap();
    assert_eq!(grant.method, ServerAuthBootstrapMethod::OneTimeToken);
    assert_eq!(grant.subject, "one-time-token");
    assert_eq!(grant.scopes, standard_client_scopes());
    assert_eq!(
        changes.recv().await.unwrap(),
        BootstrapCredentialChange::PairingLinkRemoved(issued.id.clone())
    );
    assert!(store.list_active().await.unwrap().is_empty());
    assert_eq!(
        invalid(
            store
                .consume(&issued.credential, ConsumeInput::default())
                .await
        ),
        BootstrapCredentialInvalid::Unknown
    );
    assert_eq!(
        invalid(store.consume("NOPE", ConsumeInput::default()).await),
        BootstrapCredentialInvalid::Unknown
    );
}

#[tokio::test]
async fn expiry_and_revocation_are_reported_distinctly() {
    let (store, clock) = store();
    let revoked = store
        .issue_one_time_token(IssueOneTimeToken::default())
        .await
        .unwrap();
    assert!(store.revoke(&revoked.id).await.unwrap());
    assert!(!store.revoke(&revoked.id).await.unwrap());
    assert_eq!(
        invalid(
            store
                .consume(&revoked.credential, ConsumeInput::default())
                .await
        ),
        BootstrapCredentialInvalid::Unavailable
    );

    let expiring = store
        .issue_one_time_token(IssueOneTimeToken::default())
        .await
        .unwrap();
    clock.advance(5 * MINUTE_MS);
    assert_eq!(
        invalid(
            store
                .consume(&expiring.credential, ConsumeInput::default())
                .await
        ),
        BootstrapCredentialInvalid::Expired
    );
    assert!(store.list_active().await.unwrap().is_empty());
}

#[tokio::test]
async fn startup_links_live_a_day_only_in_development() {
    let startup = || IssueOneTimeToken {
        purpose: Some(IssuePurpose::Startup),
        ..Default::default()
    };
    let (prod, _) = store();
    assert_eq!(
        prod.issue_one_time_token(startup())
            .await
            .unwrap()
            .expires_at,
        NOW + 5 * MINUTE_MS
    );
    let (dev, _) = store_with(PairingGrantConfig {
        development: true,
        ..Default::default()
    });
    assert_eq!(
        dev.issue_one_time_token(startup())
            .await
            .unwrap()
            .expires_at,
        NOW + DAY_MS
    );
    assert_eq!(
        dev.issue_one_time_token(IssueOneTimeToken::default())
            .await
            .unwrap()
            .expires_at,
        NOW + 5 * MINUTE_MS
    );
    let explicit = IssueOneTimeToken {
        ttl_ms: Some(HOUR_MS),
        ..startup()
    };
    assert_eq!(
        dev.issue_one_time_token(explicit).await.unwrap().expires_at,
        NOW + HOUR_MS
    );
}

#[tokio::test]
async fn a_refused_request_does_not_spend_the_link() {
    let (store, _) = store();
    let issued = store
        .issue_one_time_token(IssueOneTimeToken {
            scopes: Some(vec![Scope::OrchestrationRead]),
            proof_key_thumbprint: Some("jkt-1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let with_key = |key: &str| ConsumeInput {
        proof_key_thumbprint: Some(key.into()),
        ..Default::default()
    };
    assert_eq!(
        invalid(
            store
                .consume(&issued.credential, ConsumeInput::default())
                .await
        ),
        BootstrapCredentialInvalid::ProofKeyMismatch
    );
    assert_eq!(
        invalid(store.consume(&issued.credential, with_key("jkt-2")).await),
        BootstrapCredentialInvalid::ProofKeyMismatch
    );
    // Requested scopes need an overlap; required scopes must all be granted.
    let no_overlap = ConsumeInput {
        requested_scopes: Some(vec![Scope::AccessWrite]),
        ..with_key("jkt-1")
    };
    assert!(matches!(
        store.consume(&issued.credential, no_overlap).await,
        Err(BootstrapCredentialError::ScopeNotGranted)
    ));
    let missing_required = ConsumeInput {
        required_scopes: Some(vec![Scope::OrchestrationRead, Scope::AccessWrite]),
        ..with_key("jkt-1")
    };
    assert!(matches!(
        store.consume(&issued.credential, missing_required).await,
        Err(BootstrapCredentialError::ScopeNotGranted)
    ));

    let subset = ConsumeInput {
        requested_scopes: Some(vec![Scope::OrchestrationRead, Scope::AccessWrite]),
        required_scopes: Some(vec![Scope::OrchestrationRead]),
        ..with_key("jkt-1")
    };
    let grant = store.consume(&issued.credential, subset).await.unwrap();
    assert_eq!(grant.scopes, vec![Scope::OrchestrationRead]);
    assert_eq!(grant.proof_key_thumbprint.as_deref(), Some("jkt-1"));
}

#[tokio::test]
async fn approval_codes_are_hidden_and_bound_to_their_subject() {
    let (store, _) = store();
    let mut changes = store.subscribe();
    let issued = store
        .issue_one_time_token(IssueOneTimeToken {
            mcp_approval: Some(AuthMcpClientAccess::Auto),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(issued.credential.starts_with("AUTO-"));
    assert!(changes.try_recv().is_err());
    let subject = mcp_approval_subject(&AuthMcpClientAccess::Auto);
    assert_eq!(subject, "mcp-approval:auto");

    // An ordinary pairing exchange, or another level's sign-in, cannot spend it.
    assert_eq!(
        invalid(
            store
                .consume(&issued.credential, ConsumeInput::default())
                .await
        ),
        BootstrapCredentialInvalid::Unavailable
    );
    let other = ConsumeInput {
        allowed_subject: Some(mcp_approval_subject(&AuthMcpClientAccess::FullAccess)),
        ..Default::default()
    };
    assert_eq!(
        invalid(store.consume(&issued.credential, other).await),
        BootstrapCredentialInvalid::Unavailable
    );
    let allowed = ConsumeInput {
        allowed_subject: Some(subject.clone()),
        ..Default::default()
    };
    let grant = store
        .consume(&issued.credential.to_ascii_lowercase(), allowed)
        .await
        .unwrap();
    assert_eq!(grant.subject, subject);
    assert!(changes.try_recv().is_err());
}

#[tokio::test]
async fn the_static_desktop_seed_is_reusable_until_it_expires() {
    let (store, clock) = store_with(PairingGrantConfig {
        desktop_bootstrap_token: Some("Seed-Token".into()),
        ..Default::default()
    });
    for _ in 0..3 {
        let grant = store
            .consume("Seed-Token", ConsumeInput::default())
            .await
            .unwrap();
        assert_eq!(grant.method, ServerAuthBootstrapMethod::DesktopBootstrap);
        assert_eq!(grant.scopes, administrative_client_scopes());
    }
    // Seeds are matched exactly.
    assert_eq!(
        invalid(store.consume("seed-token", ConsumeInput::default()).await),
        BootstrapCredentialInvalid::Unknown
    );
    clock.advance(DAY_MS);
    assert_eq!(
        invalid(store.consume("Seed-Token", ConsumeInput::default()).await),
        BootstrapCredentialInvalid::Expired
    );
    assert_eq!(
        invalid(store.consume("Seed-Token", ConsumeInput::default()).await),
        BootstrapCredentialInvalid::Unknown
    );
}

#[tokio::test]
async fn a_rotating_secret_replaces_the_static_seed() {
    let (store, clock) = store_with(PairingGrantConfig {
        desktop_bootstrap_token: Some("Seed-Token".into()),
        desktop_bootstrap_secret: Some("secret".into()),
        ..Default::default()
    });
    assert_eq!(
        invalid(store.consume("Seed-Token", ConsumeInput::default()).await),
        BootstrapCredentialInvalid::Unknown
    );
    let token = current_desktop_bootstrap_token("secret", NOW);
    let grant = store
        .consume(&token, ConsumeInput::default())
        .await
        .unwrap();
    assert_eq!(grant.subject, "desktop-bootstrap");
    assert_eq!(grant.expires_at, NOW + 12 * HOUR_MS);
    clock.advance(12 * HOUR_MS);
    assert!(store.consume(&token, ConsumeInput::default()).await.is_ok());
    clock.advance(12 * HOUR_MS);
    assert_eq!(
        invalid(store.consume(&token, ConsumeInput::default()).await),
        BootstrapCredentialInvalid::Unknown
    );
}

fn connect_request(jkt: &str) -> IssueOneTimeToken {
    IssueOneTimeToken {
        proof_key_thumbprint: Some(jkt.into()),
        requires_connect_approval: true,
        ttl_ms: Some(HOUR_MS),
        ..Default::default()
    }
}

fn with_key(jkt: &str) -> ConsumeInput {
    ConsumeInput {
        proof_key_thumbprint: Some(jkt.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_connect_request_waits_for_approval() {
    let (store, _) = store();
    let issued = store
        .issue_one_time_token(connect_request("ABCDEFGHjkt"))
        .await
        .unwrap();
    let listed = store.list_active().await.unwrap();
    assert_eq!(
        listed[0]
            .connect_device_request
            .as_ref()
            .unwrap()
            .verification_code,
        "2345-6789"
    );
    assert_eq!(
        invalid(
            store
                .consume(&issued.credential, with_key("ABCDEFGHjkt"))
                .await
        ),
        BootstrapCredentialInvalid::ConnectApprovalPending {
            pairing_link_id: issued.id.clone()
        }
    );
    // Retries reuse the same request.
    assert_eq!(
        store
            .find_pending_connect("ABCDEFGHjkt")
            .await
            .unwrap()
            .unwrap()
            .credential,
        issued.credential
    );

    // Only the first description sticks, and approval carries it onto the device.
    let mut first = default_client_metadata();
    first.label = Some("Phone".into());
    let mut second = default_client_metadata();
    second.label = Some("Impostor".into());
    store
        .record_connect_request_client(&issued.id, first)
        .await
        .unwrap();
    store
        .record_connect_request_client(&issued.id, second)
        .await
        .unwrap();

    assert!(!store.approve_connect_request("missing").await.unwrap());
    assert!(store.approve_connect_request(&issued.id).await.unwrap());
    assert!(store
        .is_connect_device_trusted("ABCDEFGHjkt")
        .await
        .unwrap());
    let devices = store.list_connect_devices().await.unwrap();
    assert_eq!(
        devices[0].client.as_ref().unwrap().label.as_deref(),
        Some("Phone")
    );
    // An approved request is answered: it leaves the list and cannot be denied.
    assert!(store.list_active().await.unwrap().is_empty());
    assert!(!store.revoke(&issued.id).await.unwrap());
    assert!(store
        .consume(&issued.credential, with_key("ABCDEFGHjkt"))
        .await
        .is_ok());
}

#[tokio::test]
async fn a_denied_request_stays_the_devices_answer() {
    let (store, clock) = store();
    let plain = store
        .issue_one_time_token(IssueOneTimeToken::default())
        .await
        .unwrap();
    assert!(!store.approve_connect_request(&plain.id).await.unwrap());
    let issued = store
        .issue_one_time_token(connect_request("jkt-1"))
        .await
        .unwrap();
    assert!(store.revoke(&issued.id).await.unwrap());
    assert_eq!(
        store
            .find_pending_connect("jkt-1")
            .await
            .unwrap()
            .unwrap()
            .id,
        issued.id
    );
    assert_eq!(
        invalid(store.consume(&issued.credential, with_key("jkt-1")).await),
        BootstrapCredentialInvalid::Unavailable
    );
    assert!(!store.approve_connect_request(&issued.id).await.unwrap());
    clock.advance(HOUR_MS);
    assert!(store.find_pending_connect("jkt-1").await.unwrap().is_none());
}

#[tokio::test]
async fn revoking_a_device_kills_its_unspent_credentials() {
    let (store, _) = store();
    store
        .trust_connect_device("jkt-1", default_client_metadata())
        .await
        .unwrap();
    store
        .trust_connect_device("jkt-2", default_client_metadata())
        .await
        .unwrap();
    let bound = |jkt: &str| IssueOneTimeToken {
        proof_key_thumbprint: Some(jkt.into()),
        ..Default::default()
    };
    let one = store.issue_one_time_token(bound("jkt-1")).await.unwrap();
    let two = store.issue_one_time_token(bound("jkt-2")).await.unwrap();
    let unbound = store
        .issue_one_time_token(IssueOneTimeToken::default())
        .await
        .unwrap();

    assert!(store.revoke_connect_device("jkt-1").await.unwrap());
    assert!(!store.revoke_connect_device("jkt-1").await.unwrap());
    assert_eq!(
        invalid(store.consume(&one.credential, with_key("jkt-1")).await),
        BootstrapCredentialInvalid::Unavailable
    );
    assert_eq!(store.list_active().await.unwrap().len(), 2);

    // "Revoke all others" also removes unbound codes, but keeps the current device's.
    store
        .trust_connect_device("jkt-3", default_client_metadata())
        .await
        .unwrap();
    let three = store.issue_one_time_token(bound("jkt-3")).await.unwrap();
    assert_eq!(
        store
            .revoke_connect_devices_except(Some("jkt-2"))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        invalid(
            store
                .consume(&unbound.credential, ConsumeInput::default())
                .await
        ),
        BootstrapCredentialInvalid::Unavailable
    );
    assert_eq!(
        invalid(store.consume(&three.credential, with_key("jkt-3")).await),
        BootstrapCredentialInvalid::Unavailable
    );
    assert!(store
        .consume(&two.credential, with_key("jkt-2"))
        .await
        .is_ok());
    assert_eq!(store.revoke_connect_devices_except(None).await.unwrap(), 1);
    assert!(store.list_connect_devices().await.unwrap().is_empty());
}
