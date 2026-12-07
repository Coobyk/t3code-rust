//! Session runtime behavior against a scripted in-process agent and real subprocesses.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use t3rs_provider_acp::errors::AcpError;
use t3rs_provider_acp::runtime_model::AcpParsedSessionEvent;
use t3rs_provider_acp::session_runtime::{
    AcpSessionRuntime, AcpSessionRuntimeEvent, AcpSessionRuntimeOptions, AcpSpawnInput,
    CancelBehavior, PromptOptions,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::UnboundedReceiver;

enum Out {
    Reply(Value),
    Fail(i64, &'static str),
    Notify(&'static str, Value),
}

type Script = Box<dyn FnMut(&str, &Value) -> Vec<Out> + Send>;

struct Fake {
    runtime: AcpSessionRuntime,
    events: UnboundedReceiver<AcpSessionRuntimeEvent>,
    /// Every message the agent received, as `(method, params)`.
    received: Arc<Mutex<Vec<(String, Value)>>>,
}

impl Fake {
    fn methods(&self) -> Vec<String> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .map(|(method, _)| method.clone())
            .collect()
    }

    fn params(&self, method: &str) -> Vec<Value> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    /// Events emitted so far, in order.
    async fn drain(&mut self) -> Vec<AcpSessionRuntimeEvent> {
        let mut seen = Vec::new();
        let drain = self.runtime.drain_events();
        tokio::pin!(drain);
        loop {
            tokio::select! {
                () = &mut drain => return seen,
                Some(event) = self.events.recv() => match event {
                    AcpSessionRuntimeEvent::EventStreamBarrier(acknowledge) => { let _ = acknowledge.send(()); }
                    other => seen.push(other),
                },
            }
        }
    }
}

async fn fake(options: AcpSessionRuntimeOptions, mut script: Script) -> Fake {
    let (client_side, agent_side) = tokio::io::duplex(1 << 20);
    let (client_read, client_write) = tokio::io::split(client_side);
    let (agent_read, mut agent_write) = tokio::io::split(agent_side);
    let received = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn({
        let received = received.clone();
        async move {
            let mut lines = BufReader::new(agent_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let message: Value = serde_json::from_str(&line).unwrap();
                let method = message["method"].as_str().unwrap_or("").to_owned();
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                received
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone()));
                for out in script(&method, &params) {
                    let frame = match out {
                        Out::Reply(result) => {
                            json!({ "jsonrpc": "2.0", "id": message["id"], "result": result })
                        }
                        Out::Fail(code, text) => {
                            json!({ "jsonrpc": "2.0", "id": message["id"], "error": { "code": code, "message": text } })
                        }
                        Out::Notify(method, params) => {
                            json!({ "jsonrpc": "2.0", "method": method, "params": params })
                        }
                    };
                    agent_write
                        .write_all(format!("{frame}\n").as_bytes())
                        .await
                        .unwrap();
                }
            }
        }
    });
    let (runtime, events) = AcpSessionRuntime::connect(client_read, client_write, options).await;
    Fake {
        runtime,
        events,
        received,
    }
}

fn options() -> AcpSessionRuntimeOptions {
    AcpSessionRuntimeOptions::new("/work", json!({ "name": "t3-test", "version": "0" }))
}

fn v2_initialize() -> Value {
    json!({
        "protocolVersion": 2,
        "info": { "name": "fake", "version": "1" },
        "capabilities": { "session": { "prompt": {}, "mcp": { "http": {} }, "additionalDirectories": {} } },
    })
}

fn model_option(key: &str, current: &str) -> Value {
    json!({
        "type": "select", key: "model", "name": "Model", "category": "model", "currentValue": current,
        "options": [{ "value": "fast", "name": "Fast" }, { "value": "smart", "name": "Smart" }],
    })
}

fn update(session_update: Value) -> Out {
    Out::Notify(
        "session/update",
        json!({ "sessionId": "s1", "update": session_update }),
    )
}

fn text_chunk(text: &str) -> Out {
    update(
        json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }),
    )
}

fn tags(events: &[AcpSessionRuntimeEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            AcpSessionRuntimeEvent::Session(event) => {
                let debug = format!("{event:?}");
                debug.split([' ', '{', '(']).next().unwrap_or("").to_owned()
            }
            AcpSessionRuntimeEvent::ConnectionTerminated(_) => "ConnectionTerminated".to_owned(),
            AcpSessionRuntimeEvent::SessionSetupAdopted(_) => "SessionSetupAdopted".to_owned(),
            AcpSessionRuntimeEvent::EventStreamBarrier(_) => "EventStreamBarrier".to_owned(),
        })
        .collect()
}

