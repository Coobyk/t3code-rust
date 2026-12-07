use serde_json::{json, Value};

use super::outbox::*;
use super::projection::ThreadProjection;
use super::shell::*;
use super::thread::*;

fn shell(sequence: u64) -> Value {
    json!({
        "snapshotSequence": sequence,
        "projects": [{"id": "p1", "workspaceRoot": "/repo", "repositoryIdentity": {"key": "k"}}],
        "threads": [{"id": "t1", "projectId": "p1", "title": "One", "status": "idle"}],
        "archivedThreads": [],
    })
}

fn item(value: Value) -> ShellStreamItem {
    ShellStreamItem::from_wire(&value).expect("shell stream item")
}

fn live_shell() -> ShellState {
    let mut state = ShellState::default();
    state.begin_sync();
    state.apply(item(json!({"kind": "snapshot", "snapshot": shell(10)})));
    assert_eq!(state.status, ShellStatus::Synchronizing);
    state.apply(item(json!({"kind": "synchronized"})));
    assert_eq!(state.status, ShellStatus::Live);
    state
}

#[test]
fn shell_deltas_are_sequence_guarded() {
    let mut state = live_shell();
    let patch = |sequence: u64, title: &str| {
        item(
            json!({"kind": "thread.patched", "sequence": sequence, "location": "active",
            "threadId": "t1", "patch": {"title": title}}),
        )
    };
    state.apply(patch(10, "stale"));
    state.apply(patch(11, "Two"));
    state.apply(patch(11, "duplicate"));
    let snapshot = state.snapshot.as_ref().unwrap();
    assert_eq!(snapshot.thread("t1").unwrap()["title"], "Two");
    assert_eq!(snapshot.thread("t1").unwrap()["status"], "idle");
    assert_eq!(snapshot.sequence, 11);
}

#[test]
fn a_patch_for_an_unknown_thread_asks_for_a_resync_and_keeps_the_cursor() {
    let mut state = live_shell();
    let follow_up = state.apply(item(json!({"kind": "thread.patched", "sequence": 11,
        "location": "active", "threadId": "missing", "patch": {"title": "x"}})));
    assert_eq!(follow_up, ShellFollowUp::Resubscribe);
    assert_eq!(state.status, ShellStatus::Synchronizing);
    assert_eq!(state.snapshot.as_ref().unwrap().sequence, 10);
}

#[test]
fn archive_located_deltas_remove_the_row() {
    let mut state = live_shell();
    state.apply(item(
        json!({"kind": "thread.updated", "sequence": 11, "location": "archive",
        "thread": {"id": "t1", "title": "One"}}),
    ));
    assert!(state.snapshot.as_ref().unwrap().threads.is_empty());
    assert!(state.snapshot.as_ref().unwrap().archived_threads.is_empty());
}

#[test]
fn a_project_update_without_identity_keeps_the_resolved_one_for_the_same_root() {
    let mut state = live_shell();
    state.apply(item(json!({"kind": "project.updated", "sequence": 11,
        "project": {"id": "p1", "workspaceRoot": "/repo", "repositoryIdentity": null, "title": "R"}})));
    let project = state
        .snapshot
        .as_ref()
        .unwrap()
        .project("p1")
        .unwrap()
        .clone();
    assert_eq!(project["repositoryIdentity"]["key"], "k");
    assert_eq!(project["title"], "R");
    state.apply(item(json!({"kind": "project.updated", "sequence": 12,
        "project": {"id": "p1", "workspaceRoot": "/moved", "repositoryIdentity": null}})));
    assert!(
        state.snapshot.as_ref().unwrap().project("p1").unwrap()["repositoryIdentity"].is_null()
    );
}

