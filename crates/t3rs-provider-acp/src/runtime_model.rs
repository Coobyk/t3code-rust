//! Pure model of an ACP session: parsing `session/update` notifications into
//! runtime events, tracking tool-call and terminal state, and the bounds that
//! keep cumulative agent output from flooding event ingestion.

use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::client_policy::{changed_paths_of_tool_call, merge_changed_paths, AcpChangedPaths};
use crate::tool_activity::{
    derive_tool_activity_presentation, extract_command_from_title, merge_tool_activity_data,
};

fn chars(text: &str) -> usize {
    text.chars().count()
}

fn take_chars(text: &str, maximum: usize) -> String {
    text.chars().take(maximum).collect()
}

fn tail_chars(text: &str, maximum: usize) -> String {
    let count = chars(text);
    text.chars().skip(count.saturating_sub(maximum)).collect()
}

fn non_null(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
}

// --- session modes and config options ----------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpSessionMode {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpSessionModeState {
    pub current_mode_id: String,
    pub available_modes: Vec<AcpSessionMode>,
}

fn config_options(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn is_select(option: &Value) -> bool {
    option.get("type").and_then(Value::as_str) == Some("select")
}

fn category_is(option: &Value, category: &str) -> bool {
    option.get("category").and_then(Value::as_str) == Some(category)
}

fn option_id(option: &Value) -> &str {
    option.get("id").and_then(Value::as_str).unwrap_or("")
}

/// ACP resolves options in the same category by array order.
pub fn find_model_config_option(options: Option<&Value>) -> Option<&Value> {
    config_options(options).iter().find(|option| {
        category_is(option, "model") && is_select(option) && !option_id(option).trim().is_empty()
    })
}

pub fn extract_model_config_id(session_response: &Value) -> Option<String> {
    find_model_config_option(session_response.get("configOptions"))
        .map(|option| option_id(option).trim().to_owned())
}

pub fn find_session_config_option<'a>(
    options: Option<&'a Value>,
    config_id: &str,
) -> Option<&'a Value> {
    let config_id = config_id.trim();
    if config_id.is_empty() {
        return None;
    }
    config_options(options)
        .iter()
        .find(|option| option_id(option).trim() == config_id)
}

fn flat_select_options(option: &Value) -> Vec<&Value> {
    let mut flat = Vec::new();
    for entry in option
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match entry.get("options").and_then(Value::as_array) {
            Some(group) if entry.get("value").is_none() => flat.extend(group.iter()),
            _ => flat.push(entry),
        }
    }
    flat
}

/// Every value a select option accepts, groups flattened. Empty for booleans.
pub fn collect_session_config_option_values(option: &Value) -> Vec<String> {
    if !is_select(option) {
        return Vec::new();
    }
    flat_select_options(option)
        .into_iter()
        .filter_map(|entry| {
            entry
                .get("value")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

/// The session's modes: v1 `modes`, else its `category: "mode"` select option.
pub fn parse_session_mode_state(session_response: &Value) -> Option<AcpSessionModeState> {
    let mode_config = config_options(session_response.get("configOptions"))
        .iter()
        .find(|option| category_is(option, "mode") && is_select(option));
    let (current, available): (String, Vec<(String, String, Option<String>)>) =
        match non_null(session_response.get("modes")) {
            Some(modes) => (
                modes
                    .get("currentModeId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                modes
                    .get("availableModes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|mode| {
                        (
                            mode.get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            mode.get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            mode.get("description")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        )
                    })
                    .collect(),
            ),
            None => {
                let config = mode_config?;
                (
                    config
                        .get("currentValue")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    flat_select_options(config)
                        .into_iter()
                        .map(|option| {
                            (
                                option
                                    .get("value")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                option
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                                option
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                            )
                        })
                        .collect(),
                )
            }
        };
    let current_mode_id = current.trim().to_owned();
    if current_mode_id.is_empty() {
        return None;
    }
    let available_modes: Vec<AcpSessionMode> = available
        .into_iter()
        .filter_map(|(id, name, description)| {
            let (id, name) = (id.trim().to_owned(), name.trim().to_owned());
            if id.is_empty() || name.is_empty() {
                return None;
            }
            let description = description
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty());
            Some(AcpSessionMode {
                id,
                name,
                description,
            })
        })
        .collect();
    if available_modes.is_empty() {
        return None;
    }
    Some(AcpSessionModeState {
        current_mode_id,
        available_modes,
    })
}

// --- content ------------------------------------------------------------

const MAX_ACP_CONTENT_TEXT_LENGTH: usize = 65_536;

fn bounded_metadata(value: Option<&Value>, maximum: usize) -> String {
    value
        .and_then(Value::as_str)
        .map(|text| take_chars(text.trim(), maximum))
        .unwrap_or_default()
}

fn bounded_uri(value: Option<&Value>) -> String {
    let uri = bounded_metadata(value, 4_096);
    if uri.to_lowercase().starts_with("data:") {
        String::new()
    } else {
        uri
    }
}

/// What a content block shows as text. Binary payloads become a short label.
pub fn content_block_display_text(content: &Value) -> Option<String> {
    let text_of = |value: Option<&Value>| {
        take_chars(
            value.and_then(Value::as_str).unwrap_or(""),
            MAX_ACP_CONTENT_TEXT_LENGTH,
        )
    };
    match content.get("type").and_then(Value::as_str)? {
        "text" => Some(text_of(content.get("text"))),
        "resource_link" => {
            let mut label = bounded_metadata(content.get("title"), 512);
            if label.is_empty() {
                label = bounded_metadata(content.get("name"), 512);
            }
            if label.is_empty() {
                label = "resource".to_owned();
            }
            let description = bounded_metadata(content.get("description"), 2_048);
            let uri = bounded_uri(content.get("uri"));
            let head = if description.is_empty() {
                label
            } else {
                format!("{label}: {description}")
            };
            Some(if uri.is_empty() {
                head
            } else {
                format!("{head}\n{uri}")
            })
        }
        "resource" => {
            let resource = content.get("resource");
            if let Some(text) = resource.and_then(|resource| resource.get("text")) {
                return Some(text_of(Some(text)));
            }
            let mime =
                bounded_metadata(resource.and_then(|resource| resource.get("mimeType")), 256);
            let uri = bounded_uri(resource.and_then(|resource| resource.get("uri")));
            let mime = if mime.is_empty() {
                String::new()
            } else {
                format!(" ({mime})")
            };
            let uri = if uri.is_empty() {
                String::new()
            } else {
                format!(": {uri}")
            };
            Some(format!("[ACP binary resource{mime}{uri}]"))
        }
        "image" => {
            let mime = bounded_metadata(content.get("mimeType"), 256);
            let mime = if mime.is_empty() {
                "unknown type".to_owned()
            } else {
                mime
            };
            let uri = bounded_uri(content.get("uri"));
            let uri = if uri.is_empty() {
                String::new()
            } else {
                format!(": {uri}")
            };
            Some(format!("[ACP image ({mime}){uri}]"))
        }
        "audio" => {
            let mime = bounded_metadata(content.get("mimeType"), 256);
            Some(format!(
                "[ACP audio ({})]",
                if mime.is_empty() {
                    "unknown type"
                } else {
                    &mime
                }
            ))
        }
        "_t3_unknown" => {
            let original = bounded_metadata(content.get("originalType"), 128);
            Some(format!(
                "[Unsupported ACP content: {}]",
                if original.is_empty() {
                    "unknown"
                } else {
                    &original
                }
            ))
        }
        _ => None,
    }
}

fn sanitize_tool_call_content(content: &[Value]) -> Vec<Value> {
    content
        .iter()
        .map(|entry| match entry.get("type").and_then(Value::as_str) {
            Some("content") => json!({
                "type": "content",
                "content": {
                    "type": "text",
                    "text": entry.get("content").and_then(content_block_display_text).unwrap_or_default(),
                },
            }),
            Some("diff") => {
                let mut diff = Map::new();
                diff.insert("type".to_owned(), json!("diff"));
                if let Some(changes) = entry.get("changes") {
                    diff.insert("changes".to_owned(), changes.clone());
                    if let Some(patch) = entry.get("patch") {
                        diff.insert("patch".to_owned(), patch.clone());
                    }
                } else {
                    diff.insert("path".to_owned(), entry.get("path").cloned().unwrap_or(Value::Null));
                    if let Some(old_text) = entry.get("oldText") {
                        diff.insert("oldText".to_owned(), old_text.clone());
                    }
                    diff.insert("newText".to_owned(), entry.get("newText").cloned().unwrap_or(Value::Null));
                }
                Value::Object(diff)
            }
            Some("terminal") => json!({
                "type": "terminal",
                "terminalId": entry.get("terminalId").cloned().unwrap_or(Value::Null),
            }),
            _ => {
                let original = bounded_metadata(entry.get("originalType"), 128);
                json!({
                    "type": "_t3_unknown",
                    "originalType": if original.is_empty() { "unknown".to_owned() } else { original },
                    "raw": null,
                })
            }
        })
        .collect()
}

// --- tool calls ----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpToolCallStatus {
    Pending,
    InProgress,
    RequiresAction,
    Completed,
    Failed,
}

impl AcpToolCallStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "inProgress",
            Self::RequiresAction => "requiresAction",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcpToolCallState {
    pub tool_call_id: String,
    pub kind: Option<String>,
    pub title: Option<String>,
    pub status: Option<AcpToolCallStatus>,
    pub command: Option<String>,
    pub detail: Option<String>,
    pub data: Map<String, Value>,
    /// Every path any notification of this call named, as sent, or unknown;
    /// absent when none did. It only grows.
    pub changed_paths: Option<AcpChangedPaths>,
}

fn normalize_plan_step_status(raw: Option<&str>) -> &'static str {
    match raw {
        Some("completed") => "completed",
        Some("cancelled") => "cancelled",
        Some("in_progress" | "inProgress") => "inProgress",
        _ => "pending",
    }
}

