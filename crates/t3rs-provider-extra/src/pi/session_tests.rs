//! Drives [`PiSession`] against a scripted Pi peer.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use t3rs_contracts::{
    MessageId, NodeId, OrchestrationV2ProviderThread, ProviderApprovalDecision, ProviderInstanceId,
    ProviderSessionId, RunAttemptId, RunId, RuntimeMode, RuntimeRequestId, ThreadId,
};
use tokio::sync::{broadcast, mpsc};

use super::rpc::PiRpc;
use super::session::{PiSession, PiSessionConfig};
use crate::runtime::adapter::{
    EnsureThreadInput, EventStreamItem, InterruptInput, RuntimeRequestResponseInput,
    SessionRuntime, SteerInput, TurnInput, TurnMessage,
};
use crate::runtime::clock::ManualClock;
use crate::runtime::ids::SequentialIds;
use crate::runtime::model::{ModelSelection, RuntimePolicy};
use crate::runtime::process::Inbound;
use crate::runtime::transport::memory_transport;

/// A Pi that answers correlated requests from a table and records everything it was sent.
struct FakePi {
    sent: Arc<Mutex<Vec<Value>>>,
    inbound: mpsc::UnboundedSender<Inbound>,
    /// When set, the test answers prompts itself.
    manual_prompts: Arc<std::sync::atomic::AtomicBool>,
}

impl FakePi {
    fn emit(&self, value: Value) {
        self.inbound.send(Inbound::Line(value.to_string())).unwrap();
    }

    /// Lets every queued line reach the fake before reading what it saw.
    async fn drain(&self) {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }

    async fn sent_of(&self, kind: &str) -> Vec<Value> {
        self.drain().await;
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record["type"] == kind)
            .cloned()
            .collect()
    }
}

struct Harness {
    session: PiSession,
    pi: FakePi,
    events: broadcast::Receiver<EventStreamItem>,
    selection: ModelSelection,
}

fn harness() -> Harness {
    let (transport, mut peer) = memory_transport();
    let (rpc, events) = PiRpc::connect(transport);
    let instance_id = ProviderInstanceId::new("pi-main");
    let selection = ModelSelection::new(instance_id.clone(), "default");
    let session = PiSession::start(
        PiSessionConfig {
            instance_id,
            provider_session_id: ProviderSessionId::new("provider-session:test"),
            thread_id: ThreadId::new("thread-1"),
            cwd: "/work".to_owned(),
            model_selection: selection.clone(),
            clock: Arc::new(ManualClock::default()),
            ids: Arc::new(SequentialIds::default()),
        },
        rpc,
        events,
    );
    let sent = Arc::new(Mutex::new(Vec::new()));
    let state = Arc::new(Mutex::new(json!({
        "sessionFile": "/sessions/a.jsonl",
        "model": {"provider": "anthropic", "id": "sonnet", "contextWindow": 200_000},
        "thinkingLevel": "medium",
        "isStreaming": false,
        "isCompacting": false,
        "pendingMessageCount": 0,
    })));
    let manual_prompts = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let manual = Arc::clone(&manual_prompts);
    let pi = FakePi {
        manual_prompts,
        sent: Arc::clone(&sent),
        inbound: peer.send.clone(),
    };
    let inbound = peer.send.clone();
    tokio::spawn(async move {
        while let Some(line) = peer.received.recv().await {
            let record: Value = serde_json::from_str(&line).unwrap();
            sent.lock().unwrap().push(record.clone());
            let command = record["type"].as_str().unwrap_or("").to_owned();
            let Some(id) = record["id"].as_str() else {
                continue;
            };
            let manual_prompt =
                command == "prompt" && manual.load(std::sync::atomic::Ordering::SeqCst);
            if command == "extension_ui_response" || manual_prompt {
                continue;
            }
            let data = match command.as_str() {
                "get_state" => state.lock().unwrap().clone(),
                "get_available_models" => json!({"models": [
                    {"provider": "anthropic", "id": "sonnet", "contextWindow": 200_000},
                    {"provider": "openai", "id": "gpt", "contextWindow": 128_000},
                ]}),
                "get_entries" => json!({"leafId": "e2", "entries": [
                    {"id": "e1", "parentId": null, "type": "message", "message": {"role": "user"}},
                    {"id": "e2", "parentId": "e1", "type": "message", "message": {"role": "assistant"}},
                ]}),
                "get_session_stats" => {
                    json!({"contextUsage": {"tokens": 1200, "contextWindow": 200_000}})
                }
                "get_messages" => json!({"messages": [
                    {"role": "user", "content": "hello", "timestamp": 1_767_225_600_000_i64},
                    {"role": "toolResult", "content": "ignored"},
                    {"role": "assistant", "content": [{"type": "text", "text": "hi"}, {"type": "thinking", "thinking": "x"}]},
                ]}),
                "set_model" => {
                    json!({"provider": record["provider"], "id": record["modelId"], "contextWindow": 128_000})
                }
                "clear_queue" => json!({"steering": ["queued steer"], "followUp": []}),
                "prompt" => json!({"disposition": "started"}),
                _ => json!({}),
            };
            let response = json!({"type": "response", "id": id, "command": command, "success": true, "data": data});
            let _ = inbound.send(Inbound::Line(response.to_string()));
        }
    });
    let events = session.subscribe_events();
    Harness {
        session,
        pi,
        events,
        selection,
    }
}

