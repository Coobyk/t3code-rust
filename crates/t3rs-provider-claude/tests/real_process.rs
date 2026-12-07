//! Drives a session against a real child process that speaks Claude Code's stream-json
//! protocol, so the argv, pipes, framing and process-group shutdown are exercised end to end.
#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use t3rs_contracts::{
    OrchestrationV2ProviderTurnStatus as TurnStatus, ProviderApprovalDecision, RuntimeMode,
};
use t3rs_provider_claude::approval::ApprovalResponse;
use t3rs_provider_claude::events::{ClaudeEvent, ItemStatus, RuntimeRequestStatus};
use t3rs_provider_claude::options::CompiledModelSelection;
use t3rs_provider_claude::policy::RuntimePolicy;
use t3rs_provider_claude::query::QueryTimeouts;
use t3rs_provider_claude::requests::RuntimeResponse;
use t3rs_provider_claude::session::{
    ClaudeSession, SessionConfig, TurnStart, STOP_CONFIRM_TIMEOUT,
};
use t3rs_provider_claude::time::SystemClock;
use t3rs_provider_claude::transport::ProcessSpawner;

const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, sys

def out(frame):
    sys.stdout.write(json.dumps(frame) + "\n")
    sys.stdout.flush()

args = sys.argv[1:]
session = args[args.index("--session-id") + 1]
prompt_uuid = None
for line in sys.stdin:
    frame = json.loads(line)
    if frame["type"] == "control_request":
        request = frame["request"]
        if request["subtype"] == "mcp_status":
            body = {"mcpServers": [{"name": "t3-code", "status": "connected"}]}
        else:
            body = {}
        out({"type": "control_response", "response": {"subtype": "success", "request_id": frame["request_id"], "response": body}})
    elif frame["type"] == "user":
        prompt_uuid = frame["uuid"]
        out({"type": "system", "subtype": "init", "session_id": session, "model": "fake", "claude_code_version": "2.1.300"})
        out({"type": "user", "isReplay": True, "uuid": prompt_uuid, "parent_tool_use_id": None, "message": frame["message"]})
        out({"type": "assistant", "parent_tool_use_id": None, "message": {"id": "msg_1", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "echo hi"}}]}})
        out({"type": "control_request", "request_id": "perm-1", "request": {"subtype": "can_use_tool",
            "tool_name": "Bash", "input": {"command": "echo hi"}, "tool_use_id": "toolu_1"}})
    elif frame["type"] == "control_response":
        allowed = frame["response"]["response"]["behavior"] == "allow"
        out({"type": "user", "parent_tool_use_id": None, "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "hi" if allowed else "denied", "is_error": not allowed}]}})
        out({"type": "assistant", "parent_tool_use_id": None, "message": {"id": "msg_2", "content": [
            {"type": "text", "text": "ran: " + " ".join(a for a in args if a.startswith("--permission"))}]}})
        out({"type": "result", "subtype": "success", "is_error": False, "result": "ok", "num_turns": 1,
            "session_id": session, "user_message_uuid": prompt_uuid})
"#;

async fn next(events: &mut tokio::sync::mpsc::UnboundedReceiver<ClaudeEvent>) -> ClaudeEvent {
    tokio::time::timeout(Duration::from_secs(20), events.recv())
        .await
        .expect("no event")
        .expect("closed")
}

#[tokio::test]
async fn a_turn_runs_against_a_real_stream_json_process() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("python3 is unavailable; skipping");
        return;
    }
    let dir = std::env::temp_dir().join(format!("t3rs-claude-fake-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("claude");
    let mut file = std::fs::File::create(&script).unwrap();
    file.write_all(FAKE_CLAUDE.as_bytes()).unwrap();
    drop(file);
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (session, mut events) = ClaudeSession::open(SessionConfig {
        spawner: Arc::new(ProcessSpawner::default()),
        clock: Arc::new(SystemClock),
        default_command: script.to_string_lossy().into_owned(),
        binary_path: None,
        timeouts: QueryTimeouts::default(),
        stop_confirm_timeout: STOP_CONFIRM_TIMEOUT,
        native_thread_id: "11111111-1111-4111-8111-111111111111".into(),
        resume: false,
        cwd: Some(dir.to_string_lossy().into_owned()),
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
    session
        .start_turn(TurnStart {
            provider_turn_id: "turn-1".into(),
            run_ordinal: 1,
            content: json!("say hi"),
            selection: CompiledModelSelection::new("fake"),
            policy: RuntimePolicy::new(RuntimeMode::ApprovalRequired),
        })
        .await
        .unwrap();

    let mut tool_statuses = Vec::new();
    let mut final_text = String::new();
    let status = loop {
        match next(&mut events).await {
            ClaudeEvent::RuntimeRequestUpdated {
                request_id,
                status: RuntimeRequestStatus::Pending,
                ..
            } => {
                let query = session.live_query().await.unwrap();
                assert_eq!(
                    query.mcp_server_status().await.unwrap()[0]["name"],
                    "t3-code"
                );
                session
                    .respond(
                        &request_id,
                        RuntimeResponse::Approval(ApprovalResponse::new(
                            ProviderApprovalDecision::Accept,
                        )),
                    )
                    .unwrap();
            }
            ClaudeEvent::ToolUpdated { item, .. } => tool_statuses.push((item.status, item.output)),
            ClaudeEvent::MessageUpdated { text, .. } => final_text = text,
            ClaudeEvent::TurnTerminal {
                status, failure, ..
            } => {
                assert_eq!(failure, None);
                break status;
            }
            _ => {}
        }
    };
    assert_eq!(status, TurnStatus::Completed);
    assert_eq!(
        tool_statuses,
        [
            (ItemStatus::Running, None),
            (ItemStatus::Completed, Some("hi".to_owned()))
        ]
    );
    assert_eq!(
        final_text,
        "ran: --permission-mode --permission-prompt-tool"
    );
    session.close().await;
    std::fs::remove_dir_all(&dir).unwrap();
}
