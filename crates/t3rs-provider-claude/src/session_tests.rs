use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use serde_json::{json, Value};
use t3rs_contracts::{
    OrchestrationV2ProviderFailureClass as FailureClass,
    OrchestrationV2ProviderSessionStatus as SessionStatus,
    OrchestrationV2ProviderTurnStatus as TurnStatus, ProviderApprovalDecision as Decision,
    RuntimeMode,
};
use tokio::sync::mpsc;

use crate::approval::ApprovalResponse;
use crate::error::ClaudeError;
use crate::events::*;
use crate::options::CompiledModelSelection;
use crate::policy::RuntimePolicy;
use crate::query::QueryTimeouts;
use crate::requests::RuntimeResponse;
use crate::session::*;
use crate::testing::{FakeCli, FakeSpawner};
use crate::time::ManualClock;
use crate::transport::ProcessExit;

struct Harness {
    session: ClaudeSession,
    events: mpsc::UnboundedReceiver<ClaudeEvent>,
    spawned: mpsc::UnboundedReceiver<FakeCli>,
}

fn harness_with(resume: bool, stop_confirm: Duration) -> Harness {
    let (spawner, spawned) = FakeSpawner::new();
    let (session, events) = ClaudeSession::open(SessionConfig {
        spawner,
        clock: Arc::new(ManualClock::new(
            Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 5).unwrap(),
        )),
        default_command: "claude".into(),
        binary_path: None,
        timeouts: QueryTimeouts::default(),
        stop_confirm_timeout: stop_confirm,
        native_thread_id: "native-1".into(),
        resume,
        cwd: Some("/repo".into()),
        launch_args: None,
        runtime_instructions: "rules".into(),
        environment: None,
        mcp: None,
        availability: Default::default(),
        title: None,
        prompt_suggestions: false,
        is_subagent_thread: false,
        subagent_prompt_cache_ttl: None,
    });
    Harness {
        session,
        events,
        spawned,
    }
}

fn harness() -> Harness {
    harness_with(false, STOP_CONFIRM_TIMEOUT)
}

fn turn(id: &str, model: &str, mode: RuntimeMode) -> TurnStart {
    TurnStart {
        provider_turn_id: id.into(),
        run_ordinal: 1,
        content: json!(format!("prompt for {id}")),
        selection: CompiledModelSelection::new(model),
        policy: RuntimePolicy::new(mode),
    }
}

impl Harness {
    async fn event(&mut self) -> ClaudeEvent {
        tokio::time::timeout(Duration::from_secs(5), self.events.recv())
            .await
            .expect("no event")
            .expect("events closed")
    }

    /// Skips events until one matches.
    async fn until<T>(&mut self, mut pick: impl FnMut(&ClaudeEvent) -> Option<T>) -> T {
        loop {
            let event = self.event().await;
            if let Some(found) = pick(&event) {
                return found;
            }
        }
    }

    async fn terminal(&mut self) -> ClaudeEvent {
        self.until(|event| matches!(event, ClaudeEvent::TurnTerminal { .. }).then(|| event.clone()))
            .await
    }

    /// Starts a turn on a new process and returns the CLI with the prompt's uuid.
    async fn begin(&mut self, start: TurnStart) -> (FakeCli, String) {
        let session = self.session.clone();
        let started = tokio::spawn(async move { session.start_turn(start).await });
        let mut cli = self.spawned.recv().await.unwrap();
        cli.initialize().await;
        started.await.unwrap().unwrap();
        let prompt = cli.next().await;
        assert_eq!(prompt["type"], "user");
        let uuid = prompt["uuid"].as_str().unwrap().to_owned();
        (cli, uuid)
    }
}

fn success(uuid: &str) -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false, "result": "done", "num_turns": 1,
        "session_id": "native-1", "user_message_uuid": uuid, "usage": {"input_tokens": 5}})
}

