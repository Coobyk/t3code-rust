use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use t3rs_contracts::{AuthClientMetadata, AuthEnvironmentScope};
use t3rs_store::auth::connect_devices;
use t3rs_store::auth::pairing_links::{
    self, ConsumePairingLink, CreatePairingLink, PairingLinkMethod,
};
use t3rs_store::auth::sessions::{self, CreateSession, ExtendSession, SessionClientMetadata};
use t3rs_store::provider_session_runtime::{self as runtime, OnConflict, ProviderSessionRuntime};
use t3rs_store::pull_requests::{self, FileViewedChange, FileViewedMark, FilesViewedScope};
use t3rs_store::{issue_tracker_bindings, Database};

fn at(minutes: i64) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
        + Duration::minutes(minutes)
}

fn scopes(values: &[&str]) -> Vec<AuthEnvironmentScope> {
    serde_json::from_value(json!(values)).unwrap()
}

fn client() -> AuthClientMetadata {
    serde_json::from_value(json!({ "deviceType": "mobile", "label": "Phone" })).unwrap()
}

fn link<'a>(id: &'a str, scopes: &'a [AuthEnvironmentScope]) -> CreatePairingLink<'a> {
    CreatePairingLink {
        id,
        credential: id,
        method: PairingLinkMethod::OneTimeToken,
        scopes,
        subject: "owner",
        label: None,
        proof_key_thumbprint: None,
        requires_connect_approval: false,
        created_at: at(0),
        expires_at: at(5),
    }
}

fn consume(credential: &str) -> ConsumePairingLink<'_> {
    ConsumePairingLink {
        credential,
        proof_key_thumbprint: None,
        requested_scopes: None,
        required_scopes: &[],
        allowed_subject: None,
        consumed_at: at(1),
        now: at(1),
    }
}

