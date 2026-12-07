use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::error::{ClaudeError, StartupPhase};
use crate::options::{make_query_options, CompiledModelSelection, QueryOptions, QueryOptionsInput};
use crate::policy::PermissionMode;
use crate::query::*;
use crate::testing::{FakeCli, FakeSpawner};
use crate::transport::{ProcessExit, TransportError};

struct Handler;

#[async_trait]
impl ControlHandler for Handler {
    async fn handle(&self, subtype: &str, request: Value) -> Result<Value, String> {
        match subtype {
            "can_use_tool" if request["tool_name"] == "Slow" => {
                std::future::pending::<()>().await;
                unreachable!()
            }
            "can_use_tool" => Ok(json!({"behavior": "allow", "updatedInput": request["input"]})),
            other => Err(format!("unsupported {other}")),
        }
    }
}

fn options(mcp: bool) -> QueryOptions {
    make_query_options(QueryOptionsInput {
        selection: CompiledModelSelection::new("claude-x"),
        native_thread_id: "native-1",
        runtime_instructions: "rules",
        mcp_servers: mcp.then(|| {
            json!({"t3-code": {"type": "http", "url": "http://x", "headers": {"Authorization": "Bearer secret"}}})
                .as_object()
                .unwrap()
                .clone()
        }),
        ..Default::default()
    })
}

type Opened = Result<(Query, mpsc::UnboundedReceiver<QueryEvent>), ClaudeError>;

fn start(
    options: QueryOptions,
    timeouts: QueryTimeouts,
) -> (
    tokio::task::JoinHandle<Opened>,
    mpsc::UnboundedReceiver<FakeCli>,
    Arc<FakeSpawner>,
) {
    let (spawner, spawned) = FakeSpawner::new();
    let open = QueryOpen {
        spawner: spawner.clone(),
        handler: Arc::new(Handler),
        options,
        default_command: "claude".into(),
        timeouts,
    };
    (tokio::spawn(Query::open(open)), spawned, spawner)
}

async fn opened() -> (Query, mpsc::UnboundedReceiver<QueryEvent>, FakeCli) {
    let (task, mut spawned, _) = start(options(false), QueryTimeouts::default());
    let mut cli = spawned.recv().await.unwrap();
    cli.initialize().await;
    let (query, events) = task.await.unwrap().unwrap();
    (query, events, cli)
}

#[tokio::test]
async fn opens_initializes_and_registers_mcp_over_stdin() {
    let (task, mut spawned, _) = start(options(true), QueryTimeouts::default());
    let mut cli = spawned.recv().await.unwrap();
    assert_eq!(cli.spec.command, "claude");
    assert!(
        !cli.spec.args.join(" ").contains("secret"),
        "credentials stay off argv"
    );
    let init = cli.initialize().await;
    assert_eq!(init["appendSystemPrompt"], "rules");
    let (id, request) = cli.next_control().await;
    assert_eq!(request["subtype"], "mcp_set_servers");
    assert_eq!(
        request["servers"]["t3-code"]["headers"]["Authorization"],
        "Bearer secret"
    );
    cli.respond(
        &id,
        json!({"added": [], "errors": {"t3-code": "401 Bearer secret"}}),
    );
    let (query, _events) = task.await.unwrap().unwrap();
    assert_eq!(query.failed_mcp_servers(), ["t3-code"]);
    assert_eq!(query.initialization()["commands"], json!([]));
}

