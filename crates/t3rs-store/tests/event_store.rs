use serde_json::json;
use t3rs_contracts::{ApplicationProjectEvent, OrchestrationV2DomainEvent};
use t3rs_store::event_store::ReadAgentEvents;
use t3rs_store::{ApplicationStoredEvent, Database, EventStore};

fn visit(id: &str, thread: &str, raw: Option<&str>) -> OrchestrationV2DomainEvent {
    let mut event = json!({
        "id": id,
        "threadId": thread,
        "type": "thread.visit-recorded",
        "occurredAt": "2026-01-01T00:00:00.000Z",
        "payload": { "lastVisitedAt": "2026-01-01T00:00:00.000Z" },
    });
    if let Some(raw) = raw {
        event["rawEventId"] = json!(raw);
        event["runId"] = json!("run-1");
    }
    serde_json::from_value(event).unwrap()
}

fn project_created(id: &str) -> ApplicationProjectEvent {
    serde_json::from_value(json!({
        "sequence": 0,
        "eventId": id,
        "type": "project.created",
        "aggregateKind": "project",
        "aggregateId": "project-1",
        "occurredAt": "2026-01-01T00:00:00.000Z",
        "commandId": "cmd-p",
        "causationEventId": null,
        "correlationId": "cmd-p",
        "metadata": {},
        "payload": {
            "projectId": "project-1",
            "title": "Project",
            "workspaceRoot": "/work",
            "defaultModelSelection": null,
            "scripts": [],
            "createdAt": "2026-01-01T00:00:00.000Z",
            "updatedAt": "2026-01-01T00:00:00.000Z",
        },
    }))
    .unwrap()
}

#[tokio::test]
async fn appended_events_round_trip_with_metadata_and_command_lookup() {
    let db = Database::open_memory().await.unwrap();
    let store = EventStore::new();
    let mut conn = db.writer().await;

    let events = [visit("e1", "t1", None), visit("e2", "t1", Some("raw-1"))];
    let stored = store
        .append_agent_events(&mut conn, Some("cmd-1"), &events)
        .await
        .unwrap();
    assert_eq!(
        stored
            .iter()
            .map(|event| event.sequence)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    let other = store
        .append_agent_events(&mut conn, None, &[visit("e3", "t2", None)])
        .await
        .unwrap();
    assert_eq!(other[0].sequence, 3);

    let read = store
        .read_agent_events(&mut conn, &ReadAgentEvents::default())
        .await
        .unwrap();
    assert_eq!(read.len(), 3);
    assert_eq!(read[..2], stored[..]);
    assert_eq!(
        store.read_by_command_id(&mut conn, "cmd-1").await.unwrap(),
        stored
    );

    let (actor, metadata): (String, String) = sqlx::query_as(
        "SELECT actor_kind, metadata_json FROM orchestration_events WHERE event_id = 'e2'",
    )
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert_eq!(actor, "provider");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&metadata).unwrap(),
        json!({ "runId": "run-1", "rawEventId": "raw-1" })
    );

    let thread_only = ReadAgentEvents {
        thread_id: Some("t2"),
        ..Default::default()
    };
    assert_eq!(
        store
            .read_agent_events(&mut conn, &thread_only)
            .await
            .unwrap(),
        other
    );
    let limited = ReadAgentEvents {
        limit: Some(1),
        after_sequence: 1,
        ..Default::default()
    };
    let page = store.read_agent_events(&mut conn, &limited).await.unwrap();
    assert_eq!(
        page.iter().map(|event| event.sequence).collect::<Vec<_>>(),
        vec![2]
    );
}

#[tokio::test]
async fn a_duplicate_event_id_is_rejected() {
    let db = Database::open_memory().await.unwrap();
    let store = EventStore::new();
    let mut conn = db.writer().await;
    store
        .append_agent_events(&mut conn, None, &[visit("e1", "t1", None)])
        .await
        .unwrap();
    let error = store
        .append_agent_events(&mut conn, None, &[visit("e1", "t1", None)])
        .await
        .unwrap_err();
    assert!(error.is_constraint_violation(), "{error:?}");
}

