//! Commands decide events; events fold into projections.

use std::collections::HashMap;

use serde_json::{json, Value};
use t3rs_contracts::{
    EventId, OrchestrationV2AppThread, OrchestrationV2Command, OrchestrationV2DomainEvent,
    OrchestrationV2ThreadProjection,
};
use t3rs_core::decide::{
    decide_thread_command, DecideError, Decision, DecisionContext, ThreadFacts,
};
use t3rs_core::projection::{apply_event, empty_projection, fold_events};
use t3rs_core::pull_requests::PlainPullRequestKeys;

const CREATED: &str = "2026-01-01T00:00:00.000Z";
const NOW: &str = "2026-01-02T00:00:00.000Z";

fn thread() -> OrchestrationV2AppThread {
    serde_json::from_value(json!({
        "id": "thread-1",
        "projectId": "project-1",
        "title": "Thread",
        "providerInstanceId": "codex",
        "modelSelection": { "instanceId": "codex", "model": "gpt-5" },
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "createdBy": "user",
        "creationSource": "web",
        "lineage": { "parentThreadId": null, "relationshipToParent": null, "rootThreadId": "thread-1" },
        "forkedFrom": null,
        "createdAt": CREATED,
        "updatedAt": CREATED,
        "archivedAt": null,
        "deletedAt": null,
    }))
    .expect("thread fixture decodes")
}

fn projection() -> OrchestrationV2ThreadProjection {
    empty_projection(thread(), CREATED.to_owned())
}

fn decide(
    projection: &OrchestrationV2ThreadProjection,
    command: Value,
) -> Result<Decision, DecideError> {
    let command: OrchestrationV2Command = serde_json::from_value(command).expect("command decodes");
    let mut counter = 0;
    let mut ids = || {
        counter += 1;
        EventId::new(format!("event-{counter}"))
    };
    let mut context = DecisionContext {
        now: NOW.to_owned(),
        event_ids: &mut ids,
    };
    decide_thread_command(projection, &command, &ThreadFacts::default(), &mut context)
}

fn apply(
    projection: OrchestrationV2ThreadProjection,
    decision: Decision,
) -> OrchestrationV2ThreadProjection {
    decision
        .events
        .into_iter()
        .fold(projection, |projection, event| {
            apply_event(projection, event, &PlainPullRequestKeys)
        })
}

fn command(r#type: &str, extra: Value) -> Value {
    let mut command = json!({ "type": r#type, "commandId": "cmd-1", "threadId": "thread-1" });
    command
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    command
}

fn event_json(decision: &Decision) -> Value {
    assert_eq!(decision.events.len(), 1);
    serde_json::to_value(&decision.events[0]).unwrap()
}

#[test]
fn pin_then_unpin_round_trips_through_the_projection() {
    let pinned = decide(
        &projection(),
        command("thread.pin", json!({ "orderKey": "a0" })),
    )
    .unwrap();
    let event = event_json(&pinned);
    assert_eq!(event["type"], "thread.pinned");
    assert_eq!(event["id"], "event-1");
    assert_eq!(event["occurredAt"], NOW);
    assert_eq!(event["payload"]["pinnedAt"], NOW);
    assert_eq!(event["payload"]["pinOrderKey"], "a0");
    assert!(pinned.effects.is_empty());

    let projection = apply(projection(), pinned);
    assert_eq!(projection.thread.pinned_at, Some(Some(NOW.to_owned())));
    assert_eq!(projection.updated_at, NOW);

    let unpinned = decide(&projection, command("thread.unpin", json!({}))).unwrap();
    let projection = apply(projection, unpinned);
    assert_eq!(projection.thread.pinned_at, Some(None));
    assert_eq!(projection.thread.pin_order_key, Some(None));
}

#[test]
fn snooze_requires_a_future_wake_time() {
    let rejected = decide(
        &projection(),
        command("thread.snooze", json!({ "snoozedUntil": CREATED })),
    );
    assert!(matches!(
        rejected,
        Err(DecideError::Rejected {
            command_type: "thread.snooze",
            ..
        })
    ));

    let snoozed = decide(
        &projection(),
        command(
            "thread.snooze",
            json!({ "snoozedUntil": "2026-01-03T01:00:00+01:00" }),
        ),
    )
    .unwrap();
    let event = event_json(&snoozed);
    assert_eq!(event["type"], "thread.snoozed");
    assert_eq!(event["payload"]["snoozedUntil"], "2026-01-03T00:00:00.000Z");
    assert_eq!(event["payload"]["snoozedAt"], NOW);

    let projection = apply(projection(), snoozed);
    let woken = decide(
        &projection,
        command("thread.unsnooze", json!({ "reason": "user" })),
    )
    .unwrap();
    let event = event_json(&woken);
    assert_eq!(event["payload"]["snoozedUntil"], Value::Null);
    assert_eq!(event["payload"]["lastSnoozeWakeAt"], NOW);
}

#[test]
fn reorder_and_unarchive_are_refused_in_the_wrong_state() {
    for (r#type, extra) in [
        ("thread.pin.reorder", json!({ "orderKey": "a1" })),
        ("thread.unarchive", json!({})),
    ] {
        let result = decide(&projection(), command(r#type, extra));
        assert!(
            matches!(result, Err(DecideError::Rejected { .. })),
            "{type}: {result:?}"
        );
    }

    let mut archived = projection();
    archived.thread.archived_at = Some(NOW.to_owned());
    let result = decide(&archived, command("thread.pin", json!({})));
    assert!(matches!(result, Err(DecideError::Rejected { .. })));
    let unarchived = decide(&archived, command("thread.unarchive", json!({}))).unwrap();
    assert_eq!(
        event_json(&unarchived)["payload"]["archivedAt"],
        Value::Null
    );
}

#[test]
fn tags_are_set_and_cleared_without_duplicates() {
    let tag = |projection: &OrchestrationV2ThreadProjection, tagged: bool| {
        decide(
            projection,
            command("thread.tag.set", json!({ "tag": "bug", "tagged": tagged })),
        )
        .unwrap()
    };
    let projection = apply(projection(), tag(&projection(), true));
    let projection = apply(projection.clone(), tag(&projection, true));
    assert_eq!(projection.thread.tags, Some(vec!["bug".to_owned()]));
    let projection = apply(projection.clone(), tag(&projection, false));
    assert_eq!(projection.thread.tags, Some(Vec::new()));
}

#[test]
fn undecided_and_mismatched_commands_are_reported() {
    let unsupported = decide(&projection(), command("thread.archive", json!({})));
    assert_eq!(
        unsupported,
        Err(DecideError::Unsupported {
            command_type: "thread.archive".to_owned()
        })
    );

    let mut other = command("thread.unpin", json!({}));
    other["threadId"] = json!("thread-2");
    assert!(matches!(
        decide(&projection(), other),
        Err(DecideError::ThreadMismatch { .. })
    ));
}

#[test]
fn fold_creates_projections_from_thread_created_events() {
    let created: OrchestrationV2DomainEvent = serde_json::from_value(json!({
        "id": "event-0",
        "threadId": "thread-1",
        "occurredAt": CREATED,
        "type": "thread.created",
        "payload": serde_json::to_value(thread()).unwrap(),
    }))
    .expect("event decodes");
    let mut projections = HashMap::new();
    fold_events(&mut projections, [created], &PlainPullRequestKeys);
    assert_eq!(projections.len(), 1);
    let projection = projections.values().next().unwrap();
    assert_eq!(projection.thread, thread());
    assert_eq!(projection.updated_at, CREATED);
}