#[tokio::test]
async fn a_turn_streams_items_and_completes() {
    let mut h = harness();
    let (cli, uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    assert!(cli.spec.args.join(" ").contains("--session-id native-1"));
    assert_eq!(cli.spec.cwd.as_deref(), Some("/repo"));

    cli.emit(json!({"type": "system", "subtype": "init", "session_id": "native-1", "model": "claude-x", "claude_code_version": "2.1.300"}));
    cli.emit(json!({"type": "stream_event", "parent_tool_use_id": null,
        "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Hel"}}}));
    cli.emit(json!({"type": "assistant", "parent_tool_use_id": null, "message": {"id": "msg_1", "content": [
        {"type": "thinking", "thinking": "hmm"},
        {"type": "text", "text": "Hello"},
        {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}},
        {"type": "tool_use", "id": "toolu_2", "name": "TodoWrite", "input": {"todos": [{"content": "a", "status": "in_progress"}]}}
    ]}}));
    cli.emit(
        json!({"type": "user", "parent_tool_use_id": null, "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "file.txt"},
            {"type": "tool_result", "tool_use_id": "toolu_2", "content": "nope", "is_error": true}
        ]}}),
    );
    cli.emit(success(&uuid));

    let mut seen = Vec::new();
    loop {
        let event = h.event().await;
        let done = matches!(event, ClaudeEvent::TurnTerminal { .. });
        seen.push(event);
        if done {
            break;
        }
    }
    let json = serde_json::to_value(&seen).unwrap();
    let kinds: Vec<&str> = json
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "provider_turn.updated",
            "provider_session.updated",
            "provider_session.updated",
            "provider_session.updated",
            "message.delta",
            "message.updated",
            "message.updated",
            "turn_item.updated",
            "plan.updated",
            "turn_item.updated",
            "turn_item.updated",
            "turn_item.updated",
            "provider_turn.updated",
            "turn.terminal",
        ]
    );
    assert_eq!(json[1]["status"], "starting");
    assert_eq!(json[3]["claudeCodeVersion"], "2.1.300");
    assert_eq!(
        json[5],
        json!({"type": "message.updated", "providerTurnId": "turn-1", "messageId": "msg_1:0",
        "reasoning": true, "text": "hmm", "parentToolUseId": null})
    );
    assert_eq!(json[7]["item"]["itemType"], "command_execution");
    assert_eq!(json[7]["item"]["status"], "running");
    assert_eq!(json[8]["steps"][0]["status"], "running");
    assert_eq!(json[10]["item"]["output"], "file.txt");
    assert_eq!(json[10]["item"]["status"], "completed");
    assert_eq!(json[11]["item"]["status"], "failed");
    assert_eq!(json[12]["usage"], json!({"input_tokens": 5}));
    assert_eq!(
        json[13],
        json!({"type": "turn.terminal", "providerTurnId": "turn-1", "runOrdinal": 1, "status": "completed",
            "failure": null, "threadDisposition": "reusable", "occurredAt": "2026-01-02T03:04:05.000Z"})
    );
}