fn normalize_tool_call_status(
    raw: Option<&Value>,
    fallback: Option<AcpToolCallStatus>,
) -> Option<AcpToolCallStatus> {
    match raw.and_then(Value::as_str) {
        Some("pending") => Some(AcpToolCallStatus::Pending),
        Some("in_progress" | "inProgress") => Some(AcpToolCallStatus::InProgress),
        Some("completed") => Some(AcpToolCallStatus::Completed),
        Some("failed" | "cancelled") => Some(AcpToolCallStatus::Failed),
        _ => fallback,
    }
}

/// `verbatim` keeps each string as the agent sent it. An approval shows that text, edges included.
fn normalize_command_value(value: Option<&Value>, verbatim: bool) -> Option<String> {
    match value? {
        Value::String(text) if !text.trim().is_empty() => Some(if verbatim {
            text.clone()
        } else {
            text.trim().to_owned()
        }),
        Value::Array(entries) => {
            let parts: Vec<&str> = entries
                .iter()
                .filter_map(Value::as_str)
                .filter(|entry| !entry.trim().is_empty())
                .map(|entry| if verbatim { entry } else { entry.trim() })
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(" "))
            }
        }
        _ => None,
    }
}

fn command_from_title(title: Option<&str>, verbatim: bool) -> Option<String> {
    if !verbatim {
        return extract_command_from_title(title);
    }
    let title = title?;
    let start = title.find('`')? + 1;
    let end = start + title[start..].find('`')?;
    let command = &title[start..end];
    if command.trim().is_empty() {
        None
    } else {
        Some(command.to_owned())
    }
}

fn extract_tool_call_command(
    raw_input: Option<&Value>,
    title: Option<&str>,
    kind: Option<&str>,
    verbatim: bool,
) -> Option<String> {
    if let Some(input) = raw_input.and_then(Value::as_object) {
        if let Some(direct) = normalize_command_value(input.get("command"), verbatim) {
            return Some(direct);
        }
        let executable = input
            .get("executable")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let args = normalize_command_value(input.get("args"), verbatim);
        match (executable.is_empty(), args) {
            (false, Some(args)) => return Some(format!("{executable} {args}")),
            (false, None) => return Some(executable.to_owned()),
            _ => {}
        }
    }
    // Only execute tools may treat titles as commands.
    if kind != Some("execute") {
        return None;
    }
    command_from_title(title, verbatim)
}

fn file_path_from_tool_value(value: Option<&Value>) -> Option<&str> {
    value?.as_str().filter(|path| !path.trim().is_empty())
}

fn locations_from_tool_call_input(input: &Map<String, Value>) -> Option<Vec<Value>> {
    let given = input.get("locations");
    if given.is_some_and(|locations| {
        locations.is_null() || locations.as_array().is_some_and(Vec::is_empty)
    }) {
        return Some(Vec::new());
    }
    let mut locations: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut push_path = |value: Option<&Value>, locations: &mut Vec<Value>| {
        if let Some(path) = file_path_from_tool_value(value) {
            if !seen.iter().any(|existing| existing == path) {
                seen.push(path.to_owned());
                locations.push(json!({ "path": path }));
            }
        }
    };
    for location in given.and_then(Value::as_array).into_iter().flatten() {
        let before = locations.len();
        push_path(location.get("path"), &mut locations);
        if locations.len() > before {
            // Keep the location's other fields (line numbers).
            let mut full = location.clone();
            if let (Some(full), Some(path)) =
                (full.as_object_mut(), locations[before].get("path").cloned())
            {
                full.insert("path".to_owned(), path);
            }
            locations[before] = full;
        }
    }
    for entry in input
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if entry.get("type").and_then(Value::as_str) == Some("diff") && entry.get("path").is_some()
        {
            push_path(entry.get("path"), &mut locations);
        }
    }
    for source in ["rawInput", "rawOutput"] {
        if let Some(record) = input.get(source).and_then(Value::as_object) {
            for key in ["path", "filePath", "file_path"] {
                push_path(record.get(key), &mut locations);
            }
        }
    }
    if locations.is_empty() {
        None
    } else {
        Some(locations)
    }
}

/// Agents resend cumulative output; bound it to avoid flooding event ingestion.
pub const TOOL_CALL_CONTENT_MAX_CHARS: usize = 8_000;
pub const TOOL_CALL_CONTENT_TRUNCATION_MARKER: &str = "[Earlier output truncated]\n\n";

/// The tail to keep, or `None` when the text fits or was already bounded.
fn retained_tool_call_output_tail(text: &str) -> Option<String> {
    let length = chars(text);
    if length <= TOOL_CALL_CONTENT_MAX_CHARS
        || (text.starts_with(TOOL_CALL_CONTENT_TRUNCATION_MARKER)
            && length <= TOOL_CALL_CONTENT_MAX_CHARS + chars(TOOL_CALL_CONTENT_TRUNCATION_MARKER))
    {
        return None;
    }
    Some(tail_chars(text, TOOL_CALL_CONTENT_MAX_CHARS))
}

fn bound_tool_call_output_text(text: &str) -> String {
    match retained_tool_call_output_tail(text) {
        Some(tail) => format!("{TOOL_CALL_CONTENT_TRUNCATION_MARKER}{tail}"),
        None => text.to_owned(),
    }
}

const RAW_OUTPUT_TEXT_FIELDS: [&str; 4] = ["content", "stdout", "stderr", "output"];

/// rawOutput can duplicate cumulative output and bypass content limits.
fn bound_tool_call_raw_output(raw_output: &Value) -> Value {
    let Some(record) = raw_output.as_object() else {
        return raw_output.clone();
    };
    let mut bounded = record.clone();
    for field in RAW_OUTPUT_TEXT_FIELDS {
        if let Some(text) = record.get(field).and_then(Value::as_str) {
            if chars(text) > TOOL_CALL_CONTENT_MAX_CHARS {
                bounded.insert(field.to_owned(), json!(bound_tool_call_output_text(text)));
            }
        }
    }
    Value::Object(bounded)
}

fn tool_call_content_text(entry: &Value) -> Option<&str> {
    if entry.get("type").and_then(Value::as_str) != Some("content") {
        return None;
    }
    let content = entry.get("content")?;
    if content.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    content.get("text").and_then(Value::as_str)
}

fn text_content_entry(text: String) -> Value {
    json!({ "type": "content", "content": { "type": "text", "text": text } })
}

