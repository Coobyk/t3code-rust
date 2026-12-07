//! How a tool call is summarized for display, and how successive updates of
//! one call are merged. Mirrors the shared tool-activity rules so every
//! provider describes the same action the same way.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

fn trimmed(value: Option<&Value>) -> Option<&str> {
    value?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn record(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value?.as_object()
}

fn has_keys(value: Option<&Map<String, Value>>) -> bool {
    value.is_some_and(|record| !record.is_empty())
}

fn normalize_command_value(value: Option<&Value>) -> Option<String> {
    if let Some(direct) = trimmed(value) {
        return Some(direct.to_owned());
    }
    let parts: Vec<&str> = value?
        .as_array()?
        .iter()
        .filter_map(|entry| trimmed(Some(entry)))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

static TRAILING_EXIT_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)^(.*?)(?:\s*<exited with exit code \d+>)\s*$").expect("valid pattern")
});
static BACKTICK_COMMAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`([^`]+)`").expect("valid pattern"));
static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid pattern"));
static TRAILING_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+(?:complete|completed|started)\s*$").expect("valid pattern")
});

fn strip_trailing_exit_code(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let output = TRAILING_EXIT_CODE
        .captures(trimmed)
        .and_then(|captures| captures.get(1))
        .map_or(trimmed, |output| output.as_str().trim());
    if output.is_empty() {
        None
    } else {
        Some(output.to_owned())
    }
}

pub fn extract_command_from_title(title: Option<&str>) -> Option<String> {
    let command = BACKTICK_COMMAND.captures(title?)?.get(1)?.as_str().trim();
    if command.is_empty() {
        None
    } else {
        Some(command.to_owned())
    }
}

fn extract_tool_command(data: Option<&Map<String, Value>>, title: Option<&str>) -> Option<String> {
    let item = record(data.and_then(|data| data.get("item")));
    let item_input = record(item.and_then(|item| item.get("input")));
    let item_result = record(item.and_then(|item| item.get("result")));
    let raw_input = record(data.and_then(|data| data.get("rawInput")));
    let candidates = [
        item.and_then(|item| item.get("command")),
        item_input.and_then(|input| input.get("command")),
        item_result.and_then(|result| result.get("command")),
        data.and_then(|data| data.get("command")),
        raw_input.and_then(|input| input.get("command")),
    ];
    if let Some(direct) = candidates.into_iter().find_map(normalize_command_value) {
        return Some(direct);
    }
    let executable = trimmed(raw_input.and_then(|input| input.get("executable")));
    let args = normalize_command_value(raw_input.and_then(|input| input.get("args")));
    match (executable, args) {
        (Some(executable), Some(args)) => Some(format!("{executable} {args}")),
        (Some(executable), None) => Some(executable.to_owned()),
        _ => extract_command_from_title(title),
    }
}

const PATH_KEYS: [&str; 8] = [
    "path",
    "filePath",
    "file_path",
    "relativePath",
    "filename",
    "fileName",
    "newPath",
    "oldPath",
];
const NESTED_KEYS: [&str; 7] = [
    "locations",
    "item",
    "input",
    "result",
    "rawInput",
    "data",
    "changes",
];
const MAX_COLLECTED_PATHS: usize = 8;

fn collect_paths(value: &Value, paths: &mut Vec<String>, depth: usize) {
    if depth > 4 || paths.len() >= MAX_COLLECTED_PATHS {
        return;
    }
    match value {
        Value::Array(entries) => {
            for entry in entries {
                collect_paths(entry, paths, depth + 1);
                if paths.len() >= MAX_COLLECTED_PATHS {
                    return;
                }
            }
        }
        Value::Object(record) => {
            for key in PATH_KEYS {
                let Some(candidate) = record.get(key).and_then(Value::as_str) else {
                    continue;
                };
                if candidate.trim().is_empty() || paths.iter().any(|path| path == candidate) {
                    continue;
                }
                paths.push(candidate.to_owned());
                if paths.len() >= MAX_COLLECTED_PATHS {
                    return;
                }
            }
            for key in NESTED_KEYS {
                if let Some(nested) = record.get(key) {
                    collect_paths(nested, paths, depth + 1);
                    if paths.len() >= MAX_COLLECTED_PATHS {
                        return;
                    }
                }
            }
        }
        _ => {}
    }
}

/// Up to eight distinct file paths a tool payload names.
pub fn collect_tool_file_paths(data: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    collect_paths(data, &mut paths, 0);
    paths
}

/// A null field clears it (ACP v2) and a nonempty rawInput replaces the
/// previous one. An empty rawInput keeps the previous one; later ACP updates
/// often resend an empty object.
pub fn merge_tool_activity_data(
    previous: Option<&Map<String, Value>>,
    next: &Map<String, Value>,
) -> Map<String, Value> {
    let mut merged = previous.cloned().unwrap_or_default();
    for (key, value) in next {
        merged.insert(key.clone(), value.clone());
    }
    merged.retain(|_, value| !value.is_null());
    let Some(previous) = previous else {
        return merged;
    };
    if next.get("rawInput").is_some_and(Value::is_null) {
        return merged;
    }
    let previous_input = record(previous.get("rawInput"));
    let next_input = record(next.get("rawInput"));
    let raw_input = if has_keys(next_input) {
        next_input
    } else {
        previous_input.or(next_input)
    };
    if has_keys(raw_input) {
        merged.insert(
            "rawInput".to_owned(),
            Value::Object(raw_input.cloned().unwrap_or_default()),
        );
    } else {
        merged.remove("rawInput");
    }
    merged
}

fn normalize_equivalent(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let collapsed = WHITESPACE.replace_all(trimmed, " ");
    Some(
        TRAILING_STATUS
            .replace(&collapsed, "")
            .trim()
            .to_lowercase(),
    )
}

fn is_equivalent(left: Option<&str>, right: Option<&str>) -> bool {
    let left = normalize_equivalent(left);
    left.is_some() && left == normalize_equivalent(right)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolActivityAction {
    Command,
    Read,
    FileChange,
    Search,
    Other,
}

fn tool_name_token(value: Option<&str>) -> Option<String> {
    let name = value?.trim();
    if name.is_empty() || name.contains("__") || name.contains('.') || name.contains('/') {
        return None;
    }
    Some(
        name.chars()
            .filter(|c| !(*c == '_' || *c == '-' || c.is_whitespace()))
            .collect::<String>()
            .to_lowercase(),
    )
}

pub fn classify_tool_activity(
    item_type: Option<&str>,
    data: Option<&Map<String, Value>>,
) -> ToolActivityAction {
    use ToolActivityAction::*;
    match item_type {
        Some("command_execution") => return Command,
        Some("image_view") => return Read,
        Some("file_change") => return FileChange,
        Some("web_search") => return Search,
        _ => {}
    }
    let kind = trimmed(data.and_then(|data| data.get("kind"))).map(str::to_lowercase);
    let tool_name = tool_name_token(trimmed(data.and_then(|data| data.get("toolName"))).or_else(
        || {
            trimmed(
                record(data.and_then(|data| data.get("item"))).and_then(|item| item.get("tool")),
            )
        },
    ));
    let kind = kind.as_deref();
    let tool_name = tool_name.as_deref();
    if kind == Some("execute") {
        return Command;
    }
    if matches!(kind, Some("edit" | "move" | "delete" | "write")) {
        return FileChange;
    }
    if kind == Some("search") || matches!(tool_name, Some("find" | "grep" | "glob" | "rg" | "ls")) {
        return Search;
    }
    if kind == Some("read") {
        return Read;
    }
    if matches!(tool_name, Some("terminal" | "bash" | "shell")) {
        return Command;
    }
    if matches!(tool_name, Some("read" | "readfile")) {
        return Read;
    }
    Other
}

const SEARCH_QUERY_KEYS: [&str; 6] = ["pattern", "query", "searchTerm", "regex", "grep", "needle"];
const SEARCH_GLOB_KEYS: [&str; 6] = [
    "glob",
    "globPattern",
    "glob_pattern",
    "include",
    "filePattern",
    "file_pattern",
];
const SEARCH_TARGET_KEYS: [&str; 6] = [
    "path",
    "target_directory",
    "targetDirectory",
    "directory",
    "cwd",
    "root",
];

fn first_input_string<'a>(
    record: Option<&'a Map<String, Value>>,
    keys: &[&str],
) -> Option<&'a str> {
    let record = record?;
    keys.iter().find_map(|key| trimmed(record.get(*key)))
}

pub fn format_search_tool_label(data: Option<&Map<String, Value>>) -> Option<String> {
    let input = [
        data.and_then(|data| data.get("rawInput")),
        data.and_then(|data| data.get("input")),
        record(data.and_then(|data| data.get("item"))).and_then(|item| item.get("input")),
    ]
    .into_iter()
    .map(record)
    .find(|record| has_keys(*record))
    .flatten()
    .or(data);
    let query = first_input_string(input, &SEARCH_QUERY_KEYS);
    let glob = first_input_string(input, &SEARCH_GLOB_KEYS);
    let target = first_input_string(input, &SEARCH_TARGET_KEYS).and_then(|target| {
        target
            .split(['\\', '/'])
            .rfind(|part| !part.is_empty() && *part != ".")
    });
    match (query, glob, target) {
        (Some(query), _, Some(target)) => Some(format!("Searched {query} in {target}")),
        (_, Some(glob), Some(target)) => Some(format!("Searched files {glob} in {target}")),
        (_, Some(glob), None) => Some(format!("Searched files {glob}")),
        (Some(query), None, None) => Some(format!("Searched {query}")),
        (None, None, Some(target)) => Some(format!("Searched in {target}")),
        (None, None, None) => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolActivityPresentation {
    pub summary: String,
    pub detail: Option<String>,
}

pub fn derive_tool_activity_presentation(
    item_type: Option<&str>,
    title: Option<&str>,
    detail: Option<&str>,
    data: Option<&Map<String, Value>>,
    fallback_summary: Option<&str>,
) -> ToolActivityPresentation {
    let title = title.map(str::trim).filter(|title| !title.is_empty());
    let detail = strip_trailing_exit_code(detail);
    let fallback = fallback_summary
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("Tool");
    let primary_path = || {
        data.and_then(|data| {
            collect_tool_file_paths(&Value::Object(data.clone()))
                .into_iter()
                .next()
        })
    };
    match classify_tool_activity(item_type, data) {
        ToolActivityAction::Command => ToolActivityPresentation {
            summary: "Ran command".to_owned(),
            detail: extract_tool_command(data, title),
        },
        ToolActivityAction::Read => ToolActivityPresentation {
            summary: match primary_path() {
                Some(path) if !path.trim().is_empty() => format!("Read {}", path.trim()),
                _ => "Read file".to_owned(),
            },
            detail: None,
        },
        ToolActivityAction::FileChange => ToolActivityPresentation {
            summary: "Changed files".to_owned(),
            detail: primary_path(),
        },
        ToolActivityAction::Search => ToolActivityPresentation {
            summary: format_search_tool_label(data).unwrap_or_else(|| "Searched files".to_owned()),
            detail: None,
        },
        ToolActivityAction::Other => {
            let summary = title.unwrap_or(fallback).to_owned();
            let keep_detail = detail.as_deref().is_some_and(|detail| {
                !is_equivalent(Some(detail), title) && !is_equivalent(Some(detail), Some(fallback))
            });
            ToolActivityPresentation {
                summary,
                detail: if keep_detail { detail } else { None },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn data(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn presentations() {
        let command = data(json!({"rawInput": {"command": ["ls", " -la "]}}));
        let shown = derive_tool_activity_presentation(
            Some("command_execution"),
            Some("x"),
            None,
            Some(&command),
            None,
        );
        assert_eq!(
            shown,
            ToolActivityPresentation {
                summary: "Ran command".into(),
                detail: Some("ls -la".into())
            }
        );
        let read = data(json!({"kind": "read", "locations": [{"path": "src/a.rs"}]}));
        assert_eq!(
            derive_tool_activity_presentation(None, None, None, Some(&read), None).summary,
            "Read src/a.rs"
        );
        let search =
            data(json!({"kind": "search", "rawInput": {"pattern": "foo", "path": "/w/src/"}}));
        assert_eq!(
            derive_tool_activity_presentation(None, None, None, Some(&search), None).summary,
            "Searched foo in src"
        );
        let other = derive_tool_activity_presentation(
            None,
            Some("Fetch"),
            Some("fetch  completed"),
            None,
            None,
        );
        assert_eq!(
            other,
            ToolActivityPresentation {
                summary: "Fetch".into(),
                detail: None
            }
        );
        let detailed = derive_tool_activity_presentation(
            None,
            Some("Fetch"),
            Some("ok <exited with exit code 0>"),
            None,
            None,
        );
        assert_eq!(detailed.detail.as_deref(), Some("ok"));
    }

    #[test]
    fn merge_rules() {
        let previous =
            data(json!({"title": "a", "rawInput": {"command": "ls"}, "kind": "execute"}));
        let merged = merge_tool_activity_data(
            Some(&previous),
            &data(json!({"rawInput": {}, "title": null, "status": "x"})),
        );
        assert_eq!(
            Value::Object(merged),
            json!({"rawInput": {"command": "ls"}, "kind": "execute", "status": "x"})
        );
        let cleared = merge_tool_activity_data(Some(&previous), &data(json!({"rawInput": null})));
        assert!(cleared.get("rawInput").is_none());
    }
}