#[tokio::test]
async fn the_process_is_reused_and_live_changes_are_applied() {
    let mut h = harness();
    let (mut cli, uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    assert_eq!(
        h.session
            .start_turn(turn("turn-2", "claude-x", RuntimeMode::ApprovalRequired))
            .await,
        Err(ClaudeError::ThreadInUse)
    );
    cli.emit(success(&uuid));
    h.terminal().await;

    // Same launch policy, new model: no new process. Claude was left in plan mode by a denied
    // ExitPlanMode, so it is moved back to the mode it was opened in.
    cli.emit(
        json!({"type": "system", "subtype": "status", "status": null, "permissionMode": "plan"}),
    );
    cli.emit(json!({"type": "prompt_suggestion", "suggestion": "next?"}));
    h.until(|event| matches!(event, ClaudeEvent::PromptSuggestion { .. }).then_some(()))
        .await;
    let next = turn("turn-2", "claude-y", RuntimeMode::ApprovalRequired);
    let session = h.session.clone();
    let started = tokio::spawn(async move { session.start_turn(next).await });
    let (id, request) = cli.next_control().await;
    assert_eq!(
        request,
        json!({"subtype": "set_model", "model": "claude-y"})
    );
    cli.respond(&id, json!({}));
    let (id, request) = cli.next_control().await;
    assert_eq!(request["subtype"], "apply_flag_settings");
    cli.respond(&id, json!({}));
    let (id, request) = cli.next_control().await;
    assert_eq!(
        request,
        json!({"subtype": "set_permission_mode", "mode": "default"})
    );
    cli.respond(&id, json!({}));
    started.await.unwrap().unwrap();
    let prompt = cli.next().await;
    assert_eq!(prompt["message"]["content"], "prompt for turn-2");
    assert!(h.spawned.try_recv().is_err(), "no second process");
    cli.emit(success(prompt["uuid"].as_str().unwrap()));
    h.terminal().await;

    // A different sandbox changes the launch policy: the process is replaced and resumed.
    let mut full = turn("turn-3", "claude-y", RuntimeMode::FullAccess);
    full.policy.sandbox_policy = Some(json!({"type": "readOnly"}));
    let (second, _) = h.begin(full).await;
    assert!(cli.was_shut_down());
    let args = second.spec.args.join(" ");
    assert!(args.contains("--resume native-1") && !args.contains("--session-id"));
    assert!(args.contains("--tools Read,Glob,Grep"));
}

#[tokio::test]
async fn background_work_blocks_replacing_the_process() {
    let mut h = harness();
    let (cli, uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    cli.emit(json!({"type": "assistant", "parent_tool_use_id": null, "message": {"id": "m", "content": [
        {"type": "tool_use", "id": "toolu_bg", "name": "Bash", "input": {"command": "sleep 60; date", "run_in_background": true}}]}}));
    cli.emit(json!({"type": "system", "subtype": "task_started", "task_id": "bg1", "description": "wait", "task_type": "local_bash", "tool_use_id": "toolu_bg"}));
    cli.emit(success(&uuid));
    let tasks = h
        .until(|event| match event {
            ClaudeEvent::BackgroundWorkUpdated {
                pending: true,
                tasks,
            } => Some(tasks.clone()),
            _ => None,
        })
        .await;
    assert!(tasks[0].is_timer);
    let ClaudeEvent::TurnTerminal { status, .. } = h.terminal().await else {
        unreachable!()
    };
    assert_eq!(status, TurnStatus::Completed);
    assert_eq!(h.session.background_tasks().await.len(), 1);

    let mut other = turn("turn-2", "claude-x", RuntimeMode::FullAccess);
    other.policy.sandbox_policy = Some(json!({"type": "readOnly"}));
    assert_eq!(
        h.session.start_turn(other.clone()).await,
        Err(ClaudeError::BackgroundWorkBlocksQueryReplacement)
    );
    assert!(!cli.was_shut_down());

    cli.emit(json!({"type": "system", "subtype": "task_notification", "task_id": "bg1", "status": "completed"}));
    h.until(|event| {
        matches!(
            event,
            ClaudeEvent::BackgroundWorkUpdated { pending: false, .. }
        )
        .then_some(())
    })
    .await;
    let _second = h.begin(other).await;
    assert!(cli.was_shut_down());
}

#[tokio::test]
async fn approvals_round_trip_and_cancel_on_withdrawal() {
    let mut h = harness();
    let (mut cli, uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    cli.emit(json!({"type": "control_request", "request_id": "p1", "request": {"subtype": "can_use_tool",
        "tool_name": "Bash", "input": {"command": "rm -rf build"}, "tool_use_id": "toolu_1",
        "decision_reason": "Matches an ask rule", "permission_suggestions": [{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]}}));
    let (request_id, body) = h
        .until(|event| match event {
            ClaudeEvent::RuntimeRequestUpdated {
                request_id,
                status: RuntimeRequestStatus::Pending,
                body,
                provider_turn_id,
                ..
            } => {
                assert_eq!(provider_turn_id.as_deref(), Some("turn-1"));
                Some((request_id.clone(), body.clone().unwrap()))
            }
            _ => None,
        })
        .await;
    let RuntimeRequestBody::Approval {
        summary,
        reason,
        tool_name,
        ..
    } = body
    else {
        panic!("approval")
    };
    assert_eq!(
        (tool_name.as_str(), summary.as_str()),
        ("Bash", "Bash: rm -rf build")
    );
    assert_eq!(reason.as_deref(), Some("Matches an ask rule"));
    assert_eq!(
        h.session.pending_request_ids(),
        std::slice::from_ref(&request_id)
    );
    h.session
        .respond(
            &request_id,
            RuntimeResponse::Approval(ApprovalResponse::new(Decision::AcceptForSession)),
        )
        .unwrap();
    let reply = cli.next().await;
    assert_eq!(reply["response"]["request_id"], "p1");
    assert_eq!(reply["response"]["response"]["behavior"], "allow");
    assert_eq!(
        reply["response"]["response"]["updatedPermissions"][0]["mode"],
        "acceptEdits"
    );
    assert_eq!(
        h.session.respond(
            &request_id,
            RuntimeResponse::Approval(ApprovalResponse::cancelled())
        ),
        Err(ClaudeError::RuntimeRequestNotPending)
    );

    // A question, answered.
    cli.emit(json!({"type": "control_request", "request_id": "p2", "request": {"subtype": "can_use_tool",
        "tool_name": "AskUserQuestion", "tool_use_id": "toolu_2",
        "input": {"questions": [{"question": "Which db?", "options": [{"label": "pg"}, {"label": "sqlite"}], "multiSelect": true}]}}}));
    let request_id = h
        .until(|event| match event {
            ClaudeEvent::RuntimeRequestUpdated {
                request_id,
                body: Some(RuntimeRequestBody::UserInput { questions }),
                ..
            } => {
                assert_eq!(questions[0].question, "Which db?");
                Some(request_id.clone())
            }
            _ => None,
        })
        .await;
    let answers = json!({"Which db?": ["pg", "sqlite"]})
        .as_object()
        .unwrap()
        .clone();
    h.session
        .respond(&request_id, RuntimeResponse::Answers(answers))
        .unwrap();
    let reply = cli.next().await;
    assert_eq!(
        reply["response"]["response"]["updatedInput"]["answers"],
        json!({"Which db?": "pg, sqlite"})
    );

    // Claude withdraws a request: it is reported cancelled and never answered.
    cli.emit(
        json!({"type": "control_request", "request_id": "p3", "request": {"subtype": "can_use_tool",
        "tool_name": "Write", "input": {"file_path": "/repo/a"}, "tool_use_id": "toolu_3"}}),
    );
    let request_id = h
        .until(|event| match event {
            ClaudeEvent::RuntimeRequestUpdated {
                request_id,
                status: RuntimeRequestStatus::Pending,
                ..
            } => Some(request_id.clone()),
            _ => None,
        })
        .await;
    cli.emit(json!({"type": "control_cancel_request", "request_id": "p3"}));
    h.until(|event| matches!(event, ClaudeEvent::RuntimeRequestUpdated { request_id: id, status: RuntimeRequestStatus::Cancelled, .. } if *id == request_id).then_some(())).await;
    assert!(h.session.pending_request_ids().is_empty());

    // An elicitation the consent card cannot fill in is cancelled, not declined.
    cli.emit(json!({"type": "control_request", "request_id": "p4", "request": {"subtype": "elicitation",
        "mcp_server_name": "docs", "message": "Name?", "mode": "form",
        "requested_schema": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}}}));
    let request_id = h
        .until(|event| match event {
            ClaudeEvent::RuntimeRequestUpdated {
                request_id,
                body:
                    Some(RuntimeRequestBody::McpElicitation {
                        server_name,
                        options,
                        ..
                    }),
                ..
            } => {
                assert_eq!(server_name, "docs");
                assert_eq!(options.len(), 4);
                Some(request_id.clone())
            }
            _ => None,
        })
        .await;
    h.session
        .respond(
            &request_id,
            RuntimeResponse::Approval(ApprovalResponse::new(Decision::Accept)),
        )
        .unwrap();
    assert_eq!(
        cli.next().await["response"]["response"],
        json!({"action": "cancel"})
    );

    cli.emit(success(&uuid));
    h.terminal().await;
}

#[tokio::test]
async fn steers_complete_when_read_and_cancel_when_not() {
    let mut h = harness();
    assert_eq!(
        h.session.steer("m0", json!("x")).await,
        Err(ClaudeError::NoActiveTurn)
    );
    let (mut cli, uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    h.session.steer("m1", json!("also do this")).await.unwrap();
    h.session.steer("m2", json!("and this")).await.unwrap();
    let first = cli.next().await;
    assert_eq!(first["priority"], "next");
    let _second = cli.next().await;
    cli.emit(
        json!({"type": "user", "isReplay": true, "uuid": first["uuid"], "parent_tool_use_id": null,
        "message": {"role": "user", "content": "also do this"}}),
    );
    // A result that names only the steer still ends this turn.
    cli.emit(json!({"type": "result", "subtype": "success", "result": "ok", "num_turns": 1, "user_message_uuids": [first["uuid"]]}));
    let mut steers = Vec::new();
    loop {
        match h.event().await {
            ClaudeEvent::SteerUpdated { message_id, status } => steers.push((message_id, status)),
            ClaudeEvent::TurnTerminal { .. } => break,
            _ => {}
        }
    }
    assert_eq!(
        steers,
        [
            ("m1".to_owned(), SteerStatus::Pending),
            ("m2".to_owned(), SteerStatus::Pending),
            ("m1".to_owned(), SteerStatus::Completed),
            ("m2".to_owned(), SteerStatus::Cancelled),
        ]
    );
    let _ = uuid;
}

#[tokio::test]
async fn foreign_results_do_not_end_the_turn() {
    let mut h = harness();
    let (cli, uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    cli.emit(json!({"type": "result", "subtype": "success", "result": "", "num_turns": 0, "origin": {"kind": "task-notification"}}));
    cli.emit(json!({"type": "result", "subtype": "success", "result": "other", "num_turns": 1, "user_message_uuid": "someone-else"}));
    cli.emit(json!({"type": "assistant", "parent_tool_use_id": null, "error": "rate_limit", "message": {"id": "m", "content": [{"type": "text", "text": "limit"}]}}));
    cli.emit(json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected", "rateLimitType": "five_hour", "resetsAt": 1900000000}}));
    cli.emit(json!({"type": "result", "subtype": "success", "is_error": true, "result": "You've hit your limit", "num_turns": 1,
        "api_error_status": 429, "user_message_uuid": uuid}));
    let ClaudeEvent::TurnTerminal {
        status,
        failure,
        thread_disposition,
        ..
    } = h.terminal().await
    else {
        unreachable!()
    };
    assert_eq!(status, TurnStatus::Failed);
    let failure = failure.unwrap();
    assert_eq!(failure.class, FailureClass::UsageLimit);
    assert_eq!(thread_disposition, ThreadDisposition::Reusable);
}

#[tokio::test]
async fn interrupt_is_confirmed_by_the_result() {
    let mut h = harness();
    assert_eq!(h.session.interrupt().await, Err(ClaudeError::NoActiveTurn));
    let (mut cli, uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    cli.emit(
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {"id": "m", "content": [
        {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "sleep 99"}}]}}),
    );
    cli.emit(
        json!({"type": "control_request", "request_id": "p1", "request": {"subtype": "can_use_tool",
        "tool_name": "Bash", "input": {"command": "sleep 99"}, "tool_use_id": "toolu_1"}}),
    );
    h.until(|event| {
        matches!(
            event,
            ClaudeEvent::RuntimeRequestUpdated {
                status: RuntimeRequestStatus::Pending,
                ..
            }
        )
        .then_some(())
    })
    .await;
    h.session.interrupt().await.unwrap();
    h.session.interrupt().await.unwrap();
    assert_eq!(
        h.session.steer("m", json!("late")).await,
        Err(ClaudeError::SteerDeclined)
    );
    // The open approval is refused with an interrupt, and Claude is asked to stop.
    let mut saw_deny = false;
    let mut saw_interrupt = false;
    while !(saw_deny && saw_interrupt) {
        let frame = cli.next().await;
        if frame["type"] == "control_response" {
            assert_eq!(frame["response"]["response"]["interrupt"], true);
            saw_deny = true;
        } else {
            assert_eq!(frame["request"]["subtype"], "interrupt");
            cli.respond(frame["request_id"].as_str().unwrap(), json!({}));
            saw_interrupt = true;
        }
    }
    cli.emit(json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "num_turns": 1,
        "errors": ["Request was aborted"], "user_message_uuid": uuid}));
    let mut tool_status = None;
    let terminal = h
        .until(|event| match event {
            ClaudeEvent::ToolUpdated { item, .. } => {
                tool_status = Some(item.status);
                None
            }
            ClaudeEvent::TurnTerminal { .. } => Some(event.clone()),
            _ => None,
        })
        .await;
    assert_eq!(tool_status, Some(ItemStatus::Interrupted));
    let ClaudeEvent::TurnTerminal {
        status, failure, ..
    } = terminal
    else {
        unreachable!()
    };
    assert_eq!((status, failure), (TurnStatus::Interrupted, None));
    assert!(
        !cli.was_shut_down(),
        "a confirmed interrupt keeps the process"
    );
}

#[tokio::test]
async fn an_unconfirmed_interrupt_closes_the_process() {
    let mut h = harness_with(false, Duration::from_millis(40));
    let (cli, _uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    h.session.interrupt().await.unwrap();
    let ClaudeEvent::TurnTerminal {
        status,
        reason,
        thread_disposition,
        ..
    } = h.terminal().await
    else {
        unreachable!()
    };
    assert_eq!(status, TurnStatus::Interrupted);
    assert_eq!(reason.as_deref(), Some("interrupt_timeout"));
    assert_eq!(thread_disposition, ThreadDisposition::Reusable);
    assert!(cli.was_shut_down());
    assert!(h.session.live_query().await.is_none());
    // The next turn resumes the conversation on a new process.
    let (second, _) = h
        .begin(turn("turn-2", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    assert!(second.spec.args.join(" ").contains("--resume native-1"));
}

#[tokio::test]
async fn a_crash_fails_the_turn_without_stderr_and_the_next_turn_resumes() {
    let mut h = harness();
    let (mut cli, _uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    cli.emit(json!({"type": "system", "subtype": "init", "session_id": "native-1"}));
    cli.emit(json!({"type": "system", "subtype": "task_started", "task_id": "bg", "description": "server"}));
    cli.exit(ProcessExit::Signal(9), "secret token sk-ant-abc");
    let lost = h
        .until(|event| match event {
            ClaudeEvent::BackgroundWorkLost { tasks } => Some(tasks.len()),
            _ => None,
        })
        .await;
    assert_eq!(lost, 1);
    let ClaudeEvent::TurnTerminal {
        status,
        failure,
        prompt_dropped,
        ..
    } = h.terminal().await
    else {
        unreachable!()
    };
    let failure = failure.unwrap();
    assert_eq!(status, TurnStatus::Failed);
    assert_eq!(failure.class, FailureClass::TransportError);
    assert_eq!(failure.message, "Claude Agent SDK query failed.");
    assert!(failure.retryable == Some(true) && !prompt_dropped);
    let error = h
        .until(|event| match event {
            ClaudeEvent::SessionUpdated {
                status: SessionStatus::Error,
                last_error,
                ..
            } => last_error.clone(),
            _ => None,
        })
        .await;
    assert!(!error.contains("sk-ant"));
    let (second, _) = h
        .begin(turn("turn-2", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    assert!(second.spec.args.join(" ").contains("--resume native-1"));
}

#[tokio::test]
async fn a_failed_start_drops_the_prompt_and_a_lost_conversation_breaks_the_thread() {
    let mut h = harness_with(true, STOP_CONFIRM_TIMEOUT);
    let session = h.session.clone();
    let started = tokio::spawn(async move {
        session
            .start_turn(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
            .await
    });
    let mut cli = h.spawned.recv().await.unwrap();
    assert!(cli.spec.args.join(" ").contains("--resume native-1"));
    cli.next_control().await;
    cli.exit(
        ProcessExit::Code(1),
        "No conversation found with session ID: native-1",
    );
    started.await.unwrap().unwrap();
    let ClaudeEvent::TurnTerminal {
        status,
        failure,
        prompt_dropped,
        thread_disposition,
        ..
    } = h.terminal().await
    else {
        unreachable!()
    };
    assert_eq!(status, TurnStatus::Failed);
    assert!(prompt_dropped);
    assert_eq!(thread_disposition, ThreadDisposition::Broken);
    let failure = failure.unwrap();
    assert_eq!(
        failure.code.as_deref(),
        Some("claude_conversation_not_found")
    );
    assert_eq!(failure.retryable, Some(false));
    // The conversation is gone, so the retry starts a new native session.
    let (second, _) = h
        .begin(turn("turn-2", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    assert!(second.spec.args.join(" ").contains("--session-id native-1"));
}

#[tokio::test]
async fn close_settles_the_turn_requests_and_process() {
    let mut h = harness();
    let (cli, _uuid) = h
        .begin(turn("turn-1", "claude-x", RuntimeMode::ApprovalRequired))
        .await;
    cli.emit(
        json!({"type": "control_request", "request_id": "p1", "request": {"subtype": "can_use_tool",
        "tool_name": "Bash", "input": {"command": "ls"}, "tool_use_id": "t"}}),
    );
    h.until(|event| {
        matches!(
            event,
            ClaudeEvent::RuntimeRequestUpdated {
                status: RuntimeRequestStatus::Pending,
                ..
            }
        )
        .then_some(())
    })
    .await;
    h.session.close().await;
    h.session.close().await;
    assert!(cli.was_shut_down());
    let mut kinds = Vec::new();
    while let Ok(event) = h.events.try_recv() {
        kinds.push(match event {
            ClaudeEvent::RuntimeRequestUpdated {
                status: RuntimeRequestStatus::Cancelled,
                ..
            } => "request-cancelled",
            ClaudeEvent::TurnTerminal {
                status: TurnStatus::Interrupted,
                ..
            } => "interrupted",
            ClaudeEvent::SessionUpdated {
                status: SessionStatus::Stopped,
                ..
            } => "stopped",
            _ => "other",
        });
    }
    assert_eq!(kinds, ["request-cancelled", "interrupted", "stopped"]);
    assert_eq!(
        h.session
            .start_turn(turn("t", "m", RuntimeMode::FullAccess))
            .await,
        Err(ClaudeError::SessionStopped)
    );
}
