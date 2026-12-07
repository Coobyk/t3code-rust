//! Pure helpers that turn Pi payloads into contract values.

use serde_json::{json, Value};

use super::rpc::{field, non_negative_integer, string};

pub const FILE_CHANGE_TOOLS: [&str; 2] = ["edit", "write"];
const MAX_STRUCTURED_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

/// Concatenated text blocks of a content array (or the string itself).
pub fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| string(block, "type") == Some("text"))
            .filter_map(|block| string(block, "text"))
            .collect(),
        _ => String::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactCommand {
    pub custom_instructions: Option<String>,
}

/// `/compact [instructions]` maps to Pi's `compact` RPC; `/compactfoo` is ordinary text.
pub fn parse_compact_command(text: &str) -> Option<CompactCommand> {
    let rest = text.trim().strip_prefix("/compact")?;
    if rest.is_empty() {
        return Some(CompactCommand {
            custom_instructions: None,
        });
    }
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let instructions = rest.trim();
    Some(CompactCommand {
        custom_instructions: (!instructions.is_empty()).then(|| instructions.to_owned()),
    })
}

/// Confirm dialogs are titled `Allow <tool>?`; edits and writes are file changes.
pub fn approval_request_kind(title: &str) -> &'static str {
    let tool = title
        .strip_prefix("Allow ")
        .and_then(|rest| rest.strip_suffix('?'))
        .filter(|tool| !tool.is_empty() && !tool.contains(char::is_whitespace));
    match tool {
        Some(tool) if FILE_CHANGE_TOOLS.contains(&tool) => "file-change",
        _ => "command",
    }
}

/// The question shown for a `select`, `input` or `editor` dialog.
pub fn question(question_id: &str, method: &str, title: &str, event: &Value) -> Value {
    let options: Vec<Value> = match method {
        "select" => field(event, "options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|option| {
                        let label = if option.is_empty() {
                            "Empty value"
                        } else {
                            option
                        };
                        json!({"label": label, "description": label, "value": option})
                    })
                    .collect()
            })
            .unwrap_or_default(),
        "editor" => Vec::new(),
        _ => vec![json!({
            "label": "Submit empty value",
            "description": "Send an empty string to the extension.",
            "value": "",
        })],
    };
    // Select and editor dialogs carry only a title, so show it once, as the question.
    let detail = [string(event, "message"), string(event, "placeholder")]
        .into_iter()
        .flatten()
        .find(|text| !text.trim().is_empty());
    let question_title = if title.trim().is_empty() {
        "Question"
    } else {
        title
    };
    let mut question = json!({
        "id": question_id,
        "header": if detail.is_some() { question_title } else { "Question" },
        "question": detail.unwrap_or(question_title),
        "options": options,
    });
    if method == "editor" {
        question["initialAnswer"] = json!(string(event, "prefill").unwrap_or(""));
    }
    question
}

/// The dialog response for a decision or answer. Anything unrecognised cancels.
pub fn ui_response(method: &str, decision: Option<&str>, answer: Option<&Value>) -> Value {
    if method == "confirm" {
        return match decision {
            Some("accept" | "acceptForSession") => json!({"confirmed": true}),
            Some("decline") => json!({"confirmed": false}),
            _ => json!({"cancelled": true}),
        };
    }
    // The RPC distinguishes an empty dialog value from cancellation.
    match answer {
        Some(Value::String(value)) => json!({"value": value}),
        _ => json!({"cancelled": true}),
    }
}

fn is_bounded(value: &Value) -> bool {
    serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= MAX_STRUCTURED_TOOL_OUTPUT_BYTES)
}

/// The stored output of a tool call: plain text when that is all there is,
/// otherwise the content blocks plus bounded structured output.
pub fn tool_output(result: Option<&Value>, tool_name: &str) -> Option<Value> {
    let result = result?;
    let content: Vec<Value> = match field(result, "content") {
        Some(Value::Array(blocks)) => blocks.clone(),
        Some(Value::String(text)) => vec![json!({"type": "text", "text": text})],
        _ => Vec::new(),
    };
    let mut structured = field(result, "structuredContent").cloned();
    let details = field(result, "details");
    let is_mcp_result = tool_name.starts_with("mcp__")
        && details.is_some_and(|d| string(d, "server").is_some() && string(d, "tool").is_some())
        && structured
            .as_ref()
            .and_then(|s| field(s, "content"))
            .is_some_and(Value::is_array);
    if is_mcp_result {
        structured = structured
            .as_ref()
            .and_then(|s| field(s, "structuredContent"))
            .cloned();
    }
    let text = content_text(Some(&Value::Array(content.clone())));
    if structured.as_ref().and_then(Value::as_str) == Some(text.as_str()) {
        structured = None;
    }
    if structured.as_ref().is_some_and(|s| !is_bounded(s)) {
        let mut content = content;
        content.push(json!({
            "type": "text",
            "text": "Structured output omitted because it exceeds the stored result limit.",
        }));
        return Some(json!({"content": content}));
    }
    if !is_mcp_result
        && structured.is_none()
        && content
            .iter()
            .all(|block| string(block, "type") == Some("text"))
    {
        return (!text.is_empty()).then_some(Value::String(text));
    }
    let mut output = json!({"content": content});
    if let Some(structured) = structured {
        output["structuredContent"] = structured;
    }
    Some(output)
}