impl Harness {
    async fn ensure_thread(&self) -> OrchestrationV2ProviderThread {
        self.session
            .ensure_thread(EnsureThreadInput {
                thread_id: ThreadId::new("thread-1"),
                title: None,
                model_selection: self.selection.clone(),
                runtime_policy: RuntimePolicy::new(RuntimeMode::FullAccess, Some("/work".into())),
                provider_session_id: None,
                existing_provider_thread: None,
                force_new_native_thread: false,
            })
            .await
            .unwrap()
    }

    fn turn_input(&self, thread: &OrchestrationV2ProviderThread, text: &str) -> TurnInput {
        TurnInput {
            app_thread: None,
            thread_id: ThreadId::new("thread-1"),
            run_id: RunId::new("run-1"),
            run_ordinal: 1,
            native_thread_has_turns: None,
            provider_turn_ordinal: 1,
            restart_continuation_of_run_id: None,
            resume: false,
            attempt_id: RunAttemptId::new("attempt-1"),
            root_node_id: NodeId::new("node-root"),
            provider_thread: thread.clone(),
            message: TurnMessage::text(MessageId::new("message-1"), text),
            model_selection: self.selection.clone(),
            runtime_policy: RuntimePolicy::new(RuntimeMode::FullAccess, Some("/work".into())),
            app_context: Vec::new(),
        }
    }

    /// Collects events as JSON until one matches, or the stream fails.
    async fn until(&mut self, done: impl Fn(&Value) -> bool) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let item =
                tokio::time::timeout(std::time::Duration::from_secs(120), self.events.recv())
                    .await
                    .unwrap_or_else(|_| panic!("timed out; saw {seen:#?}"))
                    .unwrap();
            match item {
                Ok(event) => {
                    let value = serde_json::to_value(&event).unwrap();
                    let stop = done(&value);
                    seen.push(value);
                    if stop {
                        return seen;
                    }
                }
                Err(error) => {
                    seen.push(json!({"type": "stream.failed", "error": error.to_string()}));
                    return seen;
                }
            }
        }
    }

    async fn until_terminal(&mut self) -> Vec<Value> {
        self.until(|event| event["type"] == "turn.terminal").await
    }
}

fn of_type<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events
        .iter()
        .filter(|event| event["type"] == kind)
        .collect()
}

fn turn_id(events: &[Value]) -> t3rs_contracts::ProviderTurnId {
    let turn = of_type(events, "provider_turn.updated")[0];
    t3rs_contracts::ProviderTurnId::new(turn["providerTurn"]["id"].as_str().unwrap())
}