#[tokio::test]
async fn a_pairing_link_is_spent_once_and_only_while_valid() {
    let db = Database::open_memory().await.unwrap();
    let mut conn = db.writer().await;
    let granted = scopes(&["orchestration:read", "orchestration:operate"]);
    pairing_links::create(&mut conn, &link("a", &granted))
        .await
        .unwrap();
    pairing_links::create(&mut conn, &link("expired", &granted))
        .await
        .unwrap();
    pairing_links::create(&mut conn, &link("revoked", &granted))
        .await
        .unwrap();

    let spent = pairing_links::consume_available(&mut conn, &consume("a"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(spent.consumed_at, Some(at(1)));
    assert_eq!(spent.scopes, granted);
    assert!(pairing_links::consume_available(&mut conn, &consume("a"))
        .await
        .unwrap()
        .is_none());

    let late = ConsumePairingLink {
        now: at(5),
        ..consume("expired")
    };
    assert!(pairing_links::consume_available(&mut conn, &late)
        .await
        .unwrap()
        .is_none());

    assert!(pairing_links::revoke(&mut conn, "revoked", at(1))
        .await
        .unwrap());
    assert!(!pairing_links::revoke(&mut conn, "revoked", at(1))
        .await
        .unwrap());
    assert!(
        pairing_links::consume_available(&mut conn, &consume("revoked"))
            .await
            .unwrap()
            .is_none()
    );

    let active = pairing_links::list_active(&mut conn, at(1)).await.unwrap();
    assert_eq!(
        active
            .iter()
            .map(|link| link.id.as_str())
            .collect::<Vec<_>>(),
        vec!["expired"]
    );
}

#[tokio::test]
async fn consuming_checks_scopes_subject_and_proof_key() {
    let db = Database::open_memory().await.unwrap();
    let mut conn = db.writer().await;
    let granted = scopes(&["orchestration:read"]);
    let write = scopes(&["settings:write"]);
    pairing_links::create(&mut conn, &link("a", &granted))
        .await
        .unwrap();

    let needs_write = ConsumePairingLink {
        required_scopes: &write,
        ..consume("a")
    };
    assert!(pairing_links::consume_available(&mut conn, &needs_write)
        .await
        .unwrap()
        .is_none());
    let asks_write = ConsumePairingLink {
        requested_scopes: Some(&write),
        ..consume("a")
    };
    assert!(pairing_links::consume_available(&mut conn, &asks_write)
        .await
        .unwrap()
        .is_none());
    let asks_read = ConsumePairingLink {
        requested_scopes: Some(&granted),
        required_scopes: &granted,
        ..consume("a")
    };
    assert!(pairing_links::consume_available(&mut conn, &asks_read)
        .await
        .unwrap()
        .is_some());

    let approval = CreatePairingLink {
        subject: "mcp-approval:x",
        ..link("m", &granted)
    };
    pairing_links::create(&mut conn, &approval).await.unwrap();
    assert!(pairing_links::consume_available(&mut conn, &consume("m"))
        .await
        .unwrap()
        .is_none());
    let wrong = ConsumePairingLink {
        allowed_subject: Some("mcp-approval:y"),
        ..consume("m")
    };
    assert!(pairing_links::consume_available(&mut conn, &wrong)
        .await
        .unwrap()
        .is_none());
    let right = ConsumePairingLink {
        allowed_subject: Some("mcp-approval:x"),
        ..consume("m")
    };
    assert!(pairing_links::consume_available(&mut conn, &right)
        .await
        .unwrap()
        .is_some());

    let bound = CreatePairingLink {
        proof_key_thumbprint: Some("key-1"),
        ..link("b", &granted)
    };
    pairing_links::create(&mut conn, &bound).await.unwrap();
    assert!(pairing_links::consume_available(&mut conn, &consume("b"))
        .await
        .unwrap()
        .is_none());
    let other = ConsumePairingLink {
        proof_key_thumbprint: Some("key-2"),
        ..consume("b")
    };
    assert!(pairing_links::consume_available(&mut conn, &other)
        .await
        .unwrap()
        .is_none());
    let same = ConsumePairingLink {
        proof_key_thumbprint: Some("key-1"),
        ..consume("b")
    };
    assert!(pairing_links::consume_available(&mut conn, &same)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn connect_approval_gates_spending_and_denial_sticks() {
    let db = Database::open_memory().await.unwrap();
    let mut conn = db.writer().await;
    let granted = scopes(&["orchestration:read"]);
    let request = CreatePairingLink {
        proof_key_thumbprint: Some("key-1"),
        requires_connect_approval: true,
        ..link("req", &granted)
    };
    pairing_links::create(&mut conn, &request).await.unwrap();
    let spend = ConsumePairingLink {
        proof_key_thumbprint: Some("key-1"),
        ..consume("req")
    };
    assert!(pairing_links::consume_available(&mut conn, &spend)
        .await
        .unwrap()
        .is_none());

    assert!(
        pairing_links::record_connect_request_client(&mut conn, "req", &client())
            .await
            .unwrap()
    );
    assert!(
        !pairing_links::record_connect_request_client(&mut conn, "req", &client())
            .await
            .unwrap()
    );
    let pending = pairing_links::find_pending_connect(&mut conn, "key-1", at(1))
        .await
        .unwrap()
        .unwrap();
    assert!(!pending.connect_approved);
    assert_eq!(pending.requested_client, Some(client()));

    connect_devices::trust(&mut conn, "key-1", Some(&client()), at(1))
        .await
        .unwrap();
    connect_devices::trust(&mut conn, "key-1", None, at(3))
        .await
        .unwrap();
    let devices = connect_devices::list(&mut conn).await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(
        (devices[0].approved_at, devices[0].client.clone()),
        (at(1), Some(client()))
    );
    // An approved request is answered and can no longer be denied.
    assert!(!pairing_links::revoke(&mut conn, "req", at(2))
        .await
        .unwrap());
    let spent = pairing_links::consume_available(&mut conn, &spend)
        .await
        .unwrap()
        .unwrap();
    assert!(spent.connect_approved);

    let denied = CreatePairingLink {
        proof_key_thumbprint: Some("key-2"),
        requires_connect_approval: true,
        ..link("req-2", &granted)
    };
    pairing_links::create(&mut conn, &denied).await.unwrap();
    assert!(pairing_links::revoke(&mut conn, "req-2", at(2))
        .await
        .unwrap());
    let answer = pairing_links::find_pending_connect(&mut conn, "key-2", at(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.revoked_at, Some(at(2)));
    assert!(
        pairing_links::find_pending_connect(&mut conn, "key-2", at(5))
            .await
            .unwrap()
            .is_none()
    );

    assert!(connect_devices::is_trusted(&mut conn, "key-1")
        .await
        .unwrap());
    assert_eq!(
        connect_devices::remove_all_except(&mut conn, Some("key-1"))
            .await
            .unwrap(),
        0
    );
    assert!(connect_devices::remove(&mut conn, "key-1").await.unwrap());
    assert!(!connect_devices::is_trusted(&mut conn, "key-1")
        .await
        .unwrap());
}

fn session(id: &str, subject: &str, proof_key: Option<&str>) -> CreateSession {
    CreateSession {
        session_id: id.into(),
        subject: subject.into(),
        scopes: scopes(&["orchestration:read"]),
        method: "bearer-access-token".into(),
        client: SessionClientMetadata {
            label: Some("Laptop".into()),
            ip_address: None,
            user_agent: None,
            device_type: "desktop".into(),
            os: None,
            browser: None,
        },
        issued_at: at(0),
        expires_at: at(60),
        proof_key_thumbprint: proof_key.map(str::to_owned),
    }
}

#[tokio::test]
async fn sessions_replace_extend_and_revoke() {
    let db = Database::open_memory().await.unwrap();
    let mut conn = db.writer().await;
    sessions::create(&mut conn, &session("s1", "owner", Some("key-1")))
        .await
        .unwrap();
    assert!(sessions::create(&mut conn, &session("s1", "owner", None))
        .await
        .is_err());
    sessions::create_if_absent(&mut conn, &session("s1", "other", None))
        .await
        .unwrap();
    let stored = sessions::get_by_id(&mut conn, "s1").await.unwrap().unwrap();
    assert_eq!(
        (stored.subject.as_str(), stored.expires_at),
        ("owner", at(60))
    );
    assert_eq!(
        sessions::get_proof_key_thumbprint(&mut conn, "s1")
            .await
            .unwrap()
            .as_deref(),
        Some("key-1")
    );

    let revoked =
        sessions::create_replacing_active(&mut conn, &session("s2", "owner", None), at(1), None)
            .await
            .unwrap();
    assert_eq!(revoked, vec!["s1"]);
    // A failed insert must not leave the replaced session revoked.
    sessions::create(&mut conn, &session("s3", "guest", None))
        .await
        .unwrap();
    let failed =
        sessions::create_replacing_active(&mut conn, &session("s2", "guest", None), at(2), None)
            .await;
    assert!(failed.is_err());
    assert_eq!(
        sessions::get_by_id(&mut conn, "s3")
            .await
            .unwrap()
            .unwrap()
            .revoked_at,
        None
    );

    let extend = |expires_at, only_if_expires_by| ExtendSession {
        session_id: "s2",
        expires_at,
        now: at(2),
        only_if_expires_by,
    };
    assert!(!sessions::extend(&mut conn, &extend(at(90), Some(at(30))))
        .await
        .unwrap());
    assert!(sessions::extend(&mut conn, &extend(at(90), Some(at(60))))
        .await
        .unwrap());
    assert!(!sessions::extend(
        &mut conn,
        &ExtendSession {
            now: at(91),
            ..extend(at(99), None)
        }
    )
    .await
    .unwrap());

    sessions::set_last_connected_at(&mut conn, "s2", at(3))
        .await
        .unwrap();
    let ids = |list: Vec<sessions::SessionRecord>| {
        list.into_iter()
            .map(|session| session.session_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(sessions::list_active(&mut conn, at(3), &[]).await.unwrap()),
        vec!["s3", "s2"]
    );
    assert_eq!(
        ids(sessions::list_active(&mut conn, at(70), &[]).await.unwrap()),
        vec!["s2"]
    );
    let connected = ["s3".to_owned()];
    assert_eq!(
        ids(sessions::list_active(&mut conn, at(70), &connected)
            .await
            .unwrap()),
        vec!["s3", "s2"]
    );

    assert_eq!(
        sessions::revoke_all_except(&mut conn, "s2", at(4))
            .await
            .unwrap(),
        vec!["s3"]
    );
    assert!(sessions::revoke_by_proof_key(&mut conn, "key-1", at(4))
        .await
        .unwrap()
        .is_empty());
    assert!(sessions::revoke(&mut conn, "s2", at(4)).await.unwrap());
    assert!(!sessions::revoke(&mut conn, "s2", at(4)).await.unwrap());
}

fn provider_runtime(thread: &str, payload: serde_json::Value) -> ProviderSessionRuntime {
    ProviderSessionRuntime {
        thread_id: thread.into(),
        provider_name: "codex".into(),
        provider_instance_id: Some("codex".into()),
        adapter_key: "codex".into(),
        runtime_mode: "full-access".into(),
        status: runtime::ProviderSessionRuntimeStatus::Running,
        last_seen_at: "2026-01-01T00:00:00.000Z".into(),
        resume_cursor: Some(json!({ "cursor": 1 })),
        runtime_payload: Some(payload),
    }
}

#[tokio::test]
async fn runtime_upserts_keep_imported_transcript_records() {
    let db = Database::open_memory().await.unwrap();
    let mut conn = db.writer().await;
    let first = provider_runtime(
        "t1",
        json!({ "cwd": "/a", "importedTranscripts": ["stale"] }),
    );
    runtime::upsert(&mut conn, &first, OnConflict::Update)
        .await
        .unwrap();
    let stored = runtime::get_by_thread_id(&mut conn, "t1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.runtime_payload, Some(json!({ "cwd": "/a" })));

    let source = |path: &str, size: u64| {
        serde_json::from_value(json!({
            "provider": "codex", "providerInstanceId": "codex", "providerSessionId": "p",
            "filePath": path, "size": size, "mtimeMs": 1.0, "device": 1.0, "inode": 2.0,
        }))
    };
    let one = source("/x.jsonl", 1).unwrap();
    runtime::record_imported_transcript(&mut conn, "t1", &one)
        .await
        .unwrap();
    runtime::record_imported_transcript(&mut conn, "t1", &source("/x.jsonl", 2).unwrap())
        .await
        .unwrap();
    runtime::record_imported_transcript(&mut conn, "t1", &source("/y.jsonl", 3).unwrap())
        .await
        .unwrap();

    runtime::upsert(
        &mut conn,
        &provider_runtime("t1", json!({ "cwd": "/b" })),
        OnConflict::Update,
    )
    .await
    .unwrap();
    runtime::upsert(
        &mut conn,
        &provider_runtime("t1", json!({ "cwd": "/c" })),
        OnConflict::Ignore,
    )
    .await
    .unwrap();
    let payload = runtime::get_by_thread_id(&mut conn, "t1")
        .await
        .unwrap()
        .unwrap()
        .runtime_payload
        .unwrap();
    assert_eq!(payload["cwd"], "/b");
    let sizes: Vec<_> = payload["importedTranscripts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["size"].as_u64().unwrap())
        .collect();
    assert_eq!(sizes, vec![2, 3]);

    sqlx::query("UPDATE provider_session_runtime SET status = 'bogus' WHERE thread_id = 't1'")
        .execute(&mut *conn)
        .await
        .unwrap();
    assert!(runtime::list(&mut conn, false).await.unwrap().is_empty());
    assert!(runtime::get_by_thread_id(&mut conn, "t1").await.is_err());
    runtime::delete_by_thread_id(&mut conn, "t1").await.unwrap();
    assert_eq!(
        runtime::get_by_thread_id(&mut conn, "t1").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn files_viewed_marks_upsert_delete_and_truncate() {
    let db = Database::open_memory().await.unwrap();
    let mut conn = db.writer().await;
    let scope = FilesViewedScope {
        provider: "github",
        host: "github.com",
        repository: "o/r",
        number: 7,
        viewer: "me",
    };
    let change = |path: String, revision: Option<&str>, viewed| FileViewedChange {
        mark: FileViewedMark {
            path,
            revision: revision.map(str::to_owned),
        },
        viewed,
    };
    let many: Vec<_> = (0..501)
        .map(|index| change(format!("f{index:04}"), Some("r1"), true))
        .collect();
    pull_requests::set_files_viewed(&mut conn, &scope, &many, "2026-01-01T00:00:00.000Z")
        .await
        .unwrap();
    let page = pull_requests::list_files_viewed(&mut conn, &scope)
        .await
        .unwrap();
    assert_eq!((page.files.len(), page.truncated), (500, true));

    let changes = [
        change("f0000".into(), None, true),
        change("f0001".into(), None, false),
    ];
    pull_requests::set_files_viewed(&mut conn, &scope, &changes, "2026-01-02T00:00:00.000Z")
        .await
        .unwrap();
    let page = pull_requests::list_files_viewed(&mut conn, &scope)
        .await
        .unwrap();
    assert!(!page.truncated);
    assert_eq!(
        page.files[0],
        FileViewedMark {
            path: "f0000".into(),
            revision: None
        }
    );
    assert_eq!(page.files[1].path, "f0002");
    let other = FilesViewedScope {
        viewer: "you",
        ..scope
    };
    assert!(pull_requests::list_files_viewed(&mut conn, &other)
        .await
        .unwrap()
        .files
        .is_empty());
}

#[tokio::test]
async fn issue_tracker_bindings_follow_their_account() {
    let db = Database::open_memory().await.unwrap();
    let mut conn = db.writer().await;
    let binding = serde_json::from_value(json!({
        "tracker": "linear", "accountId": "acct-2", "scope": "ENG", "additionalScopes": ["OPS"],
    }))
    .unwrap();
    let plain = serde_json::from_value(json!({ "tracker": "linear", "scope": "WEB" })).unwrap();
    let now = "2026-01-01T00:00:00.000Z";
    issue_tracker_bindings::add_account(&mut conn, "linear", "acct-2", now)
        .await
        .unwrap();
    assert!(
        issue_tracker_bindings::add_account(&mut conn, "linear", "acct-2", now)
            .await
            .is_err()
    );
    issue_tracker_bindings::set(&mut conn, "p1", Some(&binding), now)
        .await
        .unwrap();
    issue_tracker_bindings::set(&mut conn, "p2", Some(&plain), now)
        .await
        .unwrap();
    let all = issue_tracker_bindings::list(&mut conn, None).await.unwrap();
    assert_eq!(all.get("p1"), Some(&binding));
    assert_eq!(all.get("p2"), Some(&plain));
    assert_eq!(
        issue_tracker_bindings::list(&mut conn, Some("p2"))
            .await
            .unwrap()
            .len(),
        1
    );

    issue_tracker_bindings::remove_account(&mut conn, "linear", Some("acct-2"))
        .await
        .unwrap();
    assert!(issue_tracker_bindings::list_accounts(&mut conn)
        .await
        .unwrap()
        .is_empty());
    let left = issue_tracker_bindings::list(&mut conn, None).await.unwrap();
    assert_eq!(left.keys().collect::<Vec<_>>(), vec!["p2"]);
    issue_tracker_bindings::remove_account(&mut conn, "linear", None)
        .await
        .unwrap();
    issue_tracker_bindings::set(&mut conn, "p2", None, now)
        .await
        .unwrap();
    assert!(issue_tracker_bindings::list(&mut conn, None)
        .await
        .unwrap()
        .is_empty());
}
