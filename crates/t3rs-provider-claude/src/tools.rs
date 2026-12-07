//! Claude native tool classification and request/result text helpers.

use serde_json::Value;
use t3rs_contracts::ProviderRequestKind;

/// The turn-item shape a Claude tool call is shown as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolItemType {
    CommandExecution,
    FileChange,
    DynamicTool,
    WebSearch,
}

impl ToolItemType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CommandExecution => "command_execution",
            Self::FileChange => "file_change",
            Self::DynamicTool => "dynamic_tool",
            Self::WebSearch => "web_search",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolClassification {
    pub normalized_name: String,
    pub item_type: ToolItemType,
    pub request_kind: ProviderRequestKind,
}

pub fn normalized_tool_name(tool_name: &str) -> String {
    tool_name
        .to_lowercase()
        .chars()
        .filter(|ch| !(ch.is_whitespace() || *ch == '_' || *ch == '-'))
        .collect()
}

pub fn classify_native_tool(tool_name: &str) -> ToolClassification {
    use ProviderRequestKind as Kind;
    use ToolItemType as Item;
    let normalized_name = normalized_tool_name(tool_name);
    let (item_type, request_kind) = match normalized_name.as_str() {
        "bash" => (Item::CommandExecution, Kind::Command),
        "edit" | "multiedit" | "notebookedit" | "write" => (Item::FileChange, Kind::FileChange),
        "glob" | "grep" | "ls" | "read" => (Item::DynamicTool, Kind::FileRead),
        "webfetch" | "websearch" => (Item::WebSearch, Kind::Command),
        _ => (Item::DynamicTool, Kind::Command),
    };
    ToolClassification {
        normalized_name,
        item_type,
        request_kind,
    }
}

fn record_field<'a>(input: &'a Value, key: &str) -> Option<&'a Value> {
    input.as_object()?.get(key)
}

