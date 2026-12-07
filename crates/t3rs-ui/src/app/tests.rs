use rune::{Env, Key, KeyEvent, Runtime};
use serde_json::json;

use super::fixture::{self, ENVIRONMENT};
use super::host::{HostCommand, HostEvent};
use super::state::AppState;
use super::timeline::{entries, EntryKind};
use crate::connection::{ConnectionFailure, Event};
use crate::routes::{RouteRenderState, ThreadRoute};
use crate::sync::outbox::DeliveryError;
use crate::sync::shell::ShellStatus;
use crate::sync::thread::ThreadStatus;

fn t1() -> ThreadRoute {
    ThreadRoute::Server {
        environment_id: ENVIRONMENT.into(),
        thread_id: "t1".into(),
    }
}

fn open_t1() -> AppState {
    let mut state = fixture::state();
    state.open(t1());
    fixture::deliver_thread(&mut state);
    state
}

fn dispatched(commands: &[HostCommand]) -> Vec<&serde_json::Value> {
    commands
        .iter()
        .filter_map(|command| match command {
            HostCommand::Dispatch { command, .. } => Some(command),
            _ => None,
        })
        .collect()
}

fn deliver(state: &mut AppState, commands: &[HostCommand]) {
    for command in commands {
        if let HostCommand::Dispatch { command_id, .. } = command {
            state.apply(HostEvent::CommandDelivered {
                command_id: command_id.clone(),
            });
        }
    }
}

fn runtime(state: fn() -> AppState) -> Runtime<AppState> {
    let mut rt = rune::App::new(super::spec(state))
        .headless_runtime(super::WINDOW_SIZE, Env::new(true, 1.0));
    rt.frame(0.0);
    rt
}

fn press(rt: &mut Runtime<AppState>, key: &str) {
    let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key}"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.0);
}

fn shown(rt: &Runtime<AppState>, key: &str) -> Option<String> {
    rt.elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some(key))
        .and_then(|e| e.text)
}

#[test]
fn connecting_subscribes_the_shell_and_opening_a_thread_subscribes_it() {
    let mut state = fixture::state();
    let commands = state.drain_host();
    assert!(commands.iter().any(|c| matches!(
        c,
        HostCommand::SubscribeShell {
            after_sequence: None,
            ..
        }
    )));
    assert_eq!(state.environments[0].shell.status, ShellStatus::Live);
    assert_eq!(state.render_state(), None);

    state.open(t1());
    assert_eq!(
        state.drain_host(),
        [HostCommand::SubscribeThread {
            environment_id: ENVIRONMENT.into(),
            thread_id: "t1".into(),
            after_sequence: None
        }]
    );
    assert_eq!(state.render_state(), Some(RouteRenderState::Ready));
    fixture::deliver_thread(&mut state);
    assert_eq!(
        state
            .thread_state(&state.route_thread().unwrap())
            .unwrap()
            .status,
        ThreadStatus::Live
    );
}

#[test]
fn losing_the_session_keeps_rows_and_resumes_streams_from_their_cursors() {
    let mut state = open_t1();
    state.drain_host();
    let failure = ConnectionFailure::transient(
        crate::connection::TransientReason::Transport,
        "socket closed",
    );
    state.connection_event(
        ENVIRONMENT,
        Event::Failed {
            generation: 1,
            failure,
            random: 1.0,
        },
    );
    let environment = &state.environments[0];
    assert!(!environment.connected());
    assert_eq!(environment.shell.status, ShellStatus::Cached);
    assert!(environment.thread_row("t1").is_some());
    assert_eq!(environment.threads["t1"].status, ThreadStatus::Cached);
    let retry = state
        .drain_host()
        .into_iter()
        .find_map(|command| match command {
            HostCommand::Connection {
                effect: crate::connection::Effect::WakeAt { generation, at_ms },
                ..
            } => Some((generation, at_ms)),
            _ => None,
        });
    // The first loss of a live session retries quickly.
    let (generation, at_ms) = retry.expect("a retry timer");
    assert_eq!(
        at_ms,
        crate::connection::supervisor::SESSION_LOSS_RETRY_DELAY_MS
    );

    state.apply(HostEvent::Tick { now_ms: at_ms });
    state.connection_event(ENVIRONMENT, Event::RetryDue { generation });
    let generation = state
        .drain_host()
        .into_iter()
        .find_map(|command| match command {
            HostCommand::Connection {
                effect: crate::connection::Effect::StartAttempt { generation, .. },
                ..
            } => Some(generation),
            _ => None,
        });
    state.connection_event(
        ENVIRONMENT,
        Event::Established {
            generation: generation.expect("an attempt"),
        },
    );
    let commands = state.drain_host();
    assert!(commands.contains(&HostCommand::SubscribeShell {
        environment_id: ENVIRONMENT.into(),
        after_sequence: Some(40)
    }));
    assert!(commands.contains(&HostCommand::SubscribeThread {
        environment_id: ENVIRONMENT.into(),
        thread_id: "t1".into(),
        after_sequence: Some(40)
    }));
}