fn bound_tool_call_content_entries(content: &[Value]) -> Vec<Value> {
    content
        .iter()
        .map(|entry| match tool_call_content_text(entry) {
            Some(text) if chars(text) > TOOL_CALL_CONTENT_MAX_CHARS => {
                let trimmed = text.trim();
                text_content_entry(bound_tool_call_output_text(if trimmed.is_empty() {
                    text
                } else {
                    trimmed
                }))
            }
            _ => entry.clone(),
        })
        .collect()
}

fn distribute_retained_tail_across_content(content: &[Value], tail: &str) -> Vec<Value> {
    // Offsets are in characters of the newline-joined text.
    let mut ranges: Vec<Option<(usize, usize, &str)>> = vec![None; content.len()];
    let mut offset = 0;
    let mut seen_text = false;
    for (index, entry) in content.iter().enumerate() {
        let Some(text) = tool_call_content_text(entry)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            continue;
        };
        if seen_text {
            offset += 1;
        }
        seen_text = true;
        let end = offset + chars(text);
        ranges[index] = Some((offset, end, text));
        offset = end;
    }
    let tail_start = offset.saturating_sub(chars(tail));
    let mut marker_pending = true;
    let mut distributed = Vec::new();
    for (index, entry) in content.iter().enumerate() {
        if tool_call_content_text(entry).is_none() {
            distributed.push(entry.clone());
            continue;
        }
        let Some((start, end, text)) = ranges[index] else {
            continue;
        };
        let overlap_start = start.max(tail_start);
        if end <= overlap_start {
            continue;
        }
        let mut piece: String = text
            .chars()
            .skip(overlap_start - start)
            .take(end - overlap_start)
            .collect();
        if marker_pending {
            piece = format!("{TOOL_CALL_CONTENT_TRUNCATION_MARKER}{piece}");
            marker_pending = false;
        }
        distributed.push(text_content_entry(piece));
    }
    distributed
}

fn extract_text_content(content: Option<&Value>) -> (Option<String>, Option<Vec<Value>>) {
    let Some(content) = content.and_then(Value::as_array) else {
        return (None, None);
    };
    let chunks: Vec<&str> = content
        .iter()
        .filter_map(|entry| {
            tool_call_content_text(entry)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .collect();
    if chunks.is_empty() {
        return (None, Some(bound_tool_call_content_entries(content)));
    }
    let joined = chunks.join("\n");
    match retained_tool_call_output_tail(&joined) {
        None => (Some(joined), Some(bound_tool_call_content_entries(content))),
        Some(tail) => (
            Some(format!("{TOOL_CALL_CONTENT_TRUNCATION_MARKER}{tail}")),
            Some(distribute_retained_tail_across_content(content, &tail)),
        ),
    }
}

fn normalize_tool_kind(kind: Option<&Value>) -> Option<String> {
    kind?
        .as_str()
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
        .map(str::to_owned)
}

fn canonical_item_type(kind: Option<&str>) -> &'static str {
    match kind {
        Some("execute") => "command_execution",
        Some("edit" | "delete" | "move") => "file_change",
        Some("search" | "fetch") => "web_search",
        _ => "dynamic_tool_call",
    }
}

const TOOL_FALLBACK_SUMMARY: &str = "Tool";

/// Builds tool-call state from a `tool_call`-shaped object (`toolCallId`,
/// `name`, `title`, `kind`, `status`, `rawInput`, `rawOutput`, `content`,
/// `locations`, `_meta`). `None` when it has no usable id.
pub fn make_tool_call_state(
    input: &Value,
    fallback_status: Option<AcpToolCallStatus>,
) -> Option<AcpToolCallState> {
    let fields = input.as_object()?;
    let tool_call_id = fields.get("toolCallId")?.as_str()?.trim().to_owned();
    if tool_call_id.is_empty() {
        return None;
    }
    let title = fields
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty());
    let kind = normalize_tool_kind(fields.get("kind"));
    let command = extract_tool_call_command(fields.get("rawInput"), title, kind.as_deref(), false);
    let (text_content, bounded_content) = extract_text_content(fields.get("content"));
    let normalized_title = title.filter(|title| {
        let lower = title.to_lowercase();
        lower != "terminal" && lower != "tool call"
    });
    let mut data = Map::new();
    data.insert("toolCallId".to_owned(), json!(tool_call_id));
    // ACP v2 clears a field set to null; merge_tool_call_state consumes these markers.
    for (key, source) in [
        ("name", "name"),
        ("title", "title"),
        ("kind", "kind"),
        ("status", "status"),
        ("content", "content"),
        ("rawInput", "rawInput"),
        ("meta", "_meta"),
    ] {
        if fields.get(source).is_some_and(Value::is_null) {
            data.insert(key.to_owned(), Value::Null);
        }
    }
    if let Some(name) = non_null(fields.get("name")) {
        data.insert("name".to_owned(), name.clone());
    }
    if let Some(kind) = &kind {
        data.insert("kind".to_owned(), json!(kind));
    }
    if let Some(title) = title {
        // Identity checks need the verbatim title; presentation summarizes the state title.
        data.insert("title".to_owned(), json!(title));
    }
    if let Some(command) = &command {
        data.insert("command".to_owned(), json!(command));
    }
    if let Some(raw_input) = fields.get("rawInput") {
        data.insert("rawInput".to_owned(), raw_input.clone());
    }
    if let Some(raw_output) = fields.get("rawOutput") {
        data.insert(
            "rawOutput".to_owned(),
            bound_tool_call_raw_output(raw_output),
        );
    }
    if let Some(content) = fields.get("content").and_then(Value::as_array) {
        let source = bounded_content.as_deref().unwrap_or(content);
        data.insert(
            "content".to_owned(),
            Value::Array(sanitize_tool_call_content(source)),
        );
    }
    if let Some(locations) = locations_from_tool_call_input(fields) {
        data.insert("locations".to_owned(), Value::Array(locations));
    }
    if let Some(meta) = fields.get("_meta").filter(|meta| meta.is_object()) {
        // Some agents identify MCP calls only in metadata.
        data.insert("meta".to_owned(), meta.clone());
    }
    let fallback_detail = command
        .as_deref()
        .or(normalized_title)
        .or(text_content.as_deref());
    let has_presentation_seed =
        title.is_some() || kind.is_some() || command.is_some() || text_content.is_some();
    let presentation = has_presentation_seed.then(|| {
        derive_tool_activity_presentation(
            Some(canonical_item_type(kind.as_deref())),
            title,
            fallback_detail,
            Some(&data),
            Some(title.unwrap_or(TOOL_FALLBACK_SUMMARY)),
        )
    });
    // A titleless update omits an unchanged title; the generic fallback must not replace it.
    let presentation_title = presentation
        .as_ref()
        .map(|presentation| presentation.summary.clone())
        .filter(|summary| {
            !(title.is_none() && summary == TOOL_FALLBACK_SUMMARY) && !summary.is_empty()
        });
    let changed_paths = changed_paths_of_tool_call(
        fields.get("locations"),
        fields.get("content"),
        fields.get("rawInput"),
    );
    Some(AcpToolCallState {
        tool_call_id,
        kind,
        title: presentation_title,
        status: normalize_tool_call_status(fields.get("status"), fallback_status),
        command,
        detail: presentation
            .and_then(|presentation| presentation.detail)
            .filter(|detail| !detail.is_empty()),
        data,
        changed_paths: changed_paths_field(changed_paths),
    })
}

fn changed_paths_field(changed_paths: AcpChangedPaths) -> Option<AcpChangedPaths> {
    if changed_paths.is_empty() {
        None
    } else {
        Some(changed_paths)
    }
}