#[tokio::test(start_paused = true)]
async fn a_turn_streams_text_runs_a_tool_and_settles_with_tree_refs() {
    let mut h = harness();
    let thread = h.ensure_thread().await;
    assert_eq!(
        thread
            .native_thread_ref
            .as_ref()
            .unwrap()
            .native_id
            .as_deref(),
        Some("/sessions/a.jsonl")
    );
    assert_eq!(
        h.session.model_context_window(&ModelSelection::new(
            ProviderInstanceId::new("pi-main"),
            "openai/gpt"
        )),
        Some(128_000)
    );
    h.session
        .start_turn(h.turn_input(&thread, "hello"))
        .await
        .unwrap();
    let prompt = &h.pi.sent_of("prompt").await[0];
    assert_eq!(prompt["message"], "hello");
    assert_eq!(prompt["streamingBehavior"], "steer");
    // The inherited default model is never sent to Pi.
    assert!(h.pi.sent_of("set_model").await.is_empty());

    h.pi.emit(json!({"type": "agent_start"}));
    h.pi.emit(json!({"type": "message_start", "message": {"role": "assistant"}}));
    h.pi.emit(
        json!({"type": "message_update", "usage": {"totalTokens": 900, "input": 800, "output": 100},
        "assistantMessageEvent": {"type": "text_delta", "contentIndex": 0, "delta": "Hel"}}),
    );
    h.pi.emit(json!({"type": "message_update",
        "assistantMessageEvent": {"type": "text_end", "contentIndex": 0, "content": "Hello!"}}));
    h.pi.emit(json!({"type": "message_end", "message": {"role": "assistant", "provider": "anthropic", "model": "sonnet"}}));
    h.pi.emit(json!({"type": "tool_execution_start", "toolCallId": "call-1", "toolName": "bash", "args": {"command": "ls"}}));
    h.pi.emit(
        json!({"type": "tool_execution_update", "toolCallId": "call-1", "toolName": "bash",
        "partialResult": {"content": [{"type": "text", "text": "a\n"}]}}),
    );
    h.pi.emit(
        json!({"type": "tool_execution_update", "toolCallId": "call-1", "toolName": "bash",
        "partialResult": {"content": [{"type": "text", "text": "a\nb\n"}]}}),
    );
    h.pi.emit(
        json!({"type": "tool_execution_end", "toolCallId": "call-1", "toolName": "bash",
        "result": {"content": [{"type": "text", "text": "a\nb\n"}], "details": {"exitCode": 0}}}),
    );
    h.pi.emit(json!({"type": "agent_settled"}));

    let events = h.until_terminal().await;
    let terminal = events.last().unwrap();
    assert_eq!(terminal["status"], "completed");
    assert_eq!(terminal["threadDisposition"], "reusable");

    let messages = of_type(&events, "message.updated");
    let last_message = messages.last().unwrap();
    assert_eq!(last_message["message"]["text"], "Hello!");
    assert_eq!(last_message["message"]["streaming"], false);

    let deltas: Vec<&str> = of_type(&events, "command_output.delta")
        .iter()
        .map(|event| event["chunk"].as_str().unwrap())
        .collect();
    assert_eq!(
        deltas,
        vec!["a\n", "b\n"],
        "only the unseen suffix is streamed"
    );

    let command = events
        .iter()
        .rev()
        .find(|event| event["turnItem"]["type"] == "command_execution")
        .unwrap();
    assert_eq!(command["turnItem"]["status"], "completed");
    assert_eq!(command["turnItem"]["input"], "ls");
    assert_eq!(command["turnItem"]["exitCode"], 0);

    let turns = of_type(&events, "provider_turn.updated");
    let live_usage = turns
        .iter()
        .find(|turn| turn["providerTurn"]["tokenUsage"]["usedTokens"] == 900);
    assert!(
        live_usage.is_some(),
        "live usage uses the cached context window"
    );
    let final_turn = turns.last().unwrap();
    assert_eq!(final_turn["providerTurn"]["status"], "completed");
    assert_eq!(final_turn["providerTurn"]["model"], "anthropic/sonnet");
    assert_eq!(final_turn["providerTurn"]["tokenUsage"]["usedTokens"], 1200);
    assert_eq!(final_turn["providerTurn"]["tokenUsage"]["inputTokens"], 800);

    let threads = of_type(&events, "provider_thread.updated");
    let final_thread = threads.last().unwrap();
    assert_eq!(final_thread["providerThread"]["status"], "idle");
    assert_eq!(
        final_thread["providerThread"]["nativeConversationHeadRef"]["nativeId"],
        "e2"
    );
    assert_eq!(h.session.provider_session().status.as_str(), "ready");
}