/// The first non-blank string among `keys`, trimmed.
pub fn first_string_input_field(input: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        let value = record_field(input, key)?.as_str()?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

pub fn json_stringify_for_tool(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

pub fn command_input_from_tool(tool_name: &str, input: &Value) -> String {
    first_string_input_field(input, &["command", "cmd", "script"])
        .unwrap_or_else(|| format!("{tool_name}: {}", json_stringify_for_tool(input)))
}

pub fn file_name_from_tool(tool_name: &str, input: &Value) -> String {
    first_string_input_field(
        input,
        &["file_path", "notebook_path", "path", "filename", "fileName"],
    )
    .unwrap_or_else(|| format!("{tool_name} result"))
}

/// The first `limit` UTF-16 code units, never ending inside a surrogate pair.
pub fn truncate_utf16(text: &str, limit: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for ch in text.chars() {
        units += ch.len_utf16();
        if units > limit {
            break;
        }
        out.push(ch);
    }
    out
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The one-line prompt shown on an approval card.
pub fn summarize_tool_request(tool_name: &str, input: &Value) -> String {
    if let Some(command) = first_string_input_field(input, &["command", "cmd", "script"]) {
        return format!("{tool_name}: {}", truncate_utf16(&command, 400));
    }
    if let Some(path) =
        first_string_input_field(input, &["file_path", "path", "filename", "fileName"])
    {
        return format!("{tool_name}: {}", truncate_utf16(&path, 400));
    }
    let serialized = json_stringify_for_tool(input);
    if utf16_len(&serialized) <= 400 {
        format!("{tool_name}: {serialized}")
    } else {
        format!("{tool_name}: {}...", truncate_utf16(&serialized, 397))
    }
}

/// Bash output as Claude reports it: stdout then stderr, each on its own line.
pub fn command_output_text(output: &Value) -> String {
    if let Some(record) = output.as_object() {
        let stdout = record.get("stdout").and_then(Value::as_str);
        let stderr = record.get("stderr").and_then(Value::as_str);
        if stdout.is_some() || stderr.is_some() {
            let out = stdout.filter(|text| !text.trim().is_empty()).unwrap_or("");
            let err = stderr.filter(|text| !text.trim().is_empty()).unwrap_or("");
            return if !out.is_empty() && !err.is_empty() && !out.ends_with('\n') {
                format!("{out}\n{err}")
            } else {
                format!("{out}{err}")
            };
        }
    }
    tool_result_text(output)
}

/// Text of a tool_result content value: a string, or the joined text blocks.
pub fn tool_result_text(content: &Value) -> String {
    match content {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let texts: Vec<&str> = blocks
                .iter()
                .filter_map(|block| {
                    (block.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| block.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .collect();
            if texts.len() == blocks.len() && !texts.is_empty() {
                texts.join("\n")
            } else {
                content.to_string()
            }
        }
        other => other.to_string(),
    }
}

const TYPED_RESULT_ERRORS: [&str; 7] = [
    "advisor_tool_result_error",
    "bash_code_execution_tool_result_error",
    "code_execution_tool_result_error",
    "text_editor_code_execution_tool_result_error",
    "tool_search_tool_result_error",
    "web_fetch_tool_result_error",
    "web_search_tool_result_error",
];

/// Block types that carry the result of a tool call.
pub fn is_tool_result_block(block_type: &str) -> bool {
    block_type == "tool_result"
        || block_type == "mcp_tool_result"
        || block_type.ends_with("_tool_result")
}

pub fn is_tool_result_error(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("tool_result" | "mcp_tool_result") => {
            block.get("is_error").and_then(Value::as_bool) == Some(true)
        }
        Some(_) => block
            .get("content")
            .filter(|content| !content.is_array())
            .and_then(|content| content.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|kind| TYPED_RESULT_ERRORS.contains(&kind)),
        None => false,
    }
}

/// Strips the notes Claude Code wraps around a foreground Agent report.
pub fn subagent_result_text(raw: &str) -> String {
    use regex::Regex;
    use std::sync::OnceLock;
    static PATTERNS: OnceLock<[Regex; 5]> = OnceLock::new();
    let [tools_used, usage, agent_id, frame, indent] = PATTERNS.get_or_init(|| {
        [
            Regex::new(r"^\s*<tools-used-before-summary>[^<]*</tools-used-before-summary>\s*").unwrap(),
            Regex::new(r"(?:^|\n)<usage>[^<]*</usage>\s*$").unwrap(),
            Regex::new(r"(?:^|\n)agentId: ([\w-]+) \(use SendMessage with to: '([\w-]+)'[^\n]*\)\s*$")
                .unwrap(),
            Regex::new(r"^\[Subagent hand-back\] The text below is the final report of a subagent [^\n]* The report follows:\n").unwrap(),
            Regex::new(r"(?m)^ {2}").unwrap(),
        ]
    });
    let text = tools_used.replace(raw, "");
    let text = usage.replace(&text, "");
    let text = match agent_id.captures(&text) {
        Some(captures) if captures[1] == captures[2] => {
            text[..captures.get(0).unwrap().start()].to_owned()
        }
        _ => text.into_owned(),
    };
    let report = frame.replace(&text, "");
    if report == text {
        text
    } else {
        indent.replace_all(&report, "").into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_known_and_unknown_tools() {
        assert_eq!(
            classify_native_tool("Bash").item_type,
            ToolItemType::CommandExecution
        );
        assert_eq!(
            classify_native_tool("Multi_Edit").item_type,
            ToolItemType::FileChange
        );
        assert_eq!(
            classify_native_tool("NotebookEdit").request_kind,
            ProviderRequestKind::FileChange
        );
        assert_eq!(
            classify_native_tool("Read").request_kind,
            ProviderRequestKind::FileRead
        );
        assert_eq!(
            classify_native_tool("WebFetch").item_type,
            ToolItemType::WebSearch
        );
        let mcp = classify_native_tool("mcp__t3-code__send_to_user");
        assert_eq!(mcp.item_type, ToolItemType::DynamicTool);
        assert_eq!(mcp.request_kind, ProviderRequestKind::Command);
        assert_eq!(mcp.normalized_name, "mcpt3codesendtouser");
    }

    #[test]
    fn summarizes_requests() {
        assert_eq!(
            summarize_tool_request("Bash", &json!({"command": " ls -la "})),
            "Bash: ls -la"
        );
        assert_eq!(
            summarize_tool_request("Read", &json!({"file_path": "/a/b"})),
            "Read: /a/b"
        );
        let long = "x".repeat(500);
        let summary = summarize_tool_request("Other", &json!({"value": long}));
        assert!(summary.ends_with("..."));
        assert_eq!(summary.len(), "Other: ".len() + 400);
        assert_eq!(
            command_input_from_tool("Agent", &json!({"a": 1})),
            r#"Agent: {"a":1}"#
        );
        assert_eq!(file_name_from_tool("Write", &json!({})), "Write result");
    }

    #[test]
    fn truncation_keeps_whole_code_points() {
        let text = format!("{}😀", "a".repeat(399));
        assert_eq!(truncate_utf16(&text, 400), "a".repeat(399));
    }

    #[test]
    fn joins_command_streams() {
        assert_eq!(
            command_output_text(&json!({"stdout": "a", "stderr": "b"})),
            "a\nb"
        );
        assert_eq!(
            command_output_text(&json!({"stdout": "a\n", "stderr": "b"})),
            "a\nb"
        );
        assert_eq!(
            command_output_text(&json!({"stdout": "  ", "stderr": ""})),
            ""
        );
        assert_eq!(
            command_output_text(&json!([{"type": "text", "text": "hi"}])),
            "hi"
        );
    }

    #[test]
    fn detects_result_errors() {
        assert!(is_tool_result_error(
            &json!({"type": "tool_result", "is_error": true})
        ));
        assert!(!is_tool_result_error(&json!({"type": "tool_result"})));
        assert!(is_tool_result_error(&json!({
            "type": "web_search_tool_result",
            "content": {"type": "web_search_tool_result_error"}
        })));
        assert!(!is_tool_result_error(
            &json!({"type": "web_search_tool_result", "content": []})
        ));
    }

    #[test]
    fn unwraps_subagent_reports() {
        let raw = "<tools-used-before-summary>Read</tools-used-before-summary>\n[Subagent hand-back] The text below is the final report of a subagent (x). The report follows:\n  line one\n  line two\nagentId: abc-1 (use SendMessage with to: 'abc-1' to continue)\n<usage>tokens: 5</usage>";
        assert_eq!(subagent_result_text(raw), "line one\nline two");
        assert_eq!(subagent_result_text("  plain"), "  plain");
    }
}
