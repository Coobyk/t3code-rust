//! Claude Code's stream-json wire format: command line, stdin frames and stdout frames.
//!
//! There is no Claude Agent SDK for Rust, so this speaks the CLI's control protocol directly:
//! newline-delimited JSON in both directions, with `control_request`/`control_response` pairs
//! correlated by `request_id` beside the conversation frames.

use serde_json::{json, Map, Value};

use crate::options::{QueryOptions, SdkSettings};
use crate::policy::QueryTools;

/// The largest stdout line that is still parsed; a longer one is a protocol error.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// The command-line arguments for one query, after the executable.
pub fn cli_arguments(options: &QueryOptions) -> Vec<String> {
    let mut args: Vec<String> = [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
    ]
    .map(str::to_owned)
    .to_vec();
    let mut push = |flag: &str, value: Option<&str>| {
        args.push(flag.to_owned());
        args.extend(value.map(str::to_owned));
    };
    push("--model", Some(&options.model));
    if let Some(effort) = &options.effort {
        push("--effort", Some(effort));
    }
    if options.adaptive_thinking {
        push("--thinking", Some("adaptive"));
    }
    if let Some(mode) = options.permission_mode {
        push("--permission-mode", Some(mode.as_str()));
    }
    if options.allow_dangerously_skip_permissions {
        push("--allow-dangerously-skip-permissions", None);
    }
    if options.install_permission_callback {
        push("--permission-prompt-tool", Some("stdio"));
    }
    if options.include_partial_messages {
        push("--include-partial-messages", None);
    }
    // Prompt echoes carry the uuid a result is matched to its turn by.
    push("--replay-user-messages", None);
    match &options.tools {
        Some(QueryTools::Preset { .. }) => push("--tools", Some("default")),
        Some(QueryTools::List(tools)) => push("--tools", Some(&tools.join(","))),
        None => {}
    }
    if !options.allowed_tools.is_empty() {
        push("--allowedTools", Some(&options.allowed_tools.join(",")));
    }
    if !options.disallowed_tools.is_empty() {
        push(
            "--disallowedTools",
            Some(&options.disallowed_tools.join(",")),
        );
    }
    if let Some(session_id) = &options.session_id {
        push("--session-id", Some(session_id));
    }
    if let Some(resume) = &options.resume {
        push("--resume", Some(resume));
    }
    if let Some(at) = &options.resume_session_at {
        push("--resume-session-at", Some(at));
    }
    match &options.settings {
        Some(SdkSettings::Path(path)) => push("--settings", Some(path)),
        Some(SdkSettings::Inline(settings)) => push(
            "--settings",
            Some(&Value::Object(settings.clone()).to_string()),
        ),
        None => {}
    }
    for directory in &options.additional_directories {
        push("--add-dir", Some(directory));
    }
    for directory in &options.plugin_directories {
        push("--plugin-dir", Some(directory));
    }
    for (flag, value) in &options.extra_args {
        push(&format!("--{flag}"), value.as_deref());
    }
    args
}

/// A frame written to the CLI's stdin.
#[derive(Debug, Clone, PartialEq)]
pub enum Outgoing {
    User {
        uuid: String,
        content: Value,
        session_id: String,
        priority: Option<&'static str>,
    },
    ControlRequest {
        request_id: String,
        request: Value,
    },
    ControlSuccess {
        request_id: String,
        response: Value,
    },
    ControlError {
        request_id: String,
        error: String,
    },
}

impl Outgoing {
    pub fn to_value(&self) -> Value {
        match self {
            Self::User {
                uuid,
                content,
                session_id,
                priority,
            } => {
                let mut frame = json!({
                    "type": "user",
                    "uuid": uuid,
                    "session_id": session_id,
                    "parent_tool_use_id": null,
                    "message": { "role": "user", "content": content },
                });
                if let Some(priority) = priority {
                    frame["priority"] = json!(priority);
                }
                frame
            }
            Self::ControlRequest {
                request_id,
                request,
            } => {
                json!({ "type": "control_request", "request_id": request_id, "request": request })
            }
            Self::ControlSuccess {
                request_id,
                response,
            } => json!({
                "type": "control_response",
                "response": { "subtype": "success", "request_id": request_id, "response": response },
            }),
            Self::ControlError { request_id, error } => json!({
                "type": "control_response",
                "response": { "subtype": "error", "request_id": request_id, "error": error },
            }),
        }
    }

    /// One stdin line, newline included.
    pub fn encode(&self) -> String {
        let mut line = self.to_value().to_string();
        line.push('\n');
        line
    }
}

