//! Session behavior against a scripted in-memory app-server.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{json, Value};
use t3rs_contracts::{ProviderApprovalDecision, ProviderRequestKind, RuntimeMode, TurnTokenUsage};
use t3rs_provider_codex::app_server::client::ClientOptions;
use t3rs_provider_codex::app_server::CodexAppServerClient;
use t3rs_provider_codex::failure::FailureClass;
use t3rs_provider_codex::schema::{ThreadItem, UserInput};
use t3rs_provider_codex::session::{
    CodexEvent, CodexSession, DeltaKind, SessionError, ThreadOptions, TurnOptions, TurnOutcome,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::mpsc::UnboundedReceiver;

struct Peer {
    lines: tokio::io::Lines<BufReader<DuplexStream>>,
    writer: DuplexStream,
}

impl Peer {
    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
            .await
            .expect("peer read timed out")
            .unwrap()
            .expect("client closed its output");
        serde_json::from_str(&line).unwrap()
    }

    async fn write(&mut self, message: Value) {
        self.writer
            .write_all(format!("{message}\n").as_bytes())
            .await
            .unwrap();
    }

    /// Reads the next client request, checks its method, and answers it.
    async fn answer(&mut self, method: &str, result: Value) -> Value {
        let request = self.read().await;
        assert_eq!(request["method"], method, "unexpected request {request}");
        self.write(json!({"id": request["id"], "result": result}))
            .await;
        request["params"].clone()
    }

    async fn notify(&mut self, method: &str, params: Value) {
        self.write(json!({"method": method, "params": params}))
            .await;
    }
}

type Events = UnboundedReceiver<CodexEvent>;

async fn next(events: &mut Events) -> CodexEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("no event arrived")
        .expect("event stream closed")
}

async fn connect() -> (CodexSession, Events, Peer) {
    let (client_in, peer_out) = tokio::io::duplex(1 << 16);
    let (peer_in, client_out) = tokio::io::duplex(1 << 16);
    let mut peer = Peer {
        lines: BufReader::new(peer_in).lines(),
        writer: peer_out,
    };
    let client =
        CodexAppServerClient::from_streams(client_in, client_out, ClientOptions::default());
    let start = tokio::spawn(CodexSession::start(client, "1.2.3"));
    let params = peer
        .answer(
            "initialize",
            json!({"userAgent": "codex_cli_rs/0.180.1 (Linux)"}),
        )
        .await;
    assert_eq!(params["clientInfo"]["name"], "T3 Code");
    assert_eq!(params["clientInfo"]["version"], "1.2.3");
    assert_eq!(params["capabilities"]["experimentalApi"], true);
    assert_eq!(peer.read().await, json!({"method": "initialized"}));
    let (session, events) = start.await.unwrap().unwrap();
    assert_eq!(session.codex_version.as_deref(), Some("0.180.1"));
    (session, events, peer)
}

fn thread_options(runtime_mode: RuntimeMode) -> ThreadOptions {
    ThreadOptions {
        cwd: Some("/work".into()),
        model: Some("gpt-5".into()),
        runtime_mode,
        service_tier: None,
        config: None,
    }
}

fn turn_options(runtime_mode: RuntimeMode) -> TurnOptions {
    TurnOptions {
        thread_id: "th1".into(),
        input: vec![UserInput::text("hello")],
        cwd: Some("/work".into()),
        model: "gpt-5".into(),
        runtime_mode,
        interaction_mode: "default".into(),
        effort: Some("high".into()),
        reasoning_summary: None,
        service_tier: None,
        cyber_access_program: None,
        additional_context: None,
    }
}

/// Opens thread `th1` and starts turn `tu1` on it.
async fn open_turn(session: &CodexSession, peer: &mut Peer, runtime_mode: RuntimeMode) {
    let options = thread_options(runtime_mode.clone());
    let (opened, params) = tokio::join!(
        session.start_thread(&options),
        peer.answer(
            "thread/start",
            json!({"thread": {"id": "th1"}, "model": "gpt-5"})
        )
    );
    assert_eq!(opened.unwrap().thread.id, "th1");
    assert_eq!(params["cwd"], "/work");
    let (turn, params) = tokio::join!(
        session.start_turn(turn_options(runtime_mode)),
        peer.answer(
            "turn/start",
            json!({"turn": {"id": "tu1", "items": [], "status": "inProgress"}})
        )
    );
    assert_eq!(turn.unwrap().id, "tu1");
    assert_eq!(params["summary"], "auto");
    assert_eq!(params["effort"], "high");
    assert_eq!(
        params["collaborationMode"]["settings"]["reasoning_effort"],
        "high"
    );
}