#[test]
fn a_running_turn_steers_by_default_and_declines_the_pending_approval_first() {
    let mut state = open_t1();
    state.drain_host();
    assert!(state.running());
    state.composer = rune::TextEdit::new("use the other branch".to_owned());
    state.send();
    let commands = state.drain_host();
    deliver(&mut state, &commands);
    let more = state.drain_host();
    let all: Vec<_> = dispatched(&commands)
        .into_iter()
        .chain(dispatched(&more))
        .cloned()
        .collect();
    assert_eq!(all[0]["type"], "runtime-request.respond");
    assert_eq!(all[0]["decision"], "decline");
    assert_eq!(all[0]["requestId"], "req1");
    assert_eq!(all[1]["type"], "message.dispatch");
    assert_eq!(all[1]["dispatchMode"], "start_immediately");
    assert_eq!(all[1]["deliveryIntent"], "steer");
    assert_eq!(all[1]["text"], "use the other branch");
    assert!(state.composer.text.is_empty());
}

#[test]
fn the_alternate_send_queues_and_compact_always_queues() {
    let mut state = open_t1();
    state.alternate_send = true;
    state.composer = rune::TextEdit::new("then run the tests".to_owned());
    state.send();
    let commands = state.drain_host();
    let sent = dispatched(&commands);
    // Queueing redirects nothing, so the approval stays pending.
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["dispatchMode"], "queue_after_active");
    assert!(sent[0].get("deliveryIntent").is_none());
    assert!(!state.alternate_send);

    state.composer = rune::TextEdit::new("/compact".to_owned());
    assert_eq!(
        state.dispatch_mode(),
        crate::composer::dispatch::DispatchMode::Queue
    );
}

#[test]
fn clear_arms_a_fresh_session_for_the_next_message_only() {
    let mut state = fixture::state();
    state.open(ThreadRoute::Server {
        environment_id: ENVIRONMENT.into(),
        thread_id: "t2".into(),
    });
    state.drain_host();
    state.composer = rune::TextEdit::new("/clear".to_owned());
    state.send();
    assert!(state.fresh_session_armed);
    assert!(dispatched(&state.drain_host()).is_empty());
    for text in ["start over", "and again"] {
        state.composer = rune::TextEdit::new(text.to_owned());
        state.send();
        let commands = state.drain_host();
        deliver(&mut state, &commands);
        let fresh = dispatched(&commands)[0].get("freshContext").cloned();
        assert_eq!(fresh, (text == "start over").then(|| json!(true)));
        assert_eq!(
            dispatched(&commands)[0]["dispatchMode"],
            "start_immediately"
        );
    }
}

#[test]
fn a_draft_thread_is_created_once_and_promoted_when_the_shell_lists_it() {
    let mut state = fixture::state();
    state.new_thread(ENVIRONMENT, "p1");
    let ThreadRoute::Draft { draft_id } = state.route.clone().unwrap() else {
        panic!("a draft route")
    };
    assert_eq!(state.render_state(), Some(RouteRenderState::Ready));
    state.composer = rune::TextEdit::new("Add a settings page".to_owned());
    state.send();
    let commands = state.drain_host();
    let create = dispatched(&commands)[0].clone();
    assert_eq!(create["type"], "thread.create");
    assert_eq!(create["projectId"], "p1");
    assert_eq!(create["initialMessage"]["text"], "Add a settings page");
    let thread_id = create["threadId"].as_str().unwrap().to_owned();

    // A follow-up typed before the server answers waits behind the creation.
    state.composer = rune::TextEdit::new("and tests".to_owned());
    state.send();
    assert!(dispatched(&state.drain_host()).is_empty());
    deliver(&mut state, &commands);
    assert!(dispatched(&state.drain_host()).is_empty());

    state.apply(HostEvent::ShellItem {
        environment_id: ENVIRONMENT.into(),
        item: json!({"kind": "thread.updated", "sequence": 41, "location": "active",
            "thread": {"id": thread_id, "projectId": "p1", "title": "Add a settings page", "status": "running"}}),
    });
    assert_eq!(
        state.route,
        Some(ThreadRoute::Server {
            environment_id: ENVIRONMENT.into(),
            thread_id: thread_id.clone()
        })
    );
    assert!(state.drafts.draft_thread(&draft_id).is_none());
    let commands = state.drain_host();
    assert_eq!(dispatched(&commands)[0]["type"], "message.dispatch");
    assert_eq!(dispatched(&commands)[0]["threadId"], thread_id);
    assert!(commands
        .iter()
        .any(|c| matches!(c, HostCommand::SubscribeThread { .. })));
}