/// Token breakdown of one assistant message. Pi reports uncached input separately.
pub fn message_token_usage(usage: &Value) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    let cached = non_negative_integer(usage, "cacheRead");
    if let Some(uncached) = non_negative_integer(usage, "input") {
        let total =
            uncached + cached.unwrap_or(0) + non_negative_integer(usage, "cacheWrite").unwrap_or(0);
        out.insert("inputTokens".into(), json!(total));
    }
    if let Some(cached) = cached {
        out.insert("cachedInputTokens".into(), json!(cached));
    }
    if let Some(output) = non_negative_integer(usage, "output") {
        out.insert("outputTokens".into(), json!(output));
    }
    out
}

/// `…/my-extension/index.ts` → `my-extension`; `…/guard.ts` → `guard`.
pub fn extension_display_name(path: Option<&str>) -> String {
    let Some(path) = path else {
        return "Pi extension".to_owned();
    };
    let normalized = path.replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    let stem = |segment: &str| match segment.rfind('.') {
        Some(dot) if dot > 0 => segment[..dot].to_owned(),
        _ => segment.to_owned(),
    };
    let file = segments.last().map(|s| stem(s)).unwrap_or_default();
    let name = if file == "index" && segments.len() >= 2 {
        segments[segments.len() - 2].to_owned()
    } else {
        file
    };
    if name.is_empty() {
        "Pi extension".to_owned()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_command_requires_a_word_boundary() {
        assert_eq!(
            parse_compact_command(" /compact "),
            Some(CompactCommand {
                custom_instructions: None
            })
        );
        assert_eq!(
            parse_compact_command("/compact keep the plan"),
            Some(CompactCommand {
                custom_instructions: Some("keep the plan".into())
            })
        );
        assert_eq!(parse_compact_command("/compactly"), None);
        assert_eq!(parse_compact_command("please /compact"), None);
    }

    #[test]
    fn approval_kind_follows_the_tool_in_the_title() {
        assert_eq!(approval_request_kind("Allow edit?"), "file-change");
        assert_eq!(approval_request_kind("Allow write?"), "file-change");
        assert_eq!(approval_request_kind("Allow bash?"), "command");
        assert_eq!(approval_request_kind("Allow edit this file?"), "command");
        assert_eq!(approval_request_kind("Delete everything?"), "command");
    }

    #[test]
    fn dialog_responses_distinguish_empty_from_cancelled() {
        assert_eq!(
            ui_response("confirm", Some("acceptForSession"), None),
            json!({"confirmed": true})
        );
        assert_eq!(
            ui_response("confirm", Some("decline"), None),
            json!({"confirmed": false})
        );
        assert_eq!(
            ui_response("confirm", Some("cancel"), None),
            json!({"cancelled": true})
        );
        assert_eq!(
            ui_response("input", None, Some(&json!(""))),
            json!({"value": ""})
        );
        assert_eq!(
            ui_response("select", None, Some(&json!(["a"]))),
            json!({"cancelled": true})
        );
        assert_eq!(
            ui_response("select", None, None),
            json!({"cancelled": true})
        );
    }

    #[test]
    fn questions_show_the_title_once() {
        let select = question("q", "select", "Pick one", &json!({"options": ["a", ""]}));
        assert_eq!(select["header"], "Question");
        assert_eq!(select["question"], "Pick one");
        assert_eq!(select["options"][1]["label"], "Empty value");
        assert_eq!(select["options"][1]["value"], "");
        let input = question("q", "input", "Name", &json!({"placeholder": "your name"}));
        assert_eq!(input["header"], "Name");
        assert_eq!(input["question"], "your name");
        let editor = question("q", "editor", " ", &json!({"prefill": "draft"}));
        assert_eq!(editor["question"], "Question");
        assert_eq!(editor["initialAnswer"], "draft");
        assert_eq!(editor["options"], json!([]));
    }

    #[test]
    fn tool_output_collapses_text_and_bounds_structured_values() {
        assert_eq!(
            tool_output(
                Some(&json!({"content": [{"type": "text", "text": "hi"}]})),
                "read"
            ),
            Some(json!("hi"))
        );
        assert_eq!(tool_output(Some(&json!({"content": []})), "read"), None);
        let structured = tool_output(
            Some(&json!({"content": "x", "structuredContent": {"n": 1}})),
            "custom",
        )
        .unwrap();
        assert_eq!(structured["structuredContent"], json!({"n": 1}));
        let huge = "x".repeat(MAX_STRUCTURED_TOOL_OUTPUT_BYTES);
        let bounded = tool_output(
            Some(&json!({"content": [], "structuredContent": {"blob": huge}})),
            "custom",
        )
        .unwrap();
        assert!(bounded.get("structuredContent").is_none());
        let mcp = tool_output(
            Some(&json!({
                "content": [{"type": "text", "text": "ok"}],
                "details": {"server": "s", "tool": "t"},
                "structuredContent": {"content": [], "structuredContent": {"v": 2}}
            })),
            "mcp__s__t",
        )
        .unwrap();
        assert_eq!(mcp["structuredContent"], json!({"v": 2}));
    }

    #[test]
    fn usage_adds_cache_tokens_to_input() {
        let usage = message_token_usage(
            &json!({"input": 10, "cacheRead": 5, "cacheWrite": 2, "output": 7}),
        );
        assert_eq!(usage["inputTokens"], 17);
        assert_eq!(usage["cachedInputTokens"], 5);
        assert_eq!(usage["outputTokens"], 7);
    }

    #[test]
    fn extension_names_come_from_the_path() {
        assert_eq!(extension_display_name(Some("/x/guard/index.ts")), "guard");
        assert_eq!(extension_display_name(Some("C:\\ext\\lint.js")), "lint");
        assert_eq!(extension_display_name(None), "Pi extension");
    }
}