#[tokio::test]
async fn v2_session_prompt_streams_segments_and_ends_on_idle() {
    let mut options = options();
    options.extra_roots = vec!["/other".to_owned()];
    options.mcp_servers = vec![
        json!({ "name": "stdio", "command": "x", "args": [], "env": [] }),
        json!({ "type": "http", "name": "h", "url": "u", "headers": [] }),
    ];
    let mut agent = fake(
        options,
        Box::new(|method, _| match method {
            "initialize" => vec![Out::Reply(v2_initialize())],
            "session/new" => vec![Out::Reply(json!({ "sessionId": "s1", "configOptions": [model_option("configId", "fast")] }))],
            "session/prompt" => vec![
                Out::Reply(json!({})),
                text_chunk("Hello"),
                update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "Read a.rs", "kind": "read", "status": "in_progress" })),
                update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed" })),
                text_chunk("Done"),
                Out::Notify("session/update", json!({ "sessionId": "child", "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "not ours" } } })),
                update(json!({ "sessionUpdate": "state_update", "state": "idle", "stopReason": "max_tokens" })),
            ],
            "session/set_config_option" => vec![Out::Reply(json!({ "configOptions": [model_option("configId", "smart")] }))],
            _ => vec![],
        }),
    )
    .await;
    let started = agent.runtime.start().await.unwrap();
    assert_eq!(started.session_id, "s1");
    assert_eq!(started.model_config_id.as_deref(), Some("model"));
    assert_eq!(
        agent.runtime.start().await.unwrap(),
        started,
        "start is memoized"
    );
    assert_eq!(agent.methods(), ["initialize", "session/new"]);

    let initialize = &agent.params("initialize")[0];
    assert_eq!(initialize["protocolVersion"], 2);
    assert_eq!(
        initialize["clientCapabilities"]["fs"],
        json!({ "readTextFile": false, "writeTextFile": false })
    );
    assert_eq!(
        initialize["clientCapabilities"]["session"],
        json!({ "notices": {}, "compaction": {} })
    );
    let new_session = &agent.params("session/new")[0];
    assert_eq!(new_session["cwd"], "/work");
    assert_eq!(new_session["additionalDirectories"], json!(["/other"]));
    assert_eq!(new_session["mcpServers"][0]["type"], "stdio");
    assert_eq!(new_session["mcpServers"][1]["type"], "http");

    let response = agent
        .runtime
        .prompt(
            json!({ "prompt": [{ "type": "text", "text": "hi" }] }),
            PromptOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(response["stopReason"], "max_tokens");
    assert_eq!(agent.params("session/prompt")[0]["sessionId"], "s1");
    let events = agent.drain().await;
    assert_eq!(
        tags(&events),
        [
            "AssistantItemStarted",
            "ContentDelta",
            "AssistantItemCompleted",
            "ToolCallUpdated",
            "ToolCallUpdated",
            "AssistantItemStarted",
            "ContentDelta",
            "AssistantItemCompleted",
        ]
    );
    let item_ids: Vec<&String> = events
        .iter()
        .filter_map(|event| match event {
            AcpSessionRuntimeEvent::Session(AcpParsedSessionEvent::AssistantItemStarted {
                item_id,
            }) => Some(item_id),
            _ => None,
        })
        .collect();
    assert!(
        item_ids[0].starts_with("assistant:s1:runtime:") && item_ids[0].ends_with(":segment:0")
    );
    assert!(item_ids[1].ends_with(":segment:1"));

    // Config writes: validated, deduplicated against the cached value, and applied from the response.
    let invalid = agent.runtime.set_model("giant").await.unwrap_err();
    assert_eq!(invalid.as_request().unwrap().code, -32602);
    agent.runtime.set_model("fast").await.unwrap();
    assert!(agent.params("session/set_config_option").is_empty());
    agent.runtime.set_model("smart").await.unwrap();
    assert_eq!(
        agent.params("session/set_config_option"),
        [json!({ "sessionId": "s1", "configId": "model", "value": "smart", "type": "id" })]
    );
    assert_eq!(agent.runtime.config_options()[0]["currentValue"], "smart");
    assert_eq!(tags(&agent.drain().await), ["ConfigOptionsUpdated"]);

    // Capabilities the agent did not advertise are refused locally.
    let refused = agent.runtime.delete_session("s1").await.unwrap_err();
    assert!(refused.is_method_not_found());
    assert!(agent.params("session/delete").is_empty());
}

#[tokio::test]
async fn v1_auth_required_authenticates_then_retries_session_setup() {
    let mut attempts = 0;
    let agent = fake(
        options(),
        Box::new(move |method, _| match method {
            "initialize" => vec![Out::Reply(json!({
                "protocolVersion": 1,
                "agentCapabilities": {},
                "authMethods": [{ "id": "terminal-login", "name": "T", "type": "terminal" }, { "id": "login", "name": "Login" }],
            }))],
            "session/new" => {
                attempts += 1;
                if attempts == 1 { vec![Out::Fail(-32000, "Authentication required")] } else { vec![Out::Reply(json!({ "sessionId": "s1" }))] }
            }
            "authenticate" => vec![Out::Reply(json!({}))],
            _ => vec![],
        }),
    )
    .await;
    agent.runtime.start().await.unwrap();
    assert_eq!(
        agent.methods(),
        ["initialize", "session/new", "authenticate", "session/new"]
    );
    assert_eq!(
        agent.params("authenticate")[0],
        json!({ "methodId": "login" })
    );
}

#[tokio::test]
async fn headless_start_refuses_non_agent_auth_methods() {
    let mut options = options();
    options.auth_method_id = Some("terminal-login".to_owned());
    let agent = fake(
        options,
        Box::new(|method, _| match method {
            "initialize" => vec![Out::Reply(json!({
                "protocolVersion": 1, "agentCapabilities": {},
                "authMethods": [{ "id": "terminal-login", "name": "T", "type": "terminal" }],
            }))],
            "session/new" => vec![Out::Fail(-32000, "Authentication required")],
            _ => vec![],
        }),
    )
    .await;
    let error = agent.runtime.start().await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("requires terminal authentication"),
        "{error}"
    );
    assert!(agent.params("authenticate").is_empty());
}