#[tokio::test]
async fn control_requests_round_trip() {
    let (query, mut events, mut cli) = opened().await;
    query.offer("u-1", json!("hello"), None).unwrap();
    let user = cli.next().await;
    assert_eq!(user["uuid"], "u-1");
    assert_eq!(user["session_id"], "native-1");

    let pending = tokio::spawn({
        let query = query.clone();
        async move { query.set_permission_mode(PermissionMode::Plan).await }
    });
    let (id, request) = cli.next_control().await;
    assert_eq!(
        request,
        json!({"subtype": "set_permission_mode", "mode": "plan"})
    );
    cli.respond(&id, json!({}));
    pending.await.unwrap().unwrap();

    let pending = tokio::spawn({
        let query = query.clone();
        async move { query.set_model("claude-y").await }
    });
    let (id, _) = cli.next_control().await;
    cli.respond_error(&id, "model claude-y unavailable for key sk-abc");
    let error = pending.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "Claude Agent SDK query failed.");
    assert!(matches!(error, ClaudeError::Query { method, .. } if method == "setModel"));

    let pending = tokio::spawn({
        let query = query.clone();
        async move { query.mcp_authenticate("docs").await }
    });
    let (id, request) = cli.next_control().await;
    assert_eq!(request["serverName"], "docs");
    cli.respond(
        &id,
        json!({"authUrl": "https://auth", "requiresUserAction": true}),
    );
    assert_eq!(
        pending.await.unwrap().unwrap().as_deref(),
        Some("https://auth")
    );

    let pending = tokio::spawn({
        let query = query.clone();
        async move { query.list_permission_rules().await }
    });
    let (id, _) = cli.next_control().await;
    cli.respond(&id, json!({"state": {"rules": [{"behavior": "ask", "rule": "Bash(rm:*)", "notInEffect": true}]}}));
    assert_eq!(
        pending.await.unwrap().unwrap(),
        vec![PermissionRule {
            behavior: RuleBehavior::Ask,
            rule: "Bash(rm:*)".into(),
            not_in_effect: true
        }]
    );
    let pending = tokio::spawn({
        let query = query.clone();
        async move { query.list_permission_rules().await }
    });
    let (id, _) = cli.next_control().await;
    cli.respond(&id, json!({"state": {"rules": [], "errors": ["bad file"]}}));
    assert!(pending.await.unwrap().is_err());

    cli.emit_raw("not json at all");
    cli.emit(json!({"type": "system", "subtype": "init", "session_id": "native-1"}));
    assert!(
        matches!(events.recv().await, Some(QueryEvent::Message(frame)) if frame["subtype"] == "init")
    );
}