#[tokio::test]
async fn project_and_thread_events_share_one_sequence_and_page_together() {
    let db = Database::open_memory().await.unwrap();
    let store = EventStore::new();
    let mut conn = db.writer().await;
    let project = store
        .append_project_event(&mut conn, &project_created("p1"))
        .await
        .unwrap();
    store
        .append_agent_events(&mut conn, None, &[visit("e1", "t1", None)])
        .await
        .unwrap();
    let actor: String =
        sqlx::query_scalar("SELECT actor_kind FROM orchestration_events WHERE event_id = 'p1'")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
    assert_eq!(actor, "client");

    assert_eq!(
        store.latest_application_sequence(&mut conn).await.unwrap(),
        2
    );
    let all = store
        .read_application_events(&mut conn, 0, 2, false)
        .await
        .unwrap();
    assert_eq!(
        all.iter()
            .map(ApplicationStoredEvent::sequence)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(all[0], ApplicationStoredEvent::Project(project));
    assert!(matches!(all[1], ApplicationStoredEvent::Agent(_)));
    // Thread-only reads leave project events out.
    let agent = store
        .read_agent_events(&mut conn, &ReadAgentEvents::default())
        .await
        .unwrap();
    assert_eq!(agent.len(), 1);
}

#[tokio::test]
async fn reads_page_past_the_page_size() {
    let db = Database::open_memory().await.unwrap();
    let store = EventStore::new();
    let mut conn = db.writer().await;
    let events: Vec<_> = (0..1201)
        .map(|index| visit(&format!("e{index}"), "t1", None))
        .collect();
    store
        .append_agent_events(&mut conn, None, &events)
        .await
        .unwrap();
    let read = store
        .read_agent_events(&mut conn, &ReadAgentEvents::default())
        .await
        .unwrap();
    assert_eq!(read.len(), 1201);
    assert!(read
        .windows(2)
        .all(|pair| pair[0].sequence + 1 == pair[1].sequence));
    let (page, next) = store
        .read_application_events_page(&mut conn, 0, 1201, false)
        .await
        .unwrap();
    assert_eq!((page.len(), next), (500, Some(500)));
    let bounded = ReadAgentEvents {
        through_sequence: Some(700),
        ..Default::default()
    };
    assert_eq!(
        store
            .read_agent_events(&mut conn, &bounded)
            .await
            .unwrap()
            .len(),
        700
    );
}

#[tokio::test]
async fn published_events_reach_subscribers_in_order() {
    let db = Database::open_memory().await.unwrap();
    let store = EventStore::new();
    let mut live = store.subscribe();
    let stored = {
        let mut conn = db.writer().await;
        let events = [visit("e1", "t1", None), visit("e2", "t1", None)];
        store
            .append_agent_events(&mut conn, None, &events)
            .await
            .unwrap()
    };
    let committed: Vec<_> = stored
        .into_iter()
        .map(ApplicationStoredEvent::Agent)
        .collect();
    store.publish_committed(&committed);
    assert_eq!(live.recv().await.unwrap().sequence(), 1);
    assert_eq!(live.recv().await.unwrap().sequence(), 2);
}

#[test]
fn store_futures_can_cross_threads() {
    fn assert_send<T: Send>(_: T) {}
    fn check<'a>(
        store: &'a EventStore,
        conn: &'a mut sqlx::SqliteConnection,
        events: &'a [OrchestrationV2DomainEvent],
        input: &'a ReadAgentEvents<'a>,
    ) {
        assert_send(store.append_agent_events(conn, Some("c"), events));
        let _ = input;
    }
    fn check_read<'a>(
        store: &'a EventStore,
        conn: &'a mut sqlx::SqliteConnection,
        input: &'a ReadAgentEvents<'a>,
    ) {
        assert_send(store.read_agent_events(conn, input));
    }
    let _ = (check, check_read);
}