#[tokio::test]
async fn resume_prefers_load_and_applies_startup_metadata_but_not_replay() {
    let mut options = options();
    options.resume_session_id = Some("s1".to_owned());
    let mut agent = fake(
        options,
        Box::new(|method, _| match method {
            "initialize" => vec![Out::Reply(
                json!({ "protocolVersion": 1, "agentCapabilities": { "loadSession": true } }),
            )],
            "session/load" => vec![
                text_chunk("old history"),
                update(json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" })),
                Out::Reply(
                    json!({ "modes": { "currentModeId": "code", "availableModes": [
                        { "id": "code", "name": "Code" }, { "id": "plan", "name": "Plan" },
                    ]}}),
                ),
            ],
            "session/set_mode" => vec![Out::Reply(json!({}))],
            _ => vec![],
        }),
    )
    .await;
    let started = agent.runtime.start().await.unwrap();
    assert_eq!(started.session_id, "s1");
    assert_eq!(agent.methods(), ["initialize", "session/load"]);
    // The mode the agent announced during load is newer than the load response.
    assert_eq!(agent.runtime.mode_state().unwrap().current_mode_id, "plan");
    assert_eq!(tags(&agent.drain().await), ["ModeChanged"]);
    // v1 agents with only `modes` take session/set_mode.
    agent.runtime.set_mode("plan").await.unwrap();
    assert!(
        agent.params("session/set_mode").is_empty(),
        "already in that mode"
    );
    agent.runtime.set_mode("code").await.unwrap();
    assert_eq!(
        agent.params("session/set_mode"),
        [json!({ "sessionId": "s1", "modeId": "code" })]
    );
    assert_eq!(agent.runtime.mode_state().unwrap().current_mode_id, "code");
}

#[tokio::test]
async fn resume_without_capability_fails_and_start_can_be_retried() {
    let mut options = options();
    options.resume_session_id = Some("s1".to_owned());
    let agent = fake(
        options,
        Box::new(|method, _| match method {
            "initialize" => vec![Out::Reply(
                json!({ "protocolVersion": 1, "agentCapabilities": {} }),
            )],
            _ => vec![],
        }),
    )
    .await;
    assert!(agent
        .runtime
        .start()
        .await
        .unwrap_err()
        .is_method_not_found());
    assert!(agent
        .runtime
        .start()
        .await
        .unwrap_err()
        .is_method_not_found());
    assert_eq!(
        agent.methods(),
        ["initialize"],
        "initialize is memoized across start attempts"
    );
}

#[tokio::test]
async fn replay_idle_start_is_provisional_until_the_load_response_arrives() {
    let mut options = options();
    options.resume_session_id = Some("s1".to_owned());
    options.session_load_replay_idle_readiness = true;
    options.session_load_replay_idle_gap = Duration::from_millis(60);
    let mut agent = fake(
        options,
        Box::new(|method, _| match method {
            "initialize" => vec![Out::Reply(
                json!({ "protocolVersion": 1, "agentCapabilities": { "loadSession": true } }),
            )],
            // The response is withheld; only replayed history arrives.
            "session/load" => vec![text_chunk("history")],
            _ => vec![],
        }),
    )
    .await;
    let started = agent.runtime.start().await.unwrap();
    assert_eq!(
        started.session_setup_result["_meta"]["t3SessionLoadReady"],
        "replay_idle"
    );
    assert!(
        tags(&agent.drain().await).is_empty(),
        "replayed history is not projected"
    );
}

#[tokio::test]
async fn cancel_interrupts_the_prompt_and_orders_cancel_after_it() {
    let mut agent = fake(
        options(),
        Box::new(|method, _| match method {
            "initialize" => vec![Out::Reply(v2_initialize())],
            "session/new" => vec![Out::Reply(json!({ "sessionId": "s1" }))],
            "session/prompt" => vec![Out::Reply(json!({})), text_chunk("working")],
            _ => vec![],
        }),
    )
    .await;
    agent.runtime.start().await.unwrap();
    let (dispatched, was_dispatched) = tokio::sync::oneshot::channel();
    let prompt = tokio::spawn({
        let runtime = agent.runtime.clone();
        async move {
            runtime
                .prompt(
                    json!({ "prompt": [] }),
                    PromptOptions {
                        dispatched: Some(dispatched),
                        released: None,
                    },
                )
                .await
        }
    });
    was_dispatched.await.unwrap();
    agent.runtime.cancel().await.unwrap();
    assert_eq!(
        prompt.await.unwrap().unwrap(),
        json!({ "stopReason": "cancelled" })
    );
    // Round-trip so the agent has read the cancel.
    let _ = tokio::time::timeout(
        Duration::from_millis(50),
        agent.runtime.request("late", json!({})),
    )
    .await;
    assert_eq!(agent.methods()[2..4], ["session/prompt", "session/cancel"]);
    // The interrupted prompt no longer blocks the session: a new prompt may start.
    let again = tokio::time::timeout(
        Duration::from_millis(100),
        agent
            .runtime
            .prompt(json!({ "prompt": [] }), PromptOptions::default()),
    )
    .await;
    assert!(
        again.is_err(),
        "the second prompt was sent and is waiting for idle"
    );
    assert_eq!(agent.params("session/prompt").len(), 2);
    let _ = agent.drain().await;
}

#[tokio::test]
async fn waiting_cancel_retires_an_agent_that_never_finishes() {
    let mut options = options();
    options.cancel_behavior = CancelBehavior::WaitForPrompt;
    options.cancel_timeout = Duration::from_millis(80);
    let mut agent = fake(
        options,
        Box::new(|method, _| match method {
            "initialize" => vec![Out::Reply(v2_initialize())],
            "session/new" => vec![Out::Reply(json!({ "sessionId": "s1" }))],
            "session/prompt" => vec![Out::Reply(json!({}))],
            _ => vec![],
        }),
    )
    .await;
    agent.runtime.start().await.unwrap();
    let (dispatched, was_dispatched) = tokio::sync::oneshot::channel();
    let prompt = tokio::spawn({
        let runtime = agent.runtime.clone();
        async move {
            runtime
                .prompt(
                    json!({ "prompt": [] }),
                    PromptOptions {
                        dispatched: Some(dispatched),
                        released: None,
                    },
                )
                .await
        }
    });
    was_dispatched.await.unwrap();
    let error = agent.runtime.cancel().await.unwrap_err();
    assert!(
        error.to_string().contains("did not finish cancellation"),
        "{error}"
    );
    assert!(
        prompt.await.unwrap().is_err(),
        "the held prompt fails with the retirement"
    );
    assert!(agent
        .runtime
        .prompt(json!({ "prompt": [] }), PromptOptions::default())
        .await
        .is_err());
    let terminated = agent.events.recv().await;
    assert!(matches!(
        terminated,
        Some(AcpSessionRuntimeEvent::ConnectionTerminated(_))
    ));
}

#[tokio::test]
async fn waiting_cancel_resolves_when_the_agent_ends_the_turn() {
    let mut options = options();
    options.cancel_behavior = CancelBehavior::WaitForPrompt;
    let mut agent = fake(
        options,
        Box::new(|method, _| match method {
            "initialize" => vec![Out::Reply(v2_initialize())],
            "session/new" => vec![Out::Reply(json!({ "sessionId": "s1" }))],
            "session/prompt" => vec![Out::Reply(json!({}))],
            "session/cancel" => vec![update(json!({ "sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled" }))],
            _ => vec![],
        }),
    )
    .await;
    agent.runtime.start().await.unwrap();
    let (dispatched, was_dispatched) = tokio::sync::oneshot::channel();
    let prompt = tokio::spawn({
        let runtime = agent.runtime.clone();
        async move {
            runtime
                .prompt(
                    json!({ "prompt": [] }),
                    PromptOptions {
                        dispatched: Some(dispatched),
                        released: None,
                    },
                )
                .await
        }
    });
    was_dispatched.await.unwrap();
    let cancel = tokio::spawn({
        let runtime = agent.runtime.clone();
        async move { runtime.cancel().await }
    });
    // The cancel waits for the event stream to drain, so keep consuming it.
    while !cancel.is_finished() {
        if let Ok(Some(AcpSessionRuntimeEvent::EventStreamBarrier(acknowledge))) =
            tokio::time::timeout(Duration::from_millis(10), agent.events.recv()).await
        {
            let _ = acknowledge.send(());
        }
    }
    cancel.await.unwrap().unwrap();
    assert_eq!(prompt.await.unwrap().unwrap()["stopReason"], "cancelled");
}

#[cfg(unix)]
mod subprocess {
    use super::*;

    fn sh(script: &str) -> AcpSpawnInput {
        AcpSpawnInput {
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            ..Default::default()
        }
    }

    // The first outgoing request id is fixed, so a shell script can answer `initialize`.
    const INITIALIZE_REPLY: &str = r#"{"jsonrpc":"2.0","id":1073741824,"result":{"protocolVersion":1,"agentCapabilities":{}}}"#;

    #[tokio::test]
    async fn exit_is_reported_with_code_and_redacted_stderr() {
        let script = format!(
            "read line; echo '{INITIALIZE_REPLY}'; echo 'fatal: Bearer abc.def' >&2; exit 3"
        );
        let (runtime, mut events) = AcpSessionRuntime::spawn(sh(&script), options())
            .await
            .unwrap();
        assert_eq!(runtime.initialize().await.unwrap()["protocolVersion"], 1);
        let Some(AcpSessionRuntimeEvent::ConnectionTerminated(error)) = events.recv().await else {
            panic!("expected termination");
        };
        let AcpError::ProcessExited { code, stderr, .. } = &error else {
            panic!("expected process exit, got {error:?}");
        };
        assert_eq!(*code, Some(3));
        assert_eq!(stderr.as_deref(), Some("fatal: Bearer [redacted]"));
        assert!(matches!(
            runtime.start().await,
            Err(AcpError::ProcessExited { .. })
        ));
    }

    #[tokio::test]
    async fn terminating_the_group_stops_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child.pid");
        let script = format!(
            "sleep 600 & echo $! > '{}'; read line; echo '{INITIALIZE_REPLY}'; wait",
            pid_file.display()
        );
        let (runtime, mut events) = AcpSessionRuntime::spawn(sh(&script), options())
            .await
            .unwrap();
        runtime.initialize().await.unwrap();
        let child_pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        runtime.terminate_process_group();
        let Some(AcpSessionRuntimeEvent::ConnectionTerminated(AcpError::ProcessExited {
            signal,
            ..
        })) = events.recv().await
        else {
            panic!("expected process exit");
        };
        assert_eq!(signal.as_deref(), Some("15"));
        let mut alive = true;
        for _ in 0..100 {
            alive = std::path::Path::new(&format!("/proc/{child_pid}")).exists()
                && !std::fs::read_to_string(format!("/proc/{child_pid}/stat"))
                    .is_ok_and(|stat| stat.contains(") Z "));
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !alive || !cfg!(target_os = "linux"),
            "the descendant outlived its group"
        );
    }

    #[tokio::test]
    async fn missing_binary_is_a_spawn_error() {
        let spawn = AcpSpawnInput {
            command: "/nonexistent/t3-acp-agent".to_owned(),
            ..Default::default()
        };
        assert!(matches!(
            AcpSessionRuntime::spawn(spawn, options()).await,
            Err(AcpError::Spawn { .. })
        ));
    }
}