#[tokio::test]
async fn answers_and_withdraws_inbound_requests() {
    let (_query, _events, mut cli) = opened().await;
    cli.emit(json!({"type": "control_request", "request_id": "c1",
        "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "ls"}}}));
    let reply = cli.next().await;
    assert_eq!(reply["response"]["request_id"], "c1");
    assert_eq!(
        reply["response"]["response"]["updatedInput"],
        json!({"command": "ls"})
    );

    cli.emit(
        json!({"type": "control_request", "request_id": "c2", "request": {"subtype": "mystery"}}),
    );
    let reply = cli.next().await;
    assert_eq!(
        reply["response"],
        json!({"subtype": "error", "request_id": "c2", "error": "unsupported mystery"})
    );

    // A withdrawn request is dropped and never answered.
    cli.emit(json!({"type": "control_request", "request_id": "c3",
        "request": {"subtype": "can_use_tool", "tool_name": "Slow", "input": {}}}));
    cli.emit(json!({"type": "control_cancel_request", "request_id": "c3"}));
    cli.emit(json!({"type": "control_request", "request_id": "c4",
        "request": {"subtype": "can_use_tool", "tool_name": "Read", "input": {}}}));
    assert_eq!(cli.next().await["response"]["request_id"], "c4");
}

#[tokio::test]
async fn close_stops_the_process_and_fails_pending_requests() {
    let (query, mut events, mut cli) = opened().await;
    let pending = tokio::spawn({
        let query = query.clone();
        async move { query.interrupt().await }
    });
    cli.next_control().await;
    query.close().await;
    assert!(cli.was_shut_down());
    assert_eq!(pending.await.unwrap(), Err(ClaudeError::SessionStopped));
    assert_eq!(events.recv().await, Some(QueryEvent::Ended(Ok(()))));
    assert_eq!(query.set_model("x").await, Err(ClaudeError::SessionStopped));
    assert_eq!(
        query.offer("u", json!("x"), None),
        Err(ClaudeError::SessionStopped)
    );
}

#[tokio::test]
async fn startup_failures_are_curated() {
    // Root refusal: explained only on stderr.
    let (task, mut spawned, _) = start(options(false), QueryTimeouts::default());
    let mut cli = spawned.recv().await.unwrap();
    cli.next_control().await;
    cli.exit(ProcessExit::Code(1), "--dangerously-skip-permissions cannot be used with root/sudo privileges for security reasons");
    assert_eq!(task.await.unwrap().err(), Some(ClaudeError::RootRefusal));

    // Missing conversation on resume.
    let (task, mut spawned, _) = start(options(false), QueryTimeouts::default());
    let mut cli = spawned.recv().await.unwrap();
    cli.next_control().await;
    cli.exit(
        ProcessExit::Code(1),
        "No conversation found with session ID: abc",
    );
    assert_eq!(
        task.await.unwrap().err(),
        Some(ClaudeError::ConversationNotFound)
    );

    // Any other stderr stays out of the error.
    let (task, mut spawned, _) = start(options(false), QueryTimeouts::default());
    let mut cli = spawned.recv().await.unwrap();
    cli.next_control().await;
    cli.exit(
        ProcessExit::Signal(9),
        "private path /home/me/key.pem: Operation not permitted",
    );
    let error = task.await.unwrap().err().unwrap();
    let text = error.to_string();
    assert!(text.starts_with("Claude Code process terminated by signal 9 before it started."));
    assert!(text.contains("EPERM") && !text.contains("key.pem"));
    assert_eq!(error.code(), "process_killed_by_signal");

    // Spawn failure.
    let (spawner, _spawned) = FakeSpawner::new();
    spawner.fail_next(TransportError::Spawn("not found".into()));
    let result = Query::open(QueryOpen {
        spawner,
        handler: Arc::new(Handler),
        options: options(false),
        default_command: "claude".into(),
        timeouts: QueryTimeouts::default(),
    })
    .await;
    assert!(matches!(result.err(), Some(ClaudeError::Query { method, .. }) if method == "query"));
}

#[tokio::test]
async fn boot_and_registration_have_deadlines() {
    let timeouts = QueryTimeouts {
        boot: Duration::from_millis(30),
        mcp_registration: Duration::from_millis(30),
    };
    let (task, mut spawned, _) = start(options(true), timeouts);
    let mut cli = spawned.recv().await.unwrap();
    cli.next_control().await;
    assert_eq!(
        task.await.unwrap().err(),
        Some(ClaudeError::McpRegistrationTimeout {
            phase: StartupPhase::Initialize
        })
    );
    assert!(
        cli.was_shut_down(),
        "a timed-out CLI is stopped before any retry"
    );

    let (task, mut spawned, _) = start(options(true), timeouts);
    let mut cli = spawned.recv().await.unwrap();
    cli.initialize().await;
    cli.next_control().await;
    assert_eq!(
        task.await.unwrap().err(),
        Some(ClaudeError::McpRegistrationTimeout {
            phase: StartupPhase::SetMcpServers
        })
    );
    assert!(cli.was_shut_down());
}

#[tokio::test]
async fn a_crash_after_start_ends_the_stream_without_stderr() {
    let (query, mut events, mut cli) = opened().await;
    let pending = tokio::spawn({
        let query = query.clone();
        async move { query.stop_task("t1").await }
    });
    cli.next_control().await;
    cli.exit(ProcessExit::Code(137), "secret stack trace");
    assert_eq!(pending.await.unwrap(), Err(ClaudeError::SessionStopped));
    let Some(QueryEvent::Ended(Err(error))) = events.recv().await else {
        panic!("ended")
    };
    assert_eq!(error.to_string(), "Claude Agent SDK query failed.");
    assert!(
        matches!(error, ClaudeError::Query { detail, .. } if detail == "Claude Code process exited with code 137")
    );
}

#[tokio::test]
async fn a_missing_conversation_result_names_the_exit() {
    let (_query, mut events, mut cli) = opened().await;
    cli.emit(
        json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
        "errors": ["No conversation found with session ID: native-1"]}),
    );
    assert!(matches!(events.recv().await, Some(QueryEvent::Message(_))));
    cli.exit(ProcessExit::Code(1), "");
    assert_eq!(
        events.recv().await,
        Some(QueryEvent::Ended(Err(ClaudeError::ConversationNotFound)))
    );
}

#[tokio::test]
async fn dropping_every_handle_stops_the_process() {
    let (query, mut events, cli) = opened().await;
    drop(query);
    assert_eq!(events.recv().await, Some(QueryEvent::Ended(Ok(()))));
    assert!(cli.was_shut_down());
}