#[test]
fn an_enrichment_snapshot_only_touches_identities() {
    let mut state = live_shell();
    let generation = state.generation;
    let mut refresh = shell(3);
    refresh["threads"] = json!([]);
    refresh["projects"][0]["repositoryIdentity"] = Value::Null;
    state.apply(item(
        json!({"kind": "snapshot", "snapshot": refresh.clone(),
        "resolvedRepositoryIdentityRoots": []}),
    ));
    let snapshot = state.snapshot.as_ref().unwrap();
    assert_eq!((snapshot.sequence, snapshot.threads.len()), (10, 1));
    assert_eq!(
        snapshot.project("p1").unwrap()["repositoryIdentity"]["key"],
        "k"
    );
    assert_eq!(
        (state.generation, state.status),
        (generation, ShellStatus::Live)
    );
    // A root the server says it resolved accepts the identity exactly, null included.
    state.apply(item(json!({"kind": "snapshot", "snapshot": refresh,
        "resolvedRepositoryIdentityRoots": ["/repo"]})));
    assert!(
        state.snapshot.as_ref().unwrap().project("p1").unwrap()["repositoryIdentity"].is_null()
    );
}

#[test]
fn unknown_shell_deltas_do_not_move_the_cursor() {
    let mut state = live_shell();
    state.apply(item(json!({"kind": "future.thing", "sequence": 50})));
    assert_eq!(state.snapshot.as_ref().unwrap().sequence, 10);
    state.disconnect();
    assert_eq!(state.status, ShellStatus::Cached);
}

fn projection() -> Value {
    json!({
        "thread": {"id": "t1", "title": "One", "deletedAt": null},
        "runs": [{"id": "r1", "status": "running", "output": {"kind": "text"}}],
        "messages": [{"id": "m1", "text": "Hel", "streaming": true}],
        "turnItems": [
            {"id": "i1", "threadId": "t1", "runId": "r1", "nodeId": null, "ordinal": 1,
             "type": "user_message", "messageId": "mu", "text": "hi"},
            {"id": "i2", "threadId": "t1", "runId": "r1", "nodeId": null, "ordinal": 2,
             "type": "assistant_message", "messageId": "m1", "text": "Hel",
             "streaming": true, "status": "running"},
        ],
        "visibleTurnItems": [],
        "updatedAt": "2026-01-01T00:00:00Z",
    })
}

fn thread_state() -> ThreadState {
    let mut value = projection();
    let items = value["turnItems"].as_array().unwrap().clone();
    value["visibleTurnItems"] = items
        .iter()
        .enumerate()
        .map(|(position, item)| {
            json!({"position": position, "visibility": "local", "sourceThreadId": "t1",
                "sourceItemId": item["id"], "item": item})
        })
        .collect();
    let mut state = ThreadState::default();
    state.begin_sync();
    state.apply(
        ThreadStreamItem::from_wire(&json!({"kind": "snapshot", "snapshotSequence": 5,
            "projection": value}))
        .unwrap(),
    );
    state.apply(ThreadStreamItem::Synchronized);
    assert_eq!(state.status, ThreadStatus::Live);
    state
}

fn feed(state: &mut ThreadState, value: Value) -> ThreadFollowUp {
    state.apply(ThreadStreamItem::from_wire(&value).unwrap())
}

fn event(sequence: u64, kind: &str, payload: Value) -> Value {
    json!({"kind": "event", "sequence": sequence, "event": {"id": "e", "threadId": "t1",
        "type": kind, "occurredAt": "2026-01-02T00:00:00Z", "payload": payload}})
}