#[tokio::test(start_paused = true)]
async fn selecting_a_model_and_thinking_level_configures_pi_before_the_prompt() {
    let mut h = harness();
    let thread = h.ensure_thread().await;
    let mut input = h.turn_input(&thread, "hi");
    input.model_selection = serde_json::from_value(json!({
        "instanceId": "pi-main",
        "model": "openai/gpt",
        "options": [{"id": "thinking", "value": "high"}],
    }))
    .unwrap();
    h.session.start_turn(input).await.unwrap();
    h.pi.drain().await;
    let sent = h.pi.sent.lock().unwrap().clone();
    let order: Vec<&str> = sent
        .iter()
        .map(|record| record["type"].as_str().unwrap())
        .filter(|kind| matches!(*kind, "set_model" | "set_thinking_level" | "prompt"))
        .collect();
    assert_eq!(order, vec!["set_model", "set_thinking_level", "prompt"]);
    let set_model = &h.pi.sent_of("set_model").await[0];
    assert_eq!(set_model["provider"], "openai");
    assert_eq!(set_model["modelId"], "gpt");
    assert_eq!(
        h.session.provider_session().model.as_deref(),
        Some("openai/gpt")
    );
    h.pi.emit(json!({"type": "agent_settled"}));
    h.until_terminal().await;
}