/// Folds an update into the tracked state of the same call.
pub fn merge_tool_call_state(
    previous: Option<&AcpToolCallState>,
    next: &AcpToolCallState,
) -> AcpToolCallState {
    let cleared = |key: &str| next.data.get(key).is_some_and(Value::is_null);
    let next_kind = next.kind.clone().or_else(|| {
        next.data
            .get("kind")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let kind = if cleared("kind") {
        next_kind
    } else {
        next_kind.or_else(|| previous.and_then(|p| p.kind.clone()))
    };
    let title = if cleared("title") {
        next.title.clone()
    } else {
        next.title
            .clone()
            .or_else(|| previous.and_then(|p| p.title.clone()))
    };
    let status = if cleared("status") {
        next.status
    } else {
        next.status.or(previous.and_then(|p| p.status))
    };
    AcpToolCallState {
        tool_call_id: next.tool_call_id.clone(),
        kind,
        title,
        status,
        command: next
            .command
            .clone()
            .or_else(|| previous.and_then(|p| p.command.clone())),
        detail: next
            .detail
            .clone()
            .or_else(|| previous.and_then(|p| p.detail.clone())),
        data: merge_tool_activity_data(previous.map(|p| &p.data), &next.data),
        changed_paths: changed_paths_field(merge_changed_paths(
            previous.and_then(|p| p.changed_paths.as_ref()),
            next.changed_paths.as_ref(),
        )),
    }
}

// Bounded terminal tails still shift on each redraw; coalesce those updates.
const TOOL_CALL_UPDATE_MIN_DETAIL_GROWTH_CHARS: usize = 256;
const TOOL_CALL_UPDATE_COALESCE_LIMIT: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolCallEmitDecision {
    pub emit: bool,
    pub skipped_since_emit: u32,
}

/// Command detail is static; measure stdout in content/rawOutput to detect progress.
pub fn tool_call_progress_length(state: &AcpToolCallState) -> usize {
    let content_chars: usize = state
        .data
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(tool_call_content_text)
        .map(chars)
        .sum();
    let raw_output_chars: usize = state
        .data
        .get("rawOutput")
        .and_then(Value::as_object)
        .map(|raw| {
            RAW_OUTPUT_TEXT_FIELDS
                .iter()
                .filter_map(|field| raw.get(*field)?.as_str())
                .map(chars)
                .sum()
        })
        .unwrap_or(0);
    state
        .detail
        .as_deref()
        .map_or(0, chars)
        .max(content_chars)
        .max(raw_output_chars)
}

fn tool_call_content_texts(state: &AcpToolCallState) -> String {
    state
        .data
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|entry| tool_call_content_text(entry).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\u{0}")
}

fn locations_changed(previous: &AcpToolCallState, next: &AcpToolCallState) -> bool {
    previous.data.get("locations") != next.data.get("locations")
}

pub fn tool_call_visible_output_changed(
    previous: &AcpToolCallState,
    next: &AcpToolCallState,
) -> bool {
    previous.detail != next.detail
        || locations_changed(previous, next)
        || tool_call_content_texts(previous) != tool_call_content_texts(next)
        || previous.data.get("rawOutput") != next.data.get("rawOutput")
}

/// Whether a merged update is worth an event: always for a new call, a
/// title, status or location change, or a terminal status; output growth is
/// coalesced.
pub fn decide_tool_call_update_emission(
    previous: Option<&AcpToolCallState>,
    next: &AcpToolCallState,
    last_emitted_detail_length: Option<usize>,
    skipped_since_emit: u32,
) -> ToolCallEmitDecision {
    let emit = ToolCallEmitDecision {
        emit: true,
        skipped_since_emit: 0,
    };
    if next.status.is_some_and(AcpToolCallStatus::is_terminal) {
        return emit;
    }
    let Some(previous) = previous else {
        return emit;
    };
    if previous.title != next.title
        || previous.status != next.status
        || locations_changed(previous, next)
    {
        return emit;
    }
    let output_unchanged = previous.data.get("content") == next.data.get("content")
        && previous.data.get("rawOutput") == next.data.get("rawOutput");
    if previous.detail == next.detail && output_unchanged {
        return ToolCallEmitDecision {
            emit: false,
            skipped_since_emit,
        };
    }
    let grew_meaningfully = last_emitted_detail_length.is_none_or(|last| {
        tool_call_progress_length(next).abs_diff(last) >= TOOL_CALL_UPDATE_MIN_DETAIL_GROWTH_CHARS
    });
    if grew_meaningfully || skipped_since_emit + 1 >= TOOL_CALL_UPDATE_COALESCE_LIMIT {
        return emit;
    }
    ToolCallEmitDecision {
        emit: false,
        skipped_since_emit: skipped_since_emit + 1,
    }
}

// --- permission requests -------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct AcpPermissionRequest {
    pub kind: String,
    pub detail: Option<String>,
    pub tool_call: Option<AcpToolCallState>,
}

pub fn parse_permission_request(params: &Value) -> AcpPermissionRequest {
    let sent = params.get("toolCall").cloned().unwrap_or(Value::Null);
    let mut input = Map::new();
    for key in [
        "toolCallId",
        "title",
        "kind",
        "status",
        "rawInput",
        "rawOutput",
        "content",
        "locations",
    ] {
        if let Some(value) = sent.get(key) {
            input.insert(key.to_owned(), value.clone());
        }
    }
    let tool_call = make_tool_call_state(&Value::Object(input), Some(AcpToolCallStatus::Pending));
    let kind = normalize_tool_kind(sent.get("kind")).unwrap_or_else(|| "unknown".to_owned());
    // The person approves the command or title as the agent sent it, so the
    // card gets its edges too: a trailing carriage return is part of what would run.
    let sent_title = sent.get("title").and_then(Value::as_str);
    let command_detail = tool_call.as_ref().and_then(|tool_call| {
        let command = tool_call.command.as_ref()?;
        extract_tool_call_command(
            sent.get("rawInput"),
            sent_title,
            tool_call.kind.as_deref(),
            true,
        )
        .or_else(|| Some(command.clone()))
    });
    let title_detail = tool_call.as_ref().and_then(|tool_call| {
        let title = tool_call.title.as_ref()?;
        match sent_title {
            Some(sent_title) if sent_title.trim() == title => Some(sent_title.to_owned()),
            _ => Some(title.clone()),
        }
    });
    let detail = command_detail
        .or(title_detail)
        .or_else(|| {
            tool_call
                .as_ref()
                .and_then(|tool_call| tool_call.detail.clone())
        })
        .or_else(|| {
            params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(|id| format!("Session {id}"))
        })
        .filter(|detail| !detail.is_empty());
    AcpPermissionRequest {
        kind,
        detail,
        tool_call,
    }
}

// --- session load replay -------------------------------------------------

pub fn session_update_is_replay(params: &Value) -> bool {
    params.pointer("/_meta/isReplay").and_then(Value::as_bool) == Some(true)
}

fn update_kind(params: &Value) -> &str {
    params
        .pointer("/update/sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// Whether an update shows the agent is still replaying a loaded session.
pub fn session_update_counts_as_load_replay_activity(
    params: &Value,
    gated_session_id: Option<&str>,
) -> bool {
    if gated_session_id
        .is_some_and(|gated| params.get("sessionId").and_then(Value::as_str) != Some(gated))
    {
        return false;
    }
    if session_update_is_replay(params) {
        return true;
    }
    let update = params.get("update").unwrap_or(&Value::Null);
    let has_text =
        |content: &Value| content_block_display_text(content).is_some_and(|text| !text.is_empty());
    match update_kind(params) {
        "agent_message_chunk" | "agent_thought_chunk" => {
            update.get("content").is_some_and(has_text)
        }
        "agent_message" | "agent_thought" => update
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|content| content.iter().any(has_text)),
        "tool_call"
        | "tool_call_update"
        | "plan"
        | "plan_update"
        | "plan_removed"
        | "available_commands_update"
        | "current_mode_update"
        | "config_option_update"
        | "session_info_update"
        | "usage_update"
        | "compaction_update"
        | "compaction_summary_chunk" => true,
        _ => false,
    }
}

/// The response used when replay going quiet stands in for `session/load`.
pub fn synthetic_load_session_response_from_initialize(initialize_result: &Value) -> Value {
    let mut response = json!({ "_meta": { "t3SessionLoadReady": "replay_idle" } });
    if let Some(modes) = initialize_result.pointer("/_meta/modeState") {
        let valid = modes.get("currentModeId").is_some_and(Value::is_string)
            && modes
                .get("availableModes")
                .and_then(Value::as_array)
                .is_some_and(|modes| {
                    modes.iter().all(|mode| {
                        mode.get("id").is_some_and(Value::is_string)
                            && mode.get("name").is_some_and(Value::is_string)
                    })
                });
        if valid {
            response["modes"] = modes.clone();
        }
    }
    response
}

pub fn is_synthetic_replay_idle_response(response: &Value) -> bool {
    response
        .pointer("/_meta/t3SessionLoadReady")
        .and_then(Value::as_str)
        == Some("replay_idle")
}

// --- agent terminals -----------------------------------------------------

/// CommandOutputHub reads the last 256 KiB; retain more so its display cut stays unchanged.
pub const MAX_AGENT_TERMINAL_OUTPUT_CHARS: usize = 320 * 1024;
const MAX_ACP_TERMINAL_OUTPUT_BYTES: usize = 4 * MAX_AGENT_TERMINAL_OUTPUT_CHARS;
const ACP_TERMINAL_OUTPUT_TRIM_BYTES: usize = 256 * 1024;
const MAX_ACP_TERMINAL_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AcpAgentTerminalState {
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub output: String,
    pub exit_status: Option<Value>,
    /// Bytes of a UTF-8 sequence split across frames.
    pub pending_output_bytes: Vec<u8>,
}

const LENIENT_BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

fn decode_base64_terminal_frame(encoded: &str) -> Option<Vec<u8>> {
    if encoded.len() > MAX_ACP_TERMINAL_FRAME_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let padding = if encoded.ends_with("==") {
        2
    } else if encoded.ends_with('=') {
        1
    } else {
        0
    };
    let data_length = encoded.len() - padding;
    if encoded.len() % 4 == 1
        || (padding > 0 && !encoded.len().is_multiple_of(4))
        || (padding == 1 && data_length % 4 != 3)
        || (padding == 2 && data_length % 4 != 2)
    {
        return None;
    }
    let decoded = LENIENT_BASE64.decode(encoded).ok()?;
    (decoded.len() <= MAX_ACP_TERMINAL_FRAME_BYTES).then_some(decoded)
}

fn trailing_incomplete_utf8_start(bytes: &[u8]) -> usize {
    let Some(lead_index) = bytes.iter().rposition(|byte| byte & 0xc0 != 0x80) else {
        return bytes.len();
    };
    let expected = match bytes[lead_index] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if bytes.len() - lead_index < expected {
        lead_index
    } else {
        bytes.len()
    }
}

fn decode_terminal_output_chunk(pending: &[u8], encoded: &str) -> Option<(String, Vec<u8>)> {
    let frame = decode_base64_terminal_frame(encoded)?;
    let mut bytes = pending.to_vec();
    bytes.extend_from_slice(&frame);
    let complete_end = trailing_incomplete_utf8_start(&bytes);
    let text = String::from_utf8_lossy(&bytes[..complete_end]).into_owned();
    Some((text, bytes[complete_end..].to_vec()))
}

/// Drops an extra batch at a character boundary so trimming is amortized.
fn append_terminal_output(output: &mut String, text: &str) {
    output.push_str(text);
    if output.len() <= MAX_ACP_TERMINAL_OUTPUT_BYTES {
        return;
    }
    let mut start = output.len() - MAX_ACP_TERMINAL_OUTPUT_BYTES + ACP_TERMINAL_OUTPUT_TRIM_BYTES;
    while !output.is_char_boundary(start) {
        start += 1;
    }
    output.drain(..start);
}

/// Applies a `terminal_update` or `terminal_output_chunk` session update.
pub fn apply_agent_terminal_update(
    previous: Option<&AcpAgentTerminalState>,
    update: &Value,
) -> AcpAgentTerminalState {
    let mut next = previous.cloned().unwrap_or_default();
    if update.get("sessionUpdate").and_then(Value::as_str) == Some("terminal_output_chunk") {
        let Some(data) = update.get("data").and_then(Value::as_str) else {
            return next;
        };
        if let Some((text, pending)) =
            decode_terminal_output_chunk(&next.pending_output_bytes, data)
        {
            append_terminal_output(&mut next.output, &text);
            next.pending_output_bytes = pending;
        }
        return next;
    }
    for (key, slot) in [("command", &mut next.command), ("cwd", &mut next.cwd)] {
        match update.get(key) {
            Some(Value::Null) => *slot = None,
            Some(Value::String(value)) => *slot = Some(value.clone()),
            _ => {}
        }
    }
    if let Some(output) = update.get("output") {
        let decoded = match output {
            Value::Null => Some((String::new(), Vec::new())),
            output => output
                .get("data")
                .and_then(Value::as_str)
                .and_then(|data| decode_terminal_output_chunk(&[], data)),
        };
        if let Some((text, pending)) = decoded {
            next.output.clear();
            append_terminal_output(&mut next.output, &text);
            next.pending_output_bytes = pending;
        }
    }
    match update.get("exitStatus") {
        Some(Value::Null) => next.exit_status = None,
        Some(status) => {
            let pending = std::mem::take(&mut next.pending_output_bytes);
            append_terminal_output(&mut next.output, &String::from_utf8_lossy(&pending));
            next.exit_status = Some(status.clone());
        }
        None => {}
    }
    next
}

// --- session update events -------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct AcpPlanStep {
    pub step: String,
    /// `pending`, `inProgress`, `completed` or `cancelled`.
    pub status: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AcpPlanUpdateKind {
    Items { plan: Vec<AcpPlanStep> },
    Markdown { markdown: String },
    File { uri: String },
    Unknown { content_type: String },
    Removed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AcpPlanUpdate {
    pub native_plan_id: String,
    pub kind: AcpPlanUpdateKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AcpParsedSessionEvent {
    ModeChanged {
        mode_id: String,
    },
    AvailableCommandsUpdated {
        available_commands: Value,
        raw_payload: Value,
    },
    ConfigOptionsUpdated {
        config_options: Value,
        raw_payload: Value,
    },
    AssistantItemStarted {
        item_id: String,
    },
    AssistantItemCompleted {
        item_id: String,
    },
    PlanUpdated {
        payload: AcpPlanUpdate,
        raw_payload: Value,
    },
    ToolCallUpdated {
        tool_call: AcpToolCallState,
        raw_payload: Value,
    },
    ContentDelta {
        item_id: Option<String>,
        message_id: Option<String>,
        text: String,
        raw_payload: Value,
    },
    ThoughtDelta {
        text: String,
        raw_payload: Value,
    },
    /// `usage` is `{ usedTokens, maxTokens?, cost? }`.
    UsageUpdated {
        usage: Value,
        raw_payload: Value,
    },
    /// `metadata` holds `title` and `updatedAt`; null clears a field.
    SessionInfoUpdated {
        metadata: Value,
        raw_payload: Value,
    },
    NoticeReceived {
        severity: String,
        title: String,
        description: Option<String>,
        raw_payload: Value,
    },
    UnknownUpdate {
        update_type: String,
        raw_payload: Value,
    },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedSessionUpdate {
    /// `Some("")` is an empty mode ID an agent advertised.
    pub mode_id: Option<String>,
    pub events: Vec<AcpParsedSessionEvent>,
}

/// Persisted rawPayload must not bypass cumulative output limits.
fn bound_tool_call_raw_payload(params: &Value, tool_call: &AcpToolCallState) -> Value {
    let update = &params["update"];
    let mut bounded = params.clone();
    for key in ["content", "rawOutput"] {
        if let (Some(sent), Some(kept)) = (update.get(key), tool_call.data.get(key)) {
            if sent != kept {
                bounded["update"][key] = kept.clone();
            }
        }
    }
    bounded
}

fn plan_step(content: &str, status: Option<&str>, index: usize) -> AcpPlanStep {
    let trimmed = content.trim();
    AcpPlanStep {
        step: if trimmed.is_empty() {
            format!("Step {}", index + 1)
        } else {
            trimmed.to_owned()
        },
        status: normalize_plan_step_status(status),
    }
}

fn tool_call_event(
    params: &Value,
    fallback: Option<AcpToolCallStatus>,
) -> Option<AcpParsedSessionEvent> {
    let tool_call = make_tool_call_state(&params["update"], fallback)?;
    let raw_payload = bound_tool_call_raw_payload(params, &tool_call);
    Some(AcpParsedSessionEvent::ToolCallUpdated {
        tool_call,
        raw_payload,
    })
}

/// Turns one normalized `session/update` notification into runtime events.
pub fn parse_session_update_event(params: &Value) -> ParsedSessionUpdate {
    use AcpParsedSessionEvent::*;
    let update = params.get("update").unwrap_or(&Value::Null);
    let raw = || params.clone();
    let text = |key: &str| update.get(key).and_then(Value::as_str);
    let mut parsed = ParsedSessionUpdate::default();
    match update_kind(params) {
        "config_option_update" => {
            let config_options = update
                .get("configOptions")
                .cloned()
                .unwrap_or_else(|| json!([]));
            if let Some(modes) =
                parse_session_mode_state(&json!({ "configOptions": config_options }))
            {
                parsed.mode_id = Some(modes.current_mode_id.clone());
                parsed.events.push(ModeChanged {
                    mode_id: modes.current_mode_id,
                });
            }
            parsed.events.push(ConfigOptionsUpdated {
                config_options,
                raw_payload: raw(),
            });
        }
        "available_commands_update" => parsed.events.push(AvailableCommandsUpdated {
            available_commands: update
                .get("availableCommands")
                .cloned()
                .unwrap_or_else(|| json!([])),
            raw_payload: raw(),
        }),
        "current_mode_update" => {
            // An empty ID is a mode an agent can advertise; a whitespace-only ID is not.
            let current = text("currentModeId").unwrap_or(" ");
            if current.is_empty() {
                parsed.mode_id = Some(String::new());
            } else if !current.trim().is_empty() {
                let mode_id = current.trim().to_owned();
                parsed.events.push(ModeChanged {
                    mode_id: mode_id.clone(),
                });
                parsed.mode_id = Some(mode_id);
            }
        }
        "plan" => {
            let plan = update
                .get("entries")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(index, entry)| {
                    plan_step(
                        entry.get("content").and_then(Value::as_str).unwrap_or(""),
                        entry.get("status").and_then(Value::as_str),
                        index,
                    )
                })
                .collect();
            parsed.events.push(PlanUpdated {
                payload: AcpPlanUpdate {
                    native_plan_id: "legacy".to_owned(),
                    kind: AcpPlanUpdateKind::Items { plan },
                },
                raw_payload: raw(),
            });
        }
        "plan_update" => {
            let plan = update.get("plan").unwrap_or(&Value::Null);
            let native_plan_id = plan
                .get("planId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if !native_plan_id.is_empty() {
                let plan_type = plan.get("type").and_then(Value::as_str).unwrap_or("");
                let kind = match (plan_type, plan.get("entries").and_then(Value::as_array)) {
                    ("items", Some(entries)) => AcpPlanUpdateKind::Items {
                        plan: entries
                            .iter()
                            .enumerate()
                            .filter_map(|(index, entry)| {
                                let content = entry.as_object()?.get("content")?.as_str()?;
                                Some(plan_step(
                                    content,
                                    entry.get("status").and_then(Value::as_str),
                                    index,
                                ))
                            })
                            .collect(),
                    },
                    ("markdown", _) if plan.get("content").is_some_and(Value::is_string) => {
                        AcpPlanUpdateKind::Markdown {
                            markdown: plan["content"].as_str().unwrap_or("").to_owned(),
                        }
                    }
                    ("file", _) if plan.get("uri").is_some_and(Value::is_string) => {
                        AcpPlanUpdateKind::File {
                            uri: plan["uri"].as_str().unwrap_or("").to_owned(),
                        }
                    }
                    _ => AcpPlanUpdateKind::Unknown {
                        content_type: plan_type.to_owned(),
                    },
                };
                parsed.events.push(PlanUpdated {
                    payload: AcpPlanUpdate {
                        native_plan_id,
                        kind,
                    },
                    raw_payload: raw(),
                });
            }
        }
        "plan_removed" => {
            let native_plan_id = text("planId").unwrap_or("").trim().to_owned();
            if !native_plan_id.is_empty() {
                parsed.events.push(PlanUpdated {
                    payload: AcpPlanUpdate {
                        native_plan_id,
                        kind: AcpPlanUpdateKind::Removed,
                    },
                    raw_payload: raw(),
                });
            }
        }
        "tool_call" => parsed
            .events
            .extend(tool_call_event(params, Some(AcpToolCallStatus::Pending))),
        "tool_call_update" => parsed.events.extend(tool_call_event(params, None)),
        "agent_message_chunk" => {
            if let Some(text) = update
                .get("content")
                .and_then(content_block_display_text)
                .filter(|t| !t.is_empty())
            {
                parsed.events.push(ContentDelta {
                    item_id: None,
                    message_id: self::text_field(update, "messageId"),
                    text,
                    raw_payload: raw(),
                });
            }
        }
        "agent_thought_chunk" => {
            let content = update.get("content").unwrap_or(&Value::Null);
            if content.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(text) = content
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    parsed.events.push(ThoughtDelta {
                        text: text.to_owned(),
                        raw_payload: raw(),
                    });
                }
            }
        }
        "compaction_update" => {
            let summary_blocks = non_null(update.get("summary")).and_then(Value::as_array);
            let summary = summary_blocks
                .into_iter()
                .flatten()
                .filter_map(content_block_display_text)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            let status = match text("status") {
                Some("completed") => "completed",
                Some("failed" | "cancelled") => "failed",
                _ => "in_progress",
            };
            let mut input = json!({
                "toolCallId": format!("acp-compaction:{}", text("compactionId").unwrap_or("")),
                "title": "Compact context",
                "kind": "think",
                "status": status,
            });
            if update.get("summary").is_some() {
                input["rawOutput"] = if summary.is_empty() {
                    Value::Null
                } else {
                    json!(summary)
                };
            }
            if let Some(meta) = update.get("_meta") {
                input["_meta"] = meta.clone();
            }
            if let Some(mut tool_call) = make_tool_call_state(&input, None) {
                // Summary and error are independent patches; null clears only its own field.
                if let Some(error) = update.get("error") {
                    tool_call
                        .data
                        .insert("compactionError".to_owned(), error.clone());
                }
                parsed.events.push(ToolCallUpdated {
                    tool_call,
                    raw_payload: raw(),
                });
            }
        }
        "compaction_summary_chunk" => {
            let mut input = json!({
                "toolCallId": format!("acp-compaction:{}", text("compactionId").unwrap_or("")),
                "title": "Compact context",
                "kind": "think",
                "status": "in_progress",
            });
            if let Some(text) = update.get("content").and_then(content_block_display_text) {
                input["rawOutput"] = json!(text);
            }
            if let Some(meta) = update.get("_meta") {
                input["_meta"] = meta.clone();
            }
            if let Some(tool_call) = make_tool_call_state(&input, None) {
                parsed.events.push(ToolCallUpdated {
                    tool_call,
                    raw_payload: raw(),
                });
            }
        }
        "usage_update" => {
            let mut usage =
                json!({ "usedTokens": update.get("used").cloned().unwrap_or(json!(0)) });
            if update
                .get("size")
                .and_then(Value::as_f64)
                .is_some_and(|size| size > 0.0)
            {
                usage["maxTokens"] = update["size"].clone();
            }
            if let Some(cost) = non_null(update.get("cost")) {
                let currency = take_chars(
                    cost.get("currency")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim(),
                    32,
                );
                if !currency.is_empty() {
                    usage["cost"] = json!({ "amount": cost.get("amount").cloned().unwrap_or(Value::Null), "currency": currency });
                }
            }
            parsed.events.push(UsageUpdated {
                usage,
                raw_payload: raw(),
            });
        }
        "session_info_update" => {
            let mut metadata = Map::new();
            for (key, maximum) in [("title", 1_024), ("updatedAt", 128)] {
                match update.get(key) {
                    Some(Value::Null) => {
                        metadata.insert(key.to_owned(), Value::Null);
                    }
                    Some(Value::String(value)) => {
                        let bounded = take_chars(value.trim(), maximum);
                        if !bounded.is_empty() {
                            metadata.insert(key.to_owned(), json!(bounded));
                        }
                    }
                    _ => {}
                }
            }
            parsed.events.push(SessionInfoUpdated {
                metadata: Value::Object(metadata),
                raw_payload: raw(),
            });
        }
        "notice" => {
            let title = take_chars(text("title").unwrap_or("").trim(), 1_024);
            if !title.is_empty() {
                let severity = bounded_metadata(update.get("severity"), 64);
                parsed.events.push(NoticeReceived {
                    severity: if severity.is_empty() {
                        "info".to_owned()
                    } else {
                        severity
                    },
                    title,
                    description: text("description")
                        .map(|d| take_chars(d.trim(), 4_096))
                        .filter(|d| !d.is_empty()),
                    raw_payload: raw(),
                });
            }
        }
        "_t3_unknown" => {
            let update_type = bounded_metadata(update.get("originalSessionUpdate"), 128);
            parsed.events.push(UnknownUpdate {
                update_type: if update_type.is_empty() {
                    "unknown".to_owned()
                } else {
                    update_type
                },
                raw_payload: raw(),
            });
        }
        _ => {}
    }
    parsed
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Follows a mode-only update: unknown or blank mode IDs leave the state alone.
pub fn update_mode_state(state: &AcpSessionModeState, next_mode_id: &str) -> AcpSessionModeState {
    let normalized = next_mode_id.trim();
    if normalized.is_empty()
        || !state
            .available_modes
            .iter()
            .any(|mode| mode.id == normalized)
    {
        return state.clone();
    }
    AcpSessionModeState {
        current_mode_id: normalized.to_owned(),
        available_modes: state.available_modes.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(update: Value) -> Value {
        json!({ "sessionId": "s", "update": update })
    }

    #[test]
    fn mode_state_from_modes_and_config() {
        let from_modes = parse_session_mode_state(&json!({
            "modes": { "currentModeId": " code ", "availableModes": [
                { "id": "code", "name": "Code", "description": "  " }, { "id": "", "name": "x" },
            ]},
        }))
        .unwrap();
        assert_eq!(from_modes.current_mode_id, "code");
        assert_eq!(
            from_modes.available_modes,
            vec![AcpSessionMode {
                id: "code".into(),
                name: "Code".into(),
                description: None
            }]
        );
        let from_config = parse_session_mode_state(&json!({
            "configOptions": [{ "id": "mode", "category": "mode", "type": "select", "currentValue": "ask", "options": [
                { "groupId": "g", "name": "G", "options": [{ "value": "ask", "name": "Ask" }] },
                { "value": "code", "name": "Code" },
            ]}],
        }))
        .unwrap();
        assert_eq!(from_config.current_mode_id, "ask");
        assert_eq!(from_config.available_modes.len(), 2);
        assert!(parse_session_mode_state(&json!({})).is_none());
    }

    #[test]
    fn config_option_lookup() {
        let options = json!([
            { "id": " model ", "category": "model", "type": "select", "currentValue": "a", "options": [{ "value": "a", "name": "A" }] },
            { "id": "fast", "type": "boolean", "currentValue": true },
        ]);
        assert_eq!(
            extract_model_config_id(&json!({ "configOptions": options })).as_deref(),
            Some("model")
        );
        let model = find_session_config_option(Some(&options), "model").unwrap();
        assert_eq!(collect_session_config_option_values(model), vec!["a"]);
        assert!(collect_session_config_option_values(&options[1]).is_empty());
        assert!(find_session_config_option(Some(&options), " ").is_none());
    }

    #[test]
    fn tool_call_parse_and_merge() {
        let parsed = parse_session_update_event(&notification(json!({
            "sessionUpdate": "tool_call", "toolCallId": " t1 ", "title": "Run `ls -la`", "kind": "execute",
            "rawInput": {}, "locations": [{ "path": "src/a.rs", "line": 3 }],
        })));
        let AcpParsedSessionEvent::ToolCallUpdated { tool_call, .. } = &parsed.events[0] else {
            panic!()
        };
        assert_eq!(tool_call.tool_call_id, "t1");
        assert_eq!(tool_call.status, Some(AcpToolCallStatus::Pending));
        assert_eq!(tool_call.command.as_deref(), Some("ls -la"));
        assert_eq!(tool_call.title.as_deref(), Some("Ran command"));
        assert_eq!(tool_call.detail.as_deref(), Some("ls -la"));
        assert_eq!(
            tool_call.data["locations"],
            json!([{ "path": "src/a.rs", "line": 3 }])
        );
        assert_eq!(
            tool_call.changed_paths,
            Some(AcpChangedPaths::Known(vec!["src/a.rs".into()]))
        );

        let update = make_tool_call_state(
            &json!({ "toolCallId": "t1", "status": "completed", "title": null }),
            None,
        )
        .unwrap();
        let merged = merge_tool_call_state(Some(tool_call), &update);
        assert_eq!(merged.status, Some(AcpToolCallStatus::Completed));
        assert_eq!(merged.title, None, "a null title clears it");
        assert_eq!(merged.kind.as_deref(), Some("execute"));
        assert_eq!(merged.command.as_deref(), Some("ls -la"));
        assert!(merged.data.get("title").is_none());
        assert!(make_tool_call_state(&json!({ "toolCallId": "  " }), None).is_none());
    }

    #[test]
    fn cumulative_output_is_bounded() {
        let long = "x".repeat(TOOL_CALL_CONTENT_MAX_CHARS + 500);
        let state = make_tool_call_state(
            &json!({
                "toolCallId": "t", "kind": "execute",
                "content": [{ "type": "content", "content": { "type": "text", "text": long } }],
                "rawOutput": { "stdout": long, "exitCode": 0 },
            }),
            None,
        )
        .unwrap();
        let text = state.data["content"][0]["content"]["text"]
            .as_str()
            .unwrap();
        assert!(text.starts_with(TOOL_CALL_CONTENT_TRUNCATION_MARKER));
        assert_eq!(
            text.chars().count(),
            TOOL_CALL_CONTENT_MAX_CHARS + TOOL_CALL_CONTENT_TRUNCATION_MARKER.len()
        );
        assert!(state.data["rawOutput"]["stdout"]
            .as_str()
            .unwrap()
            .starts_with(TOOL_CALL_CONTENT_TRUNCATION_MARKER));
        assert_eq!(state.data["rawOutput"]["exitCode"], 0);
        // Bounding an already bounded text is a no-op.
        assert_eq!(bound_tool_call_output_text(text), text);
    }

    #[test]
    fn tail_is_distributed_across_entries() {
        let entry =
            |text: &str| json!({ "type": "content", "content": { "type": "text", "text": text } });
        let first = "a".repeat(6_000);
        let second = "b".repeat(6_000);
        let content = [
            entry(&first),
            json!({ "type": "terminal", "terminalId": "x" }),
            entry(&second),
        ];
        let (text, bounded) = extract_text_content(Some(&Value::Array(content.to_vec())));
        assert!(text
            .unwrap()
            .starts_with(TOOL_CALL_CONTENT_TRUNCATION_MARKER));
        let bounded = bounded.unwrap();
        assert_eq!(bounded.len(), 3);
        let head = bounded[0]["content"]["text"].as_str().unwrap();
        assert_eq!(
            head,
            format!("{TOOL_CALL_CONTENT_TRUNCATION_MARKER}{}", "a".repeat(1_999))
        );
        assert_eq!(bounded[2]["content"]["text"].as_str().unwrap(), second);
    }

    #[test]
    fn emission_coalesces_output_growth() {
        let state = |output: &str, status: &str| {
            make_tool_call_state(
                &json!({ "toolCallId": "t", "kind": "execute", "title": "Run", "status": status, "rawOutput": { "stdout": output } }),
                None,
            )
            .unwrap()
        };
        let first = state("a", "in_progress");
        assert!(decide_tool_call_update_emission(None, &first, None, 0).emit);
        let same = decide_tool_call_update_emission(Some(&first), &first, Some(1), 0);
        assert_eq!(
            same,
            ToolCallEmitDecision {
                emit: false,
                skipped_since_emit: 0
            }
        );
        let small = state("ab", "in_progress");
        let skipped = decide_tool_call_update_emission(Some(&first), &small, Some(1), 0);
        assert_eq!(
            skipped,
            ToolCallEmitDecision {
                emit: false,
                skipped_since_emit: 1
            }
        );
        assert!(decide_tool_call_update_emission(Some(&first), &small, Some(1), 9).emit);
        let big = state(&"a".repeat(300), "in_progress");
        assert!(decide_tool_call_update_emission(Some(&first), &big, Some(1), 0).emit);
        let done = state("a", "completed");
        assert!(decide_tool_call_update_emission(Some(&first), &done, Some(1), 0).emit);
    }

    #[test]
    fn permission_request_keeps_command_edges() {
        let request = parse_permission_request(&json!({
            "sessionId": "s",
            "toolCall": { "toolCallId": "t", "kind": "execute", "rawInput": { "command": "rm -rf x\r" } },
            "options": [],
        }));
        assert_eq!(request.kind, "execute");
        assert_eq!(request.detail.as_deref(), Some("rm -rf x\r"));
        assert_eq!(
            request.tool_call.unwrap().command.as_deref(),
            Some("rm -rf x")
        );
        let bare = parse_permission_request(
            &json!({ "sessionId": "s", "toolCall": { "toolCallId": "t" } }),
        );
        assert_eq!(bare.kind, "unknown");
        assert_eq!(bare.detail.as_deref(), Some("Session s"));
    }

    #[test]
    fn parses_plans_modes_usage_and_notices() {
        let plan = parse_session_update_event(&notification(json!({
            "sessionUpdate": "plan", "entries": [{ "content": " a ", "status": "in_progress" }, { "content": "", "status": "x" }],
        })));
        let AcpParsedSessionEvent::PlanUpdated { payload, .. } = &plan.events[0] else {
            panic!()
        };
        assert_eq!(payload.native_plan_id, "legacy");
        assert_eq!(
            payload.kind,
            AcpPlanUpdateKind::Items {
                plan: vec![
                    AcpPlanStep {
                        step: "a".into(),
                        status: "inProgress"
                    },
                    AcpPlanStep {
                        step: "Step 2".into(),
                        status: "pending"
                    },
                ]
            }
        );
        let markdown = parse_session_update_event(&notification(json!({
            "sessionUpdate": "plan_update", "plan": { "planId": "p", "type": "markdown", "content": "# hi" },
        })));
        assert!(
            matches!(&markdown.events[0], AcpParsedSessionEvent::PlanUpdated { payload, .. } if payload.kind == AcpPlanUpdateKind::Markdown { markdown: "# hi".into() })
        );
        let empty_mode = parse_session_update_event(&notification(
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "" }),
        ));
        assert_eq!(empty_mode.mode_id.as_deref(), Some(""));
        assert!(empty_mode.events.is_empty());
        let blank_mode = parse_session_update_event(&notification(
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "  " }),
        ));
        assert_eq!(blank_mode.mode_id, None);
        let usage = parse_session_update_event(&notification(json!({
            "sessionUpdate": "usage_update", "used": 10, "size": 0, "cost": { "amount": 1.5, "currency": " USD " },
        })));
        assert!(
            matches!(&usage.events[0], AcpParsedSessionEvent::UsageUpdated { usage, .. } if *usage == json!({ "usedTokens": 10, "cost": { "amount": 1.5, "currency": "USD" } }))
        );
        let info = parse_session_update_event(&notification(
            json!({ "sessionUpdate": "session_info_update", "title": null, "updatedAt": " now " }),
        ));
        assert!(
            matches!(&info.events[0], AcpParsedSessionEvent::SessionInfoUpdated { metadata, .. } if *metadata == json!({ "title": null, "updatedAt": "now" }))
        );
        let notice = parse_session_update_event(&notification(
            json!({ "sessionUpdate": "notice", "severity": "", "title": " T " }),
        ));
        assert!(
            matches!(&notice.events[0], AcpParsedSessionEvent::NoticeReceived { severity, title, .. } if severity == "info" && title == "T")
        );
        let compaction = parse_session_update_event(&notification(json!({
            "sessionUpdate": "compaction_update", "compactionId": "c", "status": "cancelled", "summary": [{ "type": "text", "text": "done" }], "error": null,
        })));
        let AcpParsedSessionEvent::ToolCallUpdated { tool_call, .. } = &compaction.events[0] else {
            panic!()
        };
        assert_eq!(tool_call.tool_call_id, "acp-compaction:c");
        assert_eq!(tool_call.status, Some(AcpToolCallStatus::Failed));
        assert_eq!(tool_call.data["rawOutput"], "done");
        assert_eq!(tool_call.data["compactionError"], Value::Null);
    }

    #[test]
    fn content_display_text() {
        assert_eq!(
            content_block_display_text(
                &json!({ "type": "image", "mimeType": "image/png", "uri": "data:xx" })
            )
            .unwrap(),
            "[ACP image (image/png)]"
        );
        assert_eq!(
            content_block_display_text(&json!({ "type": "resource_link", "name": "n", "description": "d", "uri": "file:///a" })).unwrap(),
            "n: d\nfile:///a"
        );
        assert_eq!(
            content_block_display_text(
                &json!({ "type": "resource", "resource": { "uri": "u", "blob": "x" } })
            )
            .unwrap(),
            "[ACP binary resource: u]"
        );
    }

    #[test]
    fn replay_activity() {
        let replay = json!({ "sessionId": "s", "_meta": { "isReplay": true }, "update": { "sessionUpdate": "user_message_chunk" } });
        assert!(session_update_is_replay(&replay));
        assert!(session_update_counts_as_load_replay_activity(
            &replay,
            Some("s")
        ));
        assert!(!session_update_counts_as_load_replay_activity(
            &replay,
            Some("other")
        ));
        let empty = notification(
            json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "" } }),
        );
        assert!(!session_update_counts_as_load_replay_activity(&empty, None));
        let synthetic = synthetic_load_session_response_from_initialize(
            &json!({ "_meta": { "modeState": { "currentModeId": "a", "availableModes": [] } } }),
        );
        assert!(is_synthetic_replay_idle_response(&synthetic));
        assert_eq!(synthetic["modes"]["currentModeId"], "a");
    }

    #[test]
    fn terminal_output_handles_split_utf8_and_exit() {
        let bytes = "héllo".as_bytes();
        let engine = base64::engine::general_purpose::STANDARD;
        let first = apply_agent_terminal_update(
            None,
            &json!({ "sessionUpdate": "terminal_output_chunk", "data": engine.encode(&bytes[..2]) }),
        );
        assert_eq!(first.output, "h");
        assert_eq!(first.pending_output_bytes, vec![0xc3]);
        let second = apply_agent_terminal_update(
            Some(&first),
            &json!({ "sessionUpdate": "terminal_output_chunk", "data": engine.encode(&bytes[2..]) }),
        );
        assert_eq!(second.output, "héllo");
        let invalid = apply_agent_terminal_update(
            Some(&second),
            &json!({ "sessionUpdate": "terminal_output_chunk", "data": "@@@@" }),
        );
        assert_eq!(invalid, second);
        let updated = apply_agent_terminal_update(
            Some(&second),
            &json!({ "sessionUpdate": "terminal_update", "command": "ls", "cwd": null, "exitStatus": { "exitCode": 0 } }),
        );
        assert_eq!(updated.command.as_deref(), Some("ls"));
        assert_eq!(updated.exit_status, Some(json!({ "exitCode": 0 })));
        let replaced = apply_agent_terminal_update(
            Some(&updated),
            &json!({ "sessionUpdate": "terminal_update", "output": null }),
        );
        assert_eq!(replaced.output, "");
    }

    #[test]
    fn terminal_output_is_trimmed() {
        let mut output = String::new();
        append_terminal_output(
            &mut output,
            &"é".repeat(MAX_ACP_TERMINAL_OUTPUT_BYTES / 2 + 10),
        );
        assert!(output.len() <= MAX_ACP_TERMINAL_OUTPUT_BYTES - ACP_TERMINAL_OUTPUT_TRIM_BYTES + 2);
        assert!(output.chars().count() >= MAX_AGENT_TERMINAL_OUTPUT_CHARS);
    }

    #[test]
    fn mode_updates_only_follow_known_modes() {
        let state = AcpSessionModeState {
            current_mode_id: "a".into(),
            available_modes: vec![AcpSessionMode {
                id: "b".into(),
                name: "B".into(),
                description: None,
            }],
        };
        assert_eq!(update_mode_state(&state, " b ").current_mode_id, "b");
        assert_eq!(update_mode_state(&state, "zzz").current_mode_id, "a");
    }
}