fn visible_ids(state: &ThreadState) -> Vec<String> {
    state
        .projection
        .as_ref()
        .unwrap()
        .visible_turn_items
        .iter()
        .map(|row| row["sourceItemId"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn text_deltas_append_to_the_record_and_its_mirror_item() {
    let mut state = thread_state();
    let delta = json!({"kind": "text-delta", "sequence": 6, "target": "message", "id": "m1",
        "mirrorItemId": "i2", "offset": 3, "chunk": "lo", "occurredAt": "2026-01-02T00:00:00Z",
        "done": true});
    assert_eq!(feed(&mut state, delta.clone()), ThreadFollowUp::None);
    // The same delta again is a duplicate, not a mismatch.
    assert_eq!(feed(&mut state, delta), ThreadFollowUp::None);
    let projection = state.projection.as_ref().unwrap();
    assert_eq!(projection.messages[0]["text"], "Hello");
    assert_eq!(projection.messages[0]["streaming"], false);
    assert_eq!(projection.turn_items[1]["text"], "Hello");
    assert_eq!(projection.turn_items[1]["status"], "completed");
    assert_eq!(projection.visible_turn_items[1]["item"]["text"], "Hello");
    assert_eq!(state.sequence, 6);
}

#[test]
fn a_delta_at_the_wrong_offset_changes_nothing_and_asks_for_a_resync() {
    let mut state = thread_state();
    let before = state.projection.clone();
    let follow_up = feed(
        &mut state,
        json!({"kind": "text-delta", "sequence": 6,
        "target": "message", "id": "m1", "mirrorItemId": "i2", "offset": 9, "chunk": "x",
        "occurredAt": "2026-01-02T00:00:00Z"}),
    );
    assert_eq!(follow_up, ThreadFollowUp::Resubscribe);
    assert_eq!(state.projection, before);
    assert_eq!(
        (state.sequence, state.status),
        (5, ThreadStatus::Synchronizing)
    );
}

#[test]
fn a_mirror_mismatch_rolls_back_the_record_too() {
    let mut state = thread_state();
    let follow_up = feed(
        &mut state,
        json!({"kind": "text-delta", "sequence": 6,
        "target": "message", "id": "m1", "mirrorItemId": "i1", "offset": 3, "chunk": "x",
        "occurredAt": "2026-01-02T00:00:00Z"}),
    );
    assert_eq!(follow_up, ThreadFollowUp::Resubscribe);
    assert_eq!(
        state.projection.as_ref().unwrap().messages[0]["text"],
        "Hel"
    );
}

#[test]
fn offsets_count_utf16_units() {
    let mut state = thread_state();
    feed(
        &mut state,
        json!({"kind": "text-delta", "sequence": 6, "target": "turn-item",
        "id": "i2", "offset": 3, "chunk": "😀", "occurredAt": "2026-01-02T00:00:00Z"}),
    );
    let follow_up = feed(
        &mut state,
        json!({"kind": "text-delta", "sequence": 7,
        "target": "turn-item", "id": "i2", "offset": 5, "chunk": "!",
        "occurredAt": "2026-01-02T00:00:00Z"}),
    );
    assert_eq!(follow_up, ThreadFollowUp::None);
    assert_eq!(
        state.projection.as_ref().unwrap().turn_items[1]["text"],
        "Hel😀!"
    );
}

#[test]
fn run_updates_keep_output_and_unknown_events_only_move_the_cursor() {
    let mut state = thread_state();
    feed(
        &mut state,
        event(6, "run.updated", json!({"id": "r1", "status": "completed"})),
    );
    let projection = state.projection.as_ref().unwrap();
    assert_eq!(projection.runs[0]["output"]["kind"], "text");
    assert_eq!(projection.runs[0]["status"], "completed");
    assert_eq!(projection.updated_at, "2026-01-02T00:00:00Z");
    let before = state.projection.clone();
    feed(&mut state, json!({"kind": "unknown-event", "sequence": 7}));
    feed(&mut state, event(8, "future.event", json!({"id": "x"})));
    assert_eq!(state.projection, before);
    assert_eq!(state.sequence, 8);
    // Stale events are dropped.
    feed(
        &mut state,
        event(8, "run.updated", json!({"id": "r1", "status": "failed"})),
    );
    assert_eq!(state.projection, before);
}

#[test]
fn rolled_back_runs_leave_the_timeline_and_new_items_sort_by_ordinal() {
    let mut state = thread_state();
    feed(
        &mut state,
        event(
            6,
            "turn-item.updated",
            json!({"id": "i0", "threadId": "t1",
        "runId": null, "nodeId": null, "ordinal": 0, "type": "checkpoint"}),
        ),
    );
    assert_eq!(visible_ids(&state), ["i0", "i1", "i2"]);
    let positions: Vec<u64> = state
        .projection
        .as_ref()
        .unwrap()
        .visible_turn_items
        .iter()
        .map(|row| row["position"].as_u64().unwrap())
        .collect();
    assert_eq!(positions, [0, 1, 2]);
    feed(
        &mut state,
        event(
            7,
            "run.updated",
            json!({"id": "r1", "status": "rolled_back"}),
        ),
    );
    assert_eq!(visible_ids(&state), ["i0"]);
}

#[test]
fn queued_input_stays_hidden_until_its_run_leaves_the_queue() {
    let mut state = thread_state();
    feed(
        &mut state,
        event(6, "run.created", json!({"id": "r2", "status": "queued"})),
    );
    feed(
        &mut state,
        event(
            7,
            "turn-item.updated",
            json!({"id": "i3", "threadId": "t1",
        "runId": "r2", "nodeId": null, "ordinal": 3, "type": "user_message",
        "inputIntent": "queued_turn", "messageId": "m3", "text": "next"}),
        ),
    );
    assert_eq!(visible_ids(&state), ["i1", "i2"]);
    feed(
        &mut state,
        event(8, "run.updated", json!({"id": "r2", "status": "starting"})),
    );
    assert_eq!(visible_ids(&state), ["i1", "i2", "i3"]);
}

#[test]
fn a_windowed_timeline_drops_unloaded_history_but_not_an_active_run() {
    let mut state = thread_state();
    state.partial = Some(super::projection::PartialTimeline {
        latest_local_turn_ordinal: Some(2),
    });
    feed(
        &mut state,
        event(
            6,
            "turn-item.updated",
            json!({"id": "old", "threadId": "t1",
        "runId": "gone", "nodeId": null, "ordinal": 0, "type": "tool_call"}),
        ),
    );
    assert_eq!(visible_ids(&state), ["i1", "i2"]);
    assert_eq!(state.projection.as_ref().unwrap().turn_items.len(), 2);
    // r1 is still running: its item is news even though the ordinal is under the mark.
    feed(
        &mut state,
        event(
            7,
            "turn-item.updated",
            json!({"id": "new", "threadId": "t1",
        "runId": "r1", "nodeId": null, "ordinal": 0, "type": "tool_call"}),
        ),
    );
    assert_eq!(visible_ids(&state), ["new", "i1", "i2"]);
    feed(
        &mut state,
        event(
            8,
            "turn-item.updated",
            json!({"id": "i9", "threadId": "t1",
        "runId": "r1", "nodeId": null, "ordinal": 9, "type": "tool_call"}),
        ),
    );
    assert_eq!(state.partial.unwrap().latest_local_turn_ordinal, Some(9));
}

#[test]
fn snapshots_restore_blanked_bodies_and_omitted_local_items() {
    let mut value = projection();
    let mut blank = value["turnItems"][1].clone();
    blank["text"] = json!("");
    blank["textOmitted"] = json!(true);
    value["visibleTurnItems"] = json!([{"position": 0, "visibility": "local",
        "sourceThreadId": "t1", "sourceItemId": "i2", "item": blank}]);
    value["turnItems"] = json!([]);
    let restored = ThreadProjection::from_wire(&value)
        .unwrap()
        .restore_snapshot(true);
    assert_eq!(restored.turn_items.len(), 1);
    assert_eq!(restored.turn_items[0]["text"], "Hel");
    assert!(restored.turn_items[0].get("textOmitted").is_none());
    assert_eq!(restored.visible_turn_items[0]["item"]["text"], "Hel");
}

#[test]
fn an_older_snapshot_cannot_replace_a_newer_thread() {
    let mut state = thread_state();
    feed(
        &mut state,
        event(6, "run.updated", json!({"id": "r1", "status": "completed"})),
    );
    feed(
        &mut state,
        json!({"kind": "snapshot", "snapshotSequence": 2, "projection": projection()}),
    );
    assert_eq!(state.sequence, 6);
    assert_eq!(
        state.projection.as_ref().unwrap().runs[0]["status"],
        "completed"
    );
}

#[test]
fn retention_bounds_idle_threads_by_count_and_age() {
    let mut retention = ThreadRetention::new(2);
    assert!(retention.release("a", 0).is_empty());
    assert!(retention.release("b", 10).is_empty());
    assert_eq!(retention.release("c", 20), ["a"]);
    retention.retain("b");
    assert_eq!(retention.expire(20 + THREAD_IDLE_CACHE_TTL_MS), ["c"]);
}

#[test]
fn outbox_creation_waits_for_a_live_shell() {
    use DeliveryAction::*;
    assert_eq!(
        delivery_action(true, true, ShellStatus::Cached, false, None),
        Remove
    );
    assert_eq!(
        delivery_action(true, false, ShellStatus::Synchronizing, true, None),
        Wait
    );
    assert_eq!(
        delivery_action(true, false, ShellStatus::Live, true, None),
        Send
    );
    assert_eq!(
        delivery_action(false, false, ShellStatus::Cached, true, None),
        Wait
    );
    assert_eq!(
        delivery_action(
            false,
            false,
            ShellStatus::Live,
            true,
            Some(FamilyRead::Pending)
        ),
        Wait
    );
    assert_eq!(
        delivery_action(
            false,
            false,
            ShellStatus::Live,
            true,
            Some(FamilyRead::Settled)
        ),
        Remove
    );
    assert_eq!(
        delivery_action(false, true, ShellStatus::Cached, false, None),
        Wait
    );
    assert_eq!(
        delivery_action(false, true, ShellStatus::Cached, true, None),
        Send
    );
}

#[test]
fn outbox_retries_transport_failures_and_gives_refusals_back() {
    assert_eq!(
        [1, 2, 3, 5, 9].map(retry_delay_ms),
        [1_000, 2_000, 4_000, 16_000, 16_000]
    );
    assert!(is_transport_error_message("Environment is not connected."));
    assert!(is_transport_error_message(
        "Host stopped responding for 15s. It may be overloaded, asleep, or off the network."
    ));
    assert!(!is_transport_error_message(
        "Environment is not connected. Sign in again."
    ));
    assert!(!should_retry(&DeliveryError::AttachmentUpload(Box::new(
        DeliveryError::Authorization("no".into())
    ))));

    let mut outbox = Outbox::default();
    outbox.push("c1".into(), "t1".into(), false, "first");
    outbox.push("c2".into(), "t1".into(), false, "second");
    outbox.push("c1".into(), "t1".into(), false, "duplicate");
    let send = |_: &OutboxEntry<&str>| DeliveryAction::Send;
    assert_eq!(outbox.next(0, send).unwrap().command_id, "c1");
    assert!(outbox.next(0, send).is_none(), "one delivery at a time");
    assert!(outbox
        .failed("c1", &DeliveryError::Transport("x".into()), "x", 0)
        .is_none());
    // c1 waits on its retry and holds c2 back: order within a thread is kept.
    assert!(outbox.next(500, send).is_none());
    assert_eq!(outbox.next_retry_at(), Some(1_000));
    assert_eq!(outbox.next(1_000, send).unwrap().attempt, 2);
    let refused = outbox
        .failed("c1", &DeliveryError::Dispatch("no".into()), "no", 1_000)
        .unwrap();
    assert_eq!(refused.payload, "first");
    assert_eq!(outbox.next(1_000, send).unwrap().command_id, "c2");
    outbox.delivered("c2");
    assert!(outbox.entries().is_empty());
}