#[tokio::test(start_paused = true)]
async fn a_malformed_model_slug_refuses_the_turn_before_any_prompt() {
    let h = harness();
    let thread = h.ensure_thread().await;
    let mut input = h.turn_input(&thread, "hi");
    input.model_selection = ModelSelection::new(ProviderInstanceId::new("pi-main"), "nomodel");
    let error = h.session.start_turn(input).await.unwrap_err();
    assert!(format!("{error:?}").contains("provider/model"), "{error:?}");
    assert!(h.pi.sent_of("prompt").await.is_empty());
    // The refusal left no turn behind.
    h.session
        .start_turn(h.turn_input(&thread, "hi"))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn confirm_dialogs_become_approvals_and_session_grants_are_remembered() {
    let mut h = harness();
    let thread = h.ensure_thread().await;
    h.session
        .start_turn(h.turn_input(&thread, "edit it"))
        .await
        .unwrap();
    h.pi.emit(json!({"type": "agent_start"}));
    h.pi.emit(
        json!({"type": "extension_ui_request", "id": "ui-1", "method": "confirm",
        "title": "Allow edit?", "message": "src/main.rs"}),
    );
    let events = h
        .until(|event| event["turnItem"]["type"] == "approval_request")
        .await;
    let request = of_type(&events, "runtime_request.updated")[0];
    assert_eq!(request["runtimeRequest"]["status"], "pending");
    assert_eq!(
        request["runtimeRequest"]["responseCapability"]["type"],
        "live"
    );
    let item = events.last().unwrap();
    assert_eq!(item["turnItem"]["requestKind"], "file-change");
    assert_eq!(item["turnItem"]["prompt"], "src/main.rs");
    let request_id = RuntimeRequestId::new(request["runtimeRequest"]["id"].as_str().unwrap());

    h.session
        .respond_to_runtime_request(RuntimeRequestResponseInput {
            request_id: Some(request_id.clone()),
            decision: Some(ProviderApprovalDecision::AcceptForSession),
            ..Default::default()
        })
        .await
        .unwrap();
    let events = h
        .until(|event| event["turnItem"]["type"] == "approval_request")
        .await;
    assert_eq!(
        of_type(&events, "runtime_request.updated")[0]["runtimeRequest"]["status"],
        "resolved"
    );
    // A second answer has nothing to answer.
    assert!(h
        .session
        .respond_to_runtime_request(RuntimeRequestResponseInput {
            request_id: Some(request_id),
            decision: Some(ProviderApprovalDecision::Accept),
            ..Default::default()
        })
        .await
        .is_err());

    // The same dialog again is confirmed without asking; a different one still asks.
    h.pi.emit(
        json!({"type": "extension_ui_request", "id": "ui-2", "method": "confirm",
        "title": "Allow edit?", "message": "src/main.rs"}),
    );
    h.pi.emit(
        json!({"type": "extension_ui_request", "id": "ui-3", "method": "confirm",
        "title": "Allow bash?", "message": "rm -rf build"}),
    );
    let events = h
        .until(|event| event["turnItem"]["type"] == "approval_request")
        .await;
    assert_eq!(events.last().unwrap()["turnItem"]["requestKind"], "command");
    let responses = h.pi.sent_of("extension_ui_response").await;
    assert_eq!(responses.len(), 2);
    assert_eq!(
        responses[0],
        json!({"type": "extension_ui_response", "id": "ui-1", "confirmed": true})
    );
    assert_eq!(
        responses[1],
        json!({"type": "extension_ui_response", "id": "ui-2", "confirmed": true})
    );

    // Settling the turn cancels the dialog nobody answered.
    h.pi.emit(json!({"type": "agent_settled"}));
    let events = h.until_terminal().await;
    let cancelled = of_type(&events, "runtime_request.updated");
    assert_eq!(cancelled[0]["runtimeRequest"]["status"], "cancelled");
    assert_eq!(
        h.pi.sent_of("extension_ui_response").await.last().unwrap(),
        &json!({"type": "extension_ui_response", "id": "ui-3", "cancelled": true})
    );
}

#[tokio::test(start_paused = true)]
async fn dialogs_with_a_timeout_expire_as_cancelled() {
    let mut h = harness();
    let thread = h.ensure_thread().await;
    h.session
        .start_turn(h.turn_input(&thread, "ask"))
        .await
        .unwrap();
    h.pi.emit(
        json!({"type": "extension_ui_request", "id": "ui-1", "method": "select",
        "title": "Pick", "options": ["a", "b"], "timeout": 5_000}),
    );
    let events = h
        .until(|event| {
            event["type"] == "runtime_request.updated"
                && event["runtimeRequest"]["status"] == "cancelled"
        })
        .await;
    let question = events
        .iter()
        .find(|event| event["turnItem"]["type"] == "user_input_request")
        .unwrap();
    assert_eq!(
        question["turnItem"]["questions"][0]["options"][1]["value"],
        "b"
    );
    assert_eq!(
        h.pi.sent_of("extension_ui_response").await[0],
        json!({"type": "extension_ui_response", "id": "ui-1", "cancelled": true})
    );
}

#[tokio::test(start_paused = true)]
async fn stop_clears_the_queue_aborts_and_ends_the_turn_interrupted() {
    let mut h = harness();
    h.pi.manual_prompts
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let thread = h.ensure_thread().await;
    h.session
        .start_turn(h.turn_input(&thread, "work"))
        .await
        .unwrap();
    h.pi.emit(json!({"type": "agent_start"}));
    let started = h
        .until(|event| event["type"] == "provider_session.updated")
        .await;
    let provider_turn_id = turn_id(&started);

    h.session
        .steer_turn(SteerInput {
            thread_id: ThreadId::new("thread-1"),
            run_id: RunId::new("run-1"),
            provider_thread: thread.clone(),
            provider_turn_id: provider_turn_id.clone(),
            message: TurnMessage::text(MessageId::new("message-2"), "also this"),
            model_selection: None,
            app_context: Vec::new(),
        })
        .await
        .unwrap();
    let steer_id = h.pi.sent_of("prompt").await[1]["id"].clone();
    h.pi.emit(
        json!({"type": "response", "id": steer_id, "command": "prompt", "success": true,
        "data": {"disposition": "queued"}}),
    );
    let events = h.until(|event| event["type"] == "steer.updated").await;
    assert_eq!(events.last().unwrap()["status"], "pending");

    h.session
        .interrupt_turn(InterruptInput {
            provider_thread: thread.clone(),
            provider_turn_id,
            request_runtime_restart: false,
        })
        .await
        .unwrap();
    h.pi.drain().await;
    let sent = h.pi.sent.lock().unwrap().clone();
    let order: Vec<&str> = sent
        .iter()
        .map(|record| record["type"].as_str().unwrap())
        .filter(|kind| matches!(*kind, "clear_queue" | "abort"))
        .collect();
    assert_eq!(order, vec!["clear_queue", "abort"]);

    h.pi.emit(json!({"type": "agent_settled", "aborted": true}));
    let events = h.until_terminal().await;
    assert_eq!(events.last().unwrap()["status"], "interrupted");
    assert!(events.last().unwrap()["failure"].is_null());
    let notice = events
        .iter()
        .find(|event| event["turnItem"]["type"] == "system_notice")
        .unwrap();
    assert!(notice["turnItem"]["message"]
        .as_str()
        .unwrap()
        .contains("queued steer"));
    // The steer Pi never read was dropped with the queue.
    assert_eq!(
        of_type(&events, "steer.updated").last().unwrap()["status"],
        "cancelled"
    );
    assert_eq!(h.session.provider_session().status.as_str(), "ready");
}

#[tokio::test(start_paused = true)]
async fn a_rejected_prompt_fails_the_turn_and_a_failed_retry_is_reported_once() {
    let mut h = harness();
    h.pi.manual_prompts
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let thread = h.ensure_thread().await;
    h.session
        .start_turn(h.turn_input(&thread, "hello"))
        .await
        .unwrap();
    let prompt_id = h.pi.sent_of("prompt").await[0]["id"].clone();
    h.pi.emit(
        json!({"type": "response", "id": prompt_id, "command": "prompt", "success": false,
        "error": "No API key for https://api.example.com/v1?key=sk-secret123456"}),
    );
    let events = h.until_terminal().await;
    let terminal = events.last().unwrap();
    assert_eq!(terminal["status"], "failed");
    assert_eq!(terminal["failure"]["class"], "provider_error");
    let message = terminal["failure"]["message"].as_str().unwrap();
    assert!(
        !message.contains("sk-secret") && !message.contains("key="),
        "{message}"
    );
    assert_eq!(h.session.provider_session().status.as_str(), "error");

    // The thread stays reusable: a retrying turn that recovers completes.
    h.pi.manual_prompts
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let mut second = h.turn_input(&thread, "again");
    second.attempt_id = RunAttemptId::new("attempt-2");
    second.provider_turn_ordinal = 2;
    h.session.start_turn(second).await.unwrap();
    h.pi.emit(json!({"type": "agent_start"}));
    h.pi.emit(json!({"type": "auto_retry_start", "attempt": 1, "maxAttempts": 3, "delayMs": 2000, "errorMessage": "overloaded"}));
    h.pi.emit(json!({"type": "auto_retry_end", "success": true, "attempt": 1}));
    h.pi.emit(json!({"type": "agent_settled"}));
    let events = h.until_terminal().await;
    assert_eq!(events.last().unwrap()["status"], "completed");
    let retries: Vec<&str> = events
        .iter()
        .filter(|event| event["turnItem"]["type"] == "error")
        .map(|event| event["turnItem"]["status"].as_str().unwrap())
        .collect();
    assert_eq!(retries, vec!["running", "completed"]);
}

#[tokio::test(start_paused = true)]
async fn losing_the_process_mid_turn_fails_the_turn_and_the_stream() {
    let mut h = harness();
    let thread = h.ensure_thread().await;
    h.session
        .start_turn(h.turn_input(&thread, "hello"))
        .await
        .unwrap();
    h.pi.emit(json!({"type": "agent_start"}));
    h.pi.emit(json!({"type": "tool_execution_start", "toolCallId": "call-1", "toolName": "read", "args": {"path": "a"}}));
    h.pi.inbound.send(Inbound::Closed { exit: None }).unwrap();
    let events = h.until(|event| event["type"] == "stream.failed").await;
    let terminal = of_type(&events, "turn.terminal")[0];
    assert_eq!(terminal["status"], "failed");
    assert_eq!(terminal["failure"]["class"], "transport_error");
    assert_eq!(events.last().unwrap()["type"], "stream.failed");
    assert_eq!(h.session.provider_session().status.as_str(), "error");
    let error = h
        .session
        .start_turn(h.turn_input(&thread, "again"))
        .await
        .unwrap_err();
    assert!(
        format!("{error:?}").contains("after session closure"),
        "{error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn agent_work_outside_a_turn_stops_the_session() {
    let mut h = harness();
    h.ensure_thread().await;
    h.pi.emit(json!({"type": "agent_start"}));
    let events = h
        .until(|event| {
            event["type"] == "provider_session.updated"
                && event["providerSession"]["status"] == "error"
        })
        .await;
    assert!(events.last().unwrap()["providerSession"]["lastError"]
        .as_str()
        .unwrap()
        .contains("outside an active T3 turn"));
}

#[tokio::test(start_paused = true)]
async fn slash_compact_uses_the_compact_rpc_and_settles_without_agent_events() {
    let mut h = harness();
    let thread = h.ensure_thread().await;
    h.session
        .start_turn(h.turn_input(&thread, "/compact keep the plan"))
        .await
        .unwrap();
    assert!(h.pi.sent_of("prompt").await.is_empty());
    assert_eq!(
        h.pi.sent_of("compact").await[0]["customInstructions"],
        "keep the plan"
    );
    h.pi.emit(json!({"type": "compaction_start"}));
    h.pi.emit(json!({"type": "compaction_end", "result": {"summary": "s", "tokensBefore": 5000, "estimatedTokensAfter": 900}}));
    h.pi.emit(json!({"type": "response", "command": "compact", "success": true}));
    let events = h.until_terminal().await;
    assert_eq!(events.last().unwrap()["status"], "completed");
    let compaction = events
        .iter()
        .rev()
        .find(|event| event["turnItem"]["type"] == "compaction")
        .unwrap();
    assert_eq!(compaction["turnItem"]["status"], "completed");
    assert_eq!(compaction["turnItem"]["beforeTokenCount"], 5000);
    assert_eq!(compaction["turnItem"]["afterTokenCount"], 900);
}

#[tokio::test(start_paused = true)]
async fn snapshots_contain_only_user_and_assistant_text() {
    let h = harness();
    let thread = h.ensure_thread().await;
    let snapshot = h.session.read_thread_snapshot(&thread).await.unwrap();
    let texts: Vec<(&str, &str)> = snapshot
        .messages
        .iter()
        .map(|message| (message.role.as_str(), message.text.as_str()))
        .collect();
    assert_eq!(texts, vec![("user", "hello"), ("assistant", "hi")]);
    let mut other = thread.clone();
    other.native_thread_ref.as_mut().unwrap().native_id = Some("/sessions/other.jsonl".into());
    assert!(h.session.read_thread_snapshot(&other).await.is_err());
}

#[tokio::test(start_paused = true)]
async fn a_second_empty_thread_needs_a_distinct_session_file() {
    let h = harness();
    h.ensure_thread().await;
    // The fake keeps reporting the same file after new_session.
    let error = h
        .session
        .ensure_thread(EnsureThreadInput {
            thread_id: ThreadId::new("thread-2"),
            title: None,
            model_selection: h.selection.clone(),
            runtime_policy: RuntimePolicy::new(RuntimeMode::FullAccess, None),
            provider_session_id: None,
            existing_provider_thread: None,
            force_new_native_thread: true,
        })
        .await
        .unwrap_err();
    assert_eq!(h.pi.sent_of("new_session").await.len(), 1);
    assert!(
        format!("{error:?}").contains("distinct session file"),
        "{error:?}"
    );
}