#[test]
fn a_refused_send_restores_the_draft_and_a_transport_failure_retries() {
    let mut state = fixture::state();
    state.open(ThreadRoute::Server {
        environment_id: ENVIRONMENT.into(),
        thread_id: "t2".into(),
    });
    state.composer = rune::TextEdit::new("hello".to_owned());
    state.send();
    let commands = state.drain_host();
    let HostCommand::Dispatch { command_id, .. } = commands
        .iter()
        .find(|c| matches!(c, HostCommand::Dispatch { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    state.apply(HostEvent::CommandFailed {
        command_id: command_id.clone(),
        error: DeliveryError::Transport("socket closed".into()),
        message: "socket closed".into(),
    });
    assert!(state.notice.is_none());
    assert!(dispatched(&state.drain_host()).is_empty());
    state.apply(HostEvent::Tick { now_ms: 1_000 });
    let retried = state.drain_host();
    assert_eq!(dispatched(&retried)[0]["commandId"], command_id.as_str());

    state.apply(HostEvent::CommandFailed {
        command_id: command_id.clone(),
        error: DeliveryError::Dispatch("Thread is archived".into()),
        message: "Thread is archived".into(),
    });
    assert_eq!(state.notice.as_deref(), Some("Thread is archived"));
    assert_eq!(state.composer.text, "hello");
    assert!(state.outbox.entries().is_empty());
}

#[test]
fn the_timeline_shows_turn_items_and_leaves_requests_to_their_cards() {
    let state = open_t1();
    let thread = state.route_thread().unwrap();
    let projection = state
        .thread_state(&thread)
        .unwrap()
        .projection
        .as_ref()
        .unwrap();
    let kinds: Vec<EntryKind> = entries(projection).iter().map(|entry| entry.kind).collect();
    assert_eq!(
        kinds,
        [EntryKind::User, EntryKind::Assistant, EntryKind::Command]
    );
    assert_eq!(
        state.pending().approvals[0].detail.as_deref(),
        Some("git push origin port/rune-ui")
    );
}

#[test]
fn headless_selecting_a_thread_shows_its_conversation_and_approval() {
    let mut rt = runtime(fixture::state);
    assert!(rt.find("thread-none").is_some());
    assert_eq!(shown(&rt, "env-status-local").as_deref(), Some("Connected"));
    press(&mut rt, "thread-local-t1");
    assert_eq!(rt.state.route, Some(t1()));
    assert!(rt.find("timeline-empty").is_some());
    rt.update(|state, _| fixture::deliver_thread(state));
    rt.frame(0.0);
    assert_eq!(
        shown(&rt, "thread-title").as_deref(),
        Some("Port the composer")
    );
    for key in [
        "item-i1",
        "item-i2",
        "item-i3",
        "approval-req1",
        "composer-stop",
    ] {
        assert!(rt.find(key).is_some(), "{key} is shown");
    }
    assert!(rt.find("item-i4").is_none());

    rt.update(|state, _| drop(state.drain_host()));
    press(&mut rt, "approval-accept-req1");
    let commands = rt.state.drain_host();
    assert_eq!(dispatched(&commands)[0]["decision"], "accept");
    assert_eq!(dispatched(&commands)[0]["requestId"], "req1");
}

#[test]
fn headless_typing_and_pressing_enter_sends_and_the_alternate_button_relabels_send() {
    let mut rt = runtime(fixture::state);
    press(&mut rt, "thread-local-t2");
    rt.update(|state, _| drop(state.drain_host()));
    press(&mut rt, "composer");
    rt.key(KeyEvent::from(Key::Text("/he".into())));
    rt.frame(0.0);
    assert_eq!(shown(&rt, "composer-hint").as_deref(), Some("Command: /he"));
    rt.update(|state, _| state.composer = rune::TextEdit::new("hello".to_owned()));
    rt.update(|state, _| state.composer.focused = true);
    rt.frame(0.0);
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(0.0);
    let commands = rt.state.drain_host();
    assert_eq!(dispatched(&commands)[0]["text"], "hello");
    assert!(rt.state.composer.text.is_empty());
    assert!(commands
        .iter()
        .any(|c| matches!(c, HostCommand::PersistDrafts { .. })));

    press(&mut rt, "thread-local-t1");
    rt.update(|state, _| fixture::deliver_thread(state));
    rt.frame(0.0);
    assert_eq!(
        rt.elements()
            .iter()
            .find(|e| e.key.as_deref() == Some("composer-send"))
            .unwrap()
            .label
            .as_deref(),
        Some("Steer")
    );
    press(&mut rt, "composer-alternate");
    assert_eq!(
        rt.elements()
            .iter()
            .find(|e| e.key.as_deref() == Some("composer-send"))
            .unwrap()
            .label
            .as_deref(),
        Some("Queue")
    );
}

#[test]
fn headless_an_empty_app_and_a_deleted_thread_explain_themselves() {
    let rt = runtime(AppState::default);
    assert!(rt.find("sidebar-empty").is_some());

    let mut rt = runtime(fixture::state);
    press(&mut rt, "thread-local-t2");
    rt.update(|state, _| {
        state.apply(HostEvent::ShellItem {
            environment_id: ENVIRONMENT.into(),
            item: json!({"kind": "thread.removed", "sequence": 41, "threadId": "t2"}),
        })
    });
    rt.frame(0.0);
    assert!(rt.find("thread-missing").is_some());
    assert!(rt.find("thread-local-t2").is_none());
}
