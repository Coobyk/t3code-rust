//! The conversation as rows to draw, derived from a thread's visible turn items.

use serde_json::Value;

use crate::requests::pending::escape_undrawn;
use crate::sync::projection::ThreadProjection;
use crate::sync::row::{self, Row};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    User,
    Assistant,
    Reasoning,
    Plan,
    Command,
    FileChange,
    Tool,
    Subagent,
    Checkpoint,
    Notice,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub kind: EntryKind,
    /// One line: who spoke, or what ran.
    pub title: String,
    pub body: String,
    /// Still streaming or running.
    pub active: bool,
    /// Came from the thread this one was forked from.
    pub inherited: bool,
}

/// The longest body drawn inline; the rest stays behind "Show more".
pub const MAX_INLINE_BODY_CHARS: usize = 4_000;

fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_INLINE_BODY_CHARS) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_owned(),
    }
}

fn text_of<'a>(item: &'a Row, key: &str) -> &'a str {
    row::str_field(item, key).unwrap_or("")
}

fn entry(item: &Row) -> Option<(EntryKind, String, String)> {
    let title = |fallback: &str| {
        row::str_field(item, "title")
            .filter(|t| !t.is_empty())
            .unwrap_or(fallback)
            .to_owned()
    };
    Some(match row::str_field(item, "type")? {
        "user_message" => (EntryKind::User, "You".into(), text_of(item, "text").into()),
        "assistant_message" => (
            EntryKind::Assistant,
            "Assistant".into(),
            text_of(item, "text").into(),
        ),
        "reasoning" => (
            EntryKind::Reasoning,
            "Thinking".into(),
            text_of(item, "text").into(),
        ),
        "proposed_plan" => (
            EntryKind::Plan,
            title("Proposed plan"),
            text_of(item, "markdown").into(),
        ),
        "todo_list" => {
            let steps = row::rows(item.get("steps"));
            let body = steps
                .iter()
                .map(|step| {
                    let mark = match row::str_field(step, "status") {
                        Some("completed") => "✓",
                        Some("in_progress" | "inProgress") => "▸",
                        _ => "○",
                    };
                    format!(
                        "{mark} {}",
                        row::str_field(step, "step")
                            .or(row::str_field(step, "text"))
                            .unwrap_or("")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            (EntryKind::Plan, title("Tasks"), body)
        }
        "command_execution" => {
            let mut body = text_of(item, "output").to_owned();
            if let Some(code) = item
                .get("exitCode")
                .and_then(Value::as_i64)
                .filter(|code| *code != 0)
            {
                body = format!("{body}\nexit {code}").trim_start().to_owned();
            }
            // Commands are shown as the provider sent them, with nothing hidden.
            (
                EntryKind::Command,
                escape_undrawn(text_of(item, "input")),
                body,
            )
        }
        "file_change" => {
            let counts = match (
                row::u64_field(item, "additions"),
                row::u64_field(item, "deletions"),
            ) {
                (None, None) => String::new(),
                (added, removed) => format!("+{} −{}", added.unwrap_or(0), removed.unwrap_or(0)),
            };
            (
                EntryKind::FileChange,
                text_of(item, "fileName").into(),
                counts,
            )
        }
        "file_search" => (
            EntryKind::Tool,
            title("Search files"),
            text_of(item, "pattern").into(),
        ),
        "web_search" => {
            let patterns: Vec<&str> = item
                .get("patterns")
                .and_then(Value::as_array)
                .map(|p| p.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            (
                EntryKind::Tool,
                title("Search the web"),
                patterns.join(", "),
            )
        }
        "dynamic_tool" => (
            EntryKind::Tool,
            title(text_of(item, "toolName")),
            String::new(),
        ),
        "subagent" => {
            let body = row::str_field(item, "result")
                .or(row::str_field(item, "progress"))
                .unwrap_or(text_of(item, "prompt"));
            (EntryKind::Subagent, title("Subagent"), body.into())
        }
        "checkpoint" => {
            let files = item
                .get("files")
                .and_then(Value::as_array)
                .map_or(0, Vec::len) as u64;
            let total = item
                .get("filesTotal")
                .and_then(|total| total.get("count"))
                .and_then(Value::as_u64)
                .unwrap_or(files);
            let body = match total {
                0 => "No file changes".to_owned(),
                1 => "1 file changed".to_owned(),
                count => format!("{count} files changed"),
            };
            (EntryKind::Checkpoint, "Checkpoint".into(), body)
        }
        "compaction" => (
            EntryKind::Notice,
            "Context compacted".into(),
            text_of(item, "summary").into(),
        ),
        "system_notice" => (
            EntryKind::Notice,
            title("Notice"),
            text_of(item, "message").into(),
        ),
        "run_interrupt_request" => (EntryKind::Notice, "Stop requested".into(), String::new()),
        "run_interrupt_result" => (EntryKind::Notice, "Stopped".into(), String::new()),
        "error" => {
            let message = item
                .get("failure")
                .and_then(|failure| failure.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("The provider reported an error.");
            (EntryKind::Error, "Error".into(), message.into())
        }
        // Requests are drawn as cards above the composer while pending.
        "approval_request" | "user_input_request" => return None,
        _ => return None,
    })
}

pub fn entries(projection: &ThreadProjection) -> Vec<Entry> {
    projection
        .visible_turn_items
        .iter()
        .filter_map(|visible| {
            let item = visible.get("item")?.as_object()?;
            let (kind, title, body) = entry(item)?;
            Some(Entry {
                id: row::id(item).to_owned(),
                kind,
                title,
                body: clip(&body),
                active: row::bool_field(item, "streaming")
                    || row::str_field(item, "status") == Some("running"),
                inherited: row::str_field(visible, "visibility") != Some("local"),
            })
        })
        .collect()
}
