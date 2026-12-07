//! A recorded session: one local environment with a project, two threads and a turn
//! waiting on an approval. `--demo` and the headless tests run the interface over it.

use serde_json::{json, Value};

use super::host::HostEvent;
use super::state::{AppState, Environment, IdSource};
use crate::connection::{Event, TargetKind};

pub const ENVIRONMENT: &str = "local";

pub fn shell_snapshot() -> Value {
    json!({"kind": "snapshot", "snapshot": {
        "snapshotSequence": 40,
        "projects": [{"id": "p1", "title": "t3code-rust", "workspaceRoot": "/work/t3code-rust"}],
        "threads": [
            {"id": "t1", "projectId": "p1", "title": "Port the composer", "status": "waiting",
             "activeRunId": "run1", "branch": "port/rune-ui", "updatedAt": "2026-01-02T10:00:00.000Z",
             "pendingRuntimeRequest": {"id": "req1", "kind": "command_execution"}},
            {"id": "t2", "projectId": "p1", "title": "Fix flaky test", "status": "idle",
             "activeRunId": null, "updatedAt": "2026-01-01T10:00:00.000Z"},
        ],
        "archivedThreads": [],
    }})
}

pub fn thread_snapshot() -> Value {
    let item = |id: &str, ordinal: u64, kind: &str, rest: Value| {
        let mut item = json!({"id": id, "threadId": "t1", "runId": "run1", "ordinal": ordinal,
            "type": kind, "status": "completed", "updatedAt": "2026-01-02T10:00:00.000Z"});
        item.as_object_mut()
            .unwrap()
            .extend(rest.as_object().unwrap().clone());
        item
    };
    let items = vec![
        item(
            "i1",
            1,
            "user_message",
            json!({"messageId": "m1", "text": "Port the composer"}),
        ),
        item(
            "i2",
            2,
            "assistant_message",
            json!({"text": "Reading the upstream sources first."}),
        ),
        item(
            "i3",
            3,
            "command_execution",
            json!({"input": "cargo test -p t3rs-ui", "output": "48 passed", "exitCode": 0}),
        ),
        item(
            "i4",
            4,
            "approval_request",
            json!({"requestId": "req1", "prompt": "git push origin port/rune-ui",
            "status": "running"}),
        ),
    ];
    let visible: Vec<Value> = items
        .iter()
        .enumerate()
        .map(|(position, item)| json!({"position": position, "visibility": "local", "item": item}))
        .collect();
    json!({"kind": "snapshot", "snapshotSequence": 40, "projection": {
        "thread": {"id": "t1", "projectId": "p1", "title": "Port the composer"},
        "runs": [{"id": "run1", "threadId": "t1", "ordinal": 1, "status": "waiting", "userMessageId": "m1"}],
        "messages": [{"id": "m1", "threadId": "t1", "role": "user", "text": "Port the composer", "attachments": []}],
        "runtimeRequests": [{"id": "req1", "threadId": "t1", "status": "pending", "kind": "command_execution",
            "responseCapability": {"type": "live", "supportsFeedback": true}}],
        "turnItems": items,
        "visibleTurnItems": visible,
    }})
}

/// The state after the fixture's environment connected and its streams went live.
pub fn state() -> AppState {
    let mut state = AppState {
        ids: IdSource::Counter(0),
        ..AppState::default()
    };
    state.environments.push(Environment::new(
        ENVIRONMENT,
        "This computer",
        TargetKind::Primary,
    ));
    state.environments[0].default_model_selection =
        json!({"instanceId": "codex", "model": "gpt-5.4"});
    let environment_id = || ENVIRONMENT.to_owned();
    state.connection_event(ENVIRONMENT, Event::SetDesired(true));
    state.connection_event(ENVIRONMENT, Event::Established { generation: 1 });
    state.apply(HostEvent::ShellItem {
        environment_id: environment_id(),
        item: shell_snapshot(),
    });
    state.apply(HostEvent::ShellItem {
        environment_id: environment_id(),
        item: json!({"kind": "synchronized"}),
    });
    state
}

/// Feeds the open thread its recorded snapshot, as the host would after `SubscribeThread`.
pub fn deliver_thread(state: &mut AppState) {
    for item in [thread_snapshot(), json!({"kind": "synchronized"})] {
        state.apply(HostEvent::ThreadItem {
            environment_id: ENVIRONMENT.to_owned(),
            thread_id: "t1".to_owned(),
            item,
        });
    }
}