/// A frame read from the CLI's stdout.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// The CLI's answer to one of our control requests.
    ControlResponse {
        request_id: String,
        result: Result<Value, String>,
    },
    /// The CLI asks us something: `can_use_tool`, `elicitation`, `hook_callback`, ...
    ControlRequest {
        request_id: String,
        subtype: String,
        request: Value,
    },
    /// The CLI withdrew a control request it had sent.
    ControlCancel { request_id: String },
    /// A conversation frame (`system`, `assistant`, `user`, `stream_event`, `result`, ...).
    Message { kind: String, frame: Value },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    NotJson,
    NotAnObject,
    MissingType,
    TooLong,
}

/// Decodes one stdout line; `Ok(None)` for a blank line.
pub fn decode_line(line: &str) -> Result<Option<Incoming>, DecodeError> {
    if line.len() > MAX_FRAME_BYTES {
        return Err(DecodeError::TooLong);
    }
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(line).map_err(|_| DecodeError::NotJson)?;
    let Value::Object(mut frame) = value else {
        return Err(DecodeError::NotAnObject);
    };
    let kind = frame
        .get("type")
        .and_then(Value::as_str)
        .ok_or(DecodeError::MissingType)?
        .to_owned();
    let text = |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or("").to_owned();
    Ok(Some(match kind.as_str() {
        "control_response" => {
            let response = frame.remove("response").unwrap_or(Value::Null);
            let request_id = text(response.get("request_id"));
            let result = if response.get("subtype").and_then(Value::as_str) == Some("error") {
                Err(text(response.get("error")))
            } else {
                Ok(response.get("response").cloned().unwrap_or(Value::Null))
            };
            Incoming::ControlResponse { request_id, result }
        }
        "control_request" => {
            let request = frame.remove("request").unwrap_or(Value::Null);
            Incoming::ControlRequest {
                request_id: text(frame.get("request_id")),
                subtype: text(request.get("subtype")),
                request,
            }
        }
        "control_cancel_request" => Incoming::ControlCancel {
            request_id: text(frame.get("request_id")),
        },
        _ => Incoming::Message {
            kind,
            frame: Value::Object(frame),
        },
    }))
}

/// The `initialize` control request body.
pub fn initialize_request(options: &QueryOptions) -> Value {
    let mut request = Map::new();
    request.insert("subtype".into(), json!("initialize"));
    request.insert(
        "appendSystemPrompt".into(),
        json!(options.append_system_prompt),
    );
    request.insert(
        "promptSuggestions".into(),
        json!(options.prompt_suggestions),
    );
    if let Some(title) = &options.title {
        request.insert("title".into(), json!(title));
    }
    if !options.hooks.is_empty() {
        // One catch-all matcher per event; the callback id names the event it answers.
        let hooks: Map<String, Value> = options
            .hooks
            .iter()
            .map(|event| {
                (
                    event.clone(),
                    json!([{ "hookCallbackIds": [format!("hook:{event}")] }]),
                )
            })
            .collect();
        request.insert("hooks".into(), Value::Object(hooks));
    }
    if !options.supported_dialog_kinds.is_empty() {
        request.insert(
            "supportedDialogKinds".into(),
            json!(options.supported_dialog_kinds),
        );
    }
    Value::Object(request)
}

/// Splits a byte stream into lines without holding more than one frame of partial input.
#[derive(Debug, Default)]
pub struct LineBuffer {
    pending: Vec<u8>,
    overflowed: bool,
}