fn usage(input: u64, output: u64) -> Value {
    json!({
        "inputTokens": input, "cachedInputTokens": 0, "outputTokens": output,
        "reasoningOutputTokens": 0, "totalTokens": input + output
    })
}

#[tokio::test]
async fn streams_a_turn_to_completion_with_token_usage() {
    let (session, mut events, mut peer) = connect().await;
    open_turn(&session, &mut peer, RuntimeMode::AutoAcceptEdits).await;

    let ids = json!({"threadId": "th1", "turnId": "tu1"});
    let with = |extra: Value| {
        let mut merged = ids.clone();
        merged
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        merged
    };
    peer.notify(
        "turn/started",
        json!({"threadId": "th1", "turn": {"id": "tu1", "status": "inProgress"}}),
    )
    .await;
    assert!(
        matches!(next(&mut events).await, CodexEvent::TurnStarted { turn_id, .. } if turn_id == "tu1")
    );

    // Notifications for threads this session never opened are ignored.
    peer.notify(
        "item/agentMessage/delta",
        json!({"threadId": "other", "turnId": "x", "itemId": "m", "delta": "nope"}),
    )
    .await;
    peer.notify(
        "item/agentMessage/delta",
        with(json!({"itemId": "m1", "delta": "Hi"})),
    )
    .await;
    assert_eq!(
        next(&mut events).await,
        CodexEvent::Delta {
            kind: DeltaKind::AgentMessage,
            thread_id: "th1".into(),
            turn_id: "tu1".into(),
            item_id: "m1".into(),
            delta: "Hi".into(),
        }
    );
    peer.notify(
        "item/completed",
        with(json!({"item": {"type": "agentMessage", "id": "m1", "text": "Hi", "phase": "final_answer"}})),
    )
    .await;
    match next(&mut events).await {
        CodexEvent::ItemCompleted {
            item: ThreadItem::AgentMessage(message),
            ..
        } => {
            assert_eq!(message.text, "Hi")
        }
        other => panic!("unexpected {other:?}"),
    }
    peer.notify(
        "thread/tokenUsage/updated",
        with(json!({"tokenUsage": {"total": usage(120, 30), "last": usage(120, 30)}})),
    )
    .await;
    peer.notify(
        "model/rerouted",
        with(json!({"fromModel": "gpt-5", "toModel": "gpt-5-mini"})),
    )
    .await;
    assert!(matches!(
        next(&mut events).await,
        CodexEvent::ModelRerouted { .. }
    ));
    peer.notify(
        "turn/completed",
        json!({"threadId": "th1", "turn": {"id": "tu1", "status": "completed", "items": []}}),
    )
    .await;
    match next(&mut events).await {
        CodexEvent::TurnCompleted {
            outcome,
            failure,
            token_usage,
            prompt_dropped,
            ..
        } => {
            assert_eq!(outcome, TurnOutcome::Completed);
            assert_eq!(failure, None);
            assert!(!prompt_dropped);
            match token_usage {
                TurnTokenUsage::Complete(usage) => {
                    assert_eq!((usage.input_tokens, usage.output_tokens), (120, 30));
                    assert_eq!(usage.models, Some(vec!["gpt-5-mini".to_owned()]));
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        other => panic!("unexpected {other:?}"),
    }
    session.close().await;
}

#[tokio::test]
async fn command_approval_round_trip_and_session_allowance() {
    let (session, mut events, mut peer) = connect().await;
    open_turn(&session, &mut peer, RuntimeMode::ApprovalRequired).await;

    let approval = json!({"threadId": "th1", "turnId": "tu1", "itemId": "c1", "command": "rm -rf x", "cwd": "/work"});
    peer.write(json!({"id": "srv-1", "method": "item/commandExecution/requestApproval", "params": approval}))
        .await;
    let request_id = match next(&mut events).await {
        CodexEvent::ApprovalRequested {
            request_id,
            kind,
            prompt,
            ..
        } => {
            assert_eq!(kind, ProviderRequestKind::Command);
            assert_eq!(prompt.as_deref(), Some("rm -rf x\ncwd /work"));
            request_id
        }
        other => panic!("unexpected {other:?}"),
    };
    assert!(matches!(
        session.respond_to_user_input(&request_id, BTreeMap::new()),
        Err(SessionError::WrongAnswerKind(_))
    ));
    session
        .respond_to_approval(&request_id, ProviderApprovalDecision::AcceptAlways)
        .unwrap();
    assert_eq!(
        peer.read().await,
        json!({"id": "srv-1", "result": {"decision": "acceptForSession"}})
    );
    assert_eq!(
        next(&mut events).await,
        CodexEvent::RequestClosed {
            request_id: request_id.clone(),
            answered: true
        }
    );
    assert!(matches!(
        session.respond_to_approval(&request_id, ProviderApprovalDecision::Accept),
        Err(SessionError::UnknownRequest(_))
    ));

    // The session grant answers the next command approval without asking.
    peer.write(json!({"id": "srv-2", "method": "item/commandExecution/requestApproval", "params": approval}))
        .await;
    assert_eq!(
        peer.read().await,
        json!({"id": "srv-2", "result": {"decision": "acceptForSession"}})
    );

    // Unknown threads are refused rather than surfaced.
    peer.write(json!({
        "id": "srv-3", "method": "item/fileChange/requestApproval",
        "params": {"threadId": "ghost", "turnId": "t", "itemId": "f"}
    }))
    .await;
    let refused = peer.read().await;
    assert_eq!(refused["id"], "srv-3");
    assert_eq!(refused["error"]["code"], -32603);
    session.close().await;
}

#[tokio::test]
async fn full_access_accepts_plain_commands_but_asks_for_network() {
    let (session, mut events, mut peer) = connect().await;
    open_turn(&session, &mut peer, RuntimeMode::FullAccess).await;
    peer.write(json!({
        "id": 1, "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "th1", "turnId": "tu1", "itemId": "c1", "command": "ls"}
    }))
    .await;
    assert_eq!(
        peer.read().await,
        json!({"id": 1, "result": {"decision": "accept"}})
    );
    peer.write(json!({
        "id": 2, "method": "item/commandExecution/requestApproval",
        "params": {"threadId": "th1", "turnId": "tu1", "itemId": "c2", "command": "curl",
            "networkApprovalContext": {"host": "example.com", "protocol": "https"}}
    }))
    .await;
    let CodexEvent::ApprovalRequested { request_id, .. } = next(&mut events).await else {
        panic!("expected an approval request")
    };
    session
        .respond_to_approval(&request_id, ProviderApprovalDecision::Decline)
        .unwrap();
    assert_eq!(
        peer.read().await,
        json!({"id": 2, "result": {"decision": "decline"}})
    );
    session.close().await;
}

#[tokio::test]
async fn turn_end_cancels_open_questions_and_reports_failure() {
    let (session, mut events, mut peer) = connect().await;
    open_turn(&session, &mut peer, RuntimeMode::ApprovalRequired).await;

    peer.write(json!({
        "id": 7, "method": "item/tool/requestUserInput",
        "params": {"threadId": "th1", "turnId": "tu1", "itemId": "q", "questions": [
            {"id": "q1", "header": "Pick", "question": "Which?", "options": [{"label": "A", "description": ""}]}
        ]}
    }))
    .await;
    let CodexEvent::UserInputRequested {
        request_id,
        questions,
        ..
    } = next(&mut events).await
    else {
        panic!("expected a user input request")
    };
    assert_eq!(questions[0].options[0].label, "A");

    peer.notify("error", json!({
        "threadId": "th1", "turnId": "tu1", "willRetry": true,
        "error": {"message": "Reconnecting... 2/5", "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": null}}}
    }))
    .await;
    match next(&mut events).await {
        CodexEvent::Retrying {
            attempt,
            max_attempts,
            code,
            ..
        } => {
            assert_eq!((attempt, max_attempts), (2, Some(5)));
            assert_eq!(code.as_deref(), Some("responseStreamDisconnected"));
        }
        other => panic!("unexpected {other:?}"),
    }
    peer.notify(
        "account/rateLimits/updated",
        json!({"rateLimits": {
            "primary": {"usedPercent": 100.0, "resetsAt": 1_800_000_000}
        }}),
    )
    .await;
    assert!(
        matches!(next(&mut events).await, CodexEvent::UsageLimitsUpdated(update) if update.windows.len() == 1)
    );
    peer.notify("error", json!({
        "threadId": "th1", "turnId": "tu1", "willRetry": false,
        "error": {"message": "You've hit your usage limit.", "codexErrorInfo": "usageLimitExceeded"}
    }))
    .await;
    peer.notify(
        "turn/completed",
        json!({"threadId": "th1", "turn": {
            "id": "tu1", "status": "failed", "items": [],
            "error": {"message": "You've hit your usage limit.", "codexErrorInfo": "other"}
        }}),
    )
    .await;

    // The question closes unanswered; Codex gets an empty answer set.
    assert_eq!(
        peer.read().await,
        json!({"id": 7, "result": {"answers": {}}})
    );
    let mut closed = false;
    let mut completed = false;
    for _ in 0..2 {
        match next(&mut events).await {
            CodexEvent::RequestClosed {
                request_id: id,
                answered,
            } => {
                assert_eq!((id, answered), (request_id.clone(), false));
                closed = true;
            }
            CodexEvent::TurnCompleted {
                outcome,
                failure,
                reset_at,
                token_usage,
                ..
            } => {
                assert_eq!(outcome, TurnOutcome::Failed);
                let failure = failure.unwrap();
                // The vague completion error keeps the notification's evidence.
                assert_eq!(failure.class, FailureClass::UsageLimit);
                assert_eq!(failure.code.as_deref(), Some("usageLimitExceeded"));
                assert_eq!(reset_at.as_deref(), Some("2027-01-15T08:00:00.000Z"));
                assert!(matches!(token_usage, TurnTokenUsage::Partial(_)));
                completed = true;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(closed && completed);
    session.close().await;
}

#[tokio::test]
async fn interrupt_marks_a_completed_turn_interrupted_and_detects_dropped_prompt() {
    let (session, mut events, mut peer) = connect().await;
    open_turn(&session, &mut peer, RuntimeMode::Auto).await;
    let (result, params) = tokio::join!(
        session.interrupt_turn("th1", "tu1"),
        peer.answer("turn/interrupt", json!({}))
    );
    result.unwrap();
    assert_eq!(params, json!({"threadId": "th1", "turnId": "tu1"}));
    peer.notify(
        "turn/completed",
        json!({"threadId": "th1", "turn": {"id": "tu1", "status": "interrupted", "items": []}}),
    )
    .await;
    match next(&mut events).await {
        CodexEvent::TurnCompleted {
            outcome,
            prompt_dropped,
            ..
        } => {
            assert_eq!(outcome, TurnOutcome::Interrupted);
            assert!(prompt_dropped, "Codex never echoed the user message");
        }
        other => panic!("unexpected {other:?}"),
    }
    session.close().await;
}

#[tokio::test]
async fn resume_unarchives_and_exit_is_reported() {
    let (session, mut events, mut peer) = connect().await;
    let options = thread_options(RuntimeMode::Auto);
    let resume = session.resume_thread("th9", &options);
    let script = async {
        let request = peer.read().await;
        assert_eq!(request["method"], "thread/resume");
        assert_eq!(request["params"]["excludeTurns"], true);
        assert_eq!(request["params"]["approvalsReviewer"], "auto_review");
        assert_eq!(request["params"]["sandbox"], "workspace-write");
        peer.write(json!({"id": request["id"], "error": {"code": -32600, "message": "session th9 is archived; run codex unarchive"}}))
            .await;
        peer.answer("thread/unarchive", json!({})).await;
        peer.answer(
            "thread/resume",
            json!({"thread": {"id": "th9"}, "model": "gpt-5"}),
        )
        .await;
    };
    let (resumed, ()) = tokio::join!(resume, script);
    assert_eq!(resumed.unwrap().thread.id, "th9");

    drop(peer);
    assert!(matches!(
        next(&mut events).await,
        CodexEvent::SessionExited { .. }
    ));
    assert!(session.read_thread("th9", false).await.is_err());
}