impl LineBuffer {
    /// Adds a chunk and returns every line it completed; `Err` once a line exceeds the limit.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<String>, DecodeError> {
        let mut lines = Vec::new();
        for piece in chunk.split_inclusive(|byte| *byte == b'\n') {
            let complete = piece.last() == Some(&b'\n');
            if !self.overflowed {
                self.pending.extend_from_slice(piece);
                self.overflowed = self.pending.len() > MAX_FRAME_BYTES;
            }
            if self.overflowed {
                self.pending.clear();
                self.overflowed = !complete;
                return Err(DecodeError::TooLong);
            }
            if complete {
                let bytes = std::mem::take(&mut self.pending);
                lines.push(
                    String::from_utf8_lossy(&bytes)
                        .trim_end_matches(['\n', '\r'])
                        .to_owned(),
                );
            }
        }
        Ok(lines)
    }

    /// The unterminated tail left when the stream closes.
    pub fn finish(&mut self) -> Option<String> {
        let bytes = std::mem::take(&mut self.pending);
        (!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::{make_query_options, CompiledModelSelection, QueryOptionsInput};
    use crate::policy::PermissionMode;

    fn options() -> QueryOptions {
        make_query_options(QueryOptionsInput {
            selection: CompiledModelSelection::new("claude-x"),
            native_thread_id: "native",
            runtime_instructions: "rules",
            install_permission_callback: true,
            permission_mode: Some(PermissionMode::AcceptEdits),
            allowed_tools: Some(vec!["Read".into(), "Grep".into()]),
            cwd: Some("/repo"),
            title: Some("Fix bug"),
            hooks: vec!["PreToolUse".into()],
            ..Default::default()
        })
    }

    #[test]
    fn builds_the_command_line() {
        let args = cli_arguments(&options());
        let joined = args.join(" ");
        assert!(joined.starts_with(
            "--output-format stream-json --verbose --input-format stream-json --model claude-x"
        ));
        for expected in [
            "--permission-mode acceptEdits",
            "--permission-prompt-tool stdio",
            "--include-partial-messages",
            "--tools default",
            "--allowedTools Read,Grep",
            "--session-id native",
            "--add-dir /repo",
            "--thinking-display summarized",
            "--settings {\"showThinkingSummaries\":true}",
        ] {
            assert!(joined.contains(expected), "missing {expected} in {joined}");
        }
        assert!(!joined.contains("--resume"));
        assert!(
            !joined.contains("rules"),
            "the system prompt stays off argv"
        );
    }

    #[test]
    fn initialize_carries_prompt_title_and_hooks() {
        let request = initialize_request(&options());
        assert_eq!(request["subtype"], "initialize");
        assert_eq!(request["appendSystemPrompt"], "rules");
        assert_eq!(request["title"], "Fix bug");
        assert_eq!(
            request["hooks"]["PreToolUse"][0]["hookCallbackIds"][0],
            "hook:PreToolUse"
        );
    }

    #[test]
    fn encodes_frames() {
        let user = Outgoing::User {
            uuid: "u1".into(),
            content: json!("hi"),
            session_id: "s".into(),
            priority: Some("now"),
        };
        let line = user.encode();
        assert!(line.ends_with('\n'));
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["message"], json!({"role": "user", "content": "hi"}));
        assert_eq!(value["priority"], "now");
        assert_eq!(
            Outgoing::ControlError {
                request_id: "r".into(),
                error: "no".into()
            }
            .to_value(),
            json!({"type": "control_response", "response": {"subtype": "error", "request_id": "r", "error": "no"}})
        );
    }

    #[test]
    fn decodes_frames() {
        assert_eq!(decode_line("  "), Ok(None));
        assert_eq!(decode_line("nope"), Err(DecodeError::NotJson));
        assert_eq!(decode_line("[1]"), Err(DecodeError::NotAnObject));
        assert_eq!(decode_line("{}"), Err(DecodeError::MissingType));
        assert_eq!(
            decode_line(
                r#"{"type":"control_response","response":{"subtype":"success","request_id":"a","response":{"x":1}}}"#
            ),
            Ok(Some(Incoming::ControlResponse {
                request_id: "a".into(),
                result: Ok(json!({"x": 1}))
            }))
        );
        assert_eq!(
            decode_line(
                r#"{"type":"control_response","response":{"subtype":"error","request_id":"a","error":"bad"}}"#
            ),
            Ok(Some(Incoming::ControlResponse {
                request_id: "a".into(),
                result: Err("bad".into())
            }))
        );
        let Ok(Some(Incoming::ControlRequest {
            request_id,
            subtype,
            request,
        })) = decode_line(
            r#"{"type":"control_request","request_id":"q","request":{"subtype":"can_use_tool","tool_name":"Bash"}}"#,
        )
        else {
            panic!("control request")
        };
        assert_eq!(
            (request_id.as_str(), subtype.as_str()),
            ("q", "can_use_tool")
        );
        assert_eq!(request["tool_name"], "Bash");
        assert_eq!(
            decode_line(r#"{"type":"control_cancel_request","request_id":"q"}"#),
            Ok(Some(Incoming::ControlCancel {
                request_id: "q".into()
            }))
        );
        assert!(matches!(
            decode_line(r#"{"type":"result","subtype":"success"}"#),
            Ok(Some(Incoming::Message { kind, .. })) if kind == "result"
        ));
    }

    #[test]
    fn line_buffer_reassembles_split_chunks() {
        let mut buffer = LineBuffer::default();
        assert_eq!(buffer.push(b"{\"a\":").unwrap(), Vec::<String>::new());
        assert_eq!(
            buffer.push(b"1}\r\n{\"b\":2}\n{\"c\"").unwrap(),
            vec!["{\"a\":1}", "{\"b\":2}"]
        );
        assert_eq!(buffer.finish().as_deref(), Some("{\"c\""));
        assert_eq!(buffer.finish(), None);
    }
}
