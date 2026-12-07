//! Runtime terminal types. Their serde form is the upstream wire shape, so they convert to and
//! from the generated `t3rs-contracts` types through [`to_contract`] and [`from_contract`].

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::sequence::WritePhase;

pub const DEFAULT_TERMINAL_ID: &str = "term-1";
pub const DEFAULT_MAX_TERMINAL_BUFFER_BYTES: usize = 512 * 1024;
pub const MAX_TERMINAL_LABEL_LENGTH: usize = 128;

/// Re-encodes a runtime value as its generated contract type (or any type sharing the wire shape).
pub fn to_contract<T: DeserializeOwned>(value: &impl Serialize) -> Result<T, serde_json::Error> {
    serde_json::from_value(serde_json::to_value(value)?)
}

/// Decodes a runtime input from its generated contract type.
pub fn from_contract<T: DeserializeOwned>(value: &impl Serialize) -> Result<T, serde_json::Error> {
    to_contract(value)
}

fn double_option<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalStatus {
    Starting,
    Running,
    Exited,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSnapshot {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub status: TerminalStatus,
    pub pid: Option<u32>,
    pub supports_conditional_writes: bool,
    pub history: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_sequence_state: Option<u8>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub label: String,
    pub updated_at: String,
    pub sequence: u64,
    pub session_generation: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub incremental: bool,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSummary {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub status: TerminalStatus,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub exit_signal: Option<i32>,
    pub has_running_subprocess: bool,
    pub label: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum TerminalEvent {
    Started {
        thread_id: String,
        terminal_id: String,
        sequence: u64,
        snapshot: Box<TerminalSnapshot>,
    },
    Output {
        thread_id: String,
        terminal_id: String,
        sequence: u64,
        data: String,
    },
    Exited {
        thread_id: String,
        terminal_id: String,
        sequence: u64,
        exit_code: Option<i32>,
        exit_signal: Option<i32>,
    },
    Closed {
        thread_id: String,
        terminal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<u64>,
    },
    Error {
        thread_id: String,
        terminal_id: String,
        sequence: u64,
        message: String,
    },
    Cleared {
        thread_id: String,
        terminal_id: String,
        sequence: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pending_control_sequence: Option<String>,
    },
    Restarted {
        thread_id: String,
        terminal_id: String,
        sequence: u64,
        snapshot: Box<TerminalSnapshot>,
    },
    Activity {
        thread_id: String,
        terminal_id: String,
        sequence: u64,
        has_running_subprocess: bool,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cols: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rows: Option<u16>,
    },
}

impl TerminalEvent {
    pub fn thread_id(&self) -> &str {
        match self {
            Self::Started { thread_id, .. }
            | Self::Output { thread_id, .. }
            | Self::Exited { thread_id, .. }
            | Self::Closed { thread_id, .. }
            | Self::Error { thread_id, .. }
            | Self::Cleared { thread_id, .. }
            | Self::Restarted { thread_id, .. }
            | Self::Activity { thread_id, .. } => thread_id,
        }
    }

    pub fn terminal_id(&self) -> &str {
        match self {
            Self::Started { terminal_id, .. }
            | Self::Output { terminal_id, .. }
            | Self::Exited { terminal_id, .. }
            | Self::Closed { terminal_id, .. }
            | Self::Error { terminal_id, .. }
            | Self::Cleared { terminal_id, .. }
            | Self::Restarted { terminal_id, .. }
            | Self::Activity { terminal_id, .. } => terminal_id,
        }
    }

    pub fn sequence(&self) -> Option<u64> {
        match self {
            Self::Closed { sequence, .. } => *sequence,
            Self::Started { sequence, .. }
            | Self::Output { sequence, .. }
            | Self::Exited { sequence, .. }
            | Self::Error { sequence, .. }
            | Self::Cleared { sequence, .. }
            | Self::Restarted { sequence, .. }
            | Self::Activity { sequence, .. } => Some(*sequence),
        }
    }

    /// Whether the event changes what the terminal list shows.
    pub fn changes_metadata(&self) -> bool {
        matches!(
            self,
            Self::Started { .. }
                | Self::Restarted { .. }
                | Self::Exited { .. }
                | Self::Error { .. }
                | Self::Activity { .. }
        )
    }
}

/// What an attached stream receives: a snapshot first, then the terminal's events. A `started`
/// event reaches attached streams as a fresh snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalAttachEvent {
    Snapshot(Box<TerminalSnapshot>),
    Event(TerminalEvent),
}

impl From<TerminalEvent> for TerminalAttachEvent {
    fn from(event: TerminalEvent) -> Self {
        match event {
            TerminalEvent::Started { snapshot, .. } => Self::Snapshot(snapshot),
            other => Self::Event(other),
        }
    }
}

impl Serialize for TerminalAttachEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct SnapshotEvent<'a> {
            r#type: &'static str,
            snapshot: &'a TerminalSnapshot,
        }
        match self {
            Self::Snapshot(snapshot) => SnapshotEvent {
                r#type: "snapshot",
                snapshot,
            }
            .serialize(serializer),
            Self::Event(event) => event.serialize(serializer),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum TerminalMetadataEvent {
    Snapshot {
        terminals: Vec<TerminalSummary>,
        manager_id: String,
    },
    Upsert {
        terminal: TerminalSummary,
    },
    Remove {
        thread_id: String,
        terminal_id: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOpenInput {
    pub thread_id: String,
    pub terminal_id: String,
    pub cwd: String,
    /// `Some(None)` clears the worktree; `None` keeps the session's current one.
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_path: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_on_settle: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalObserveInput {
    pub thread_id: String,
    pub terminal_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_snapshot_sequence_state: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_history_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_generation: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalAttachInput {
    #[serde(flatten)]
    pub observe: TerminalObserveInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_path: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cols: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_on_settle: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart_if_not_running: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalWriteInput {
    pub thread_id: String,
    pub terminal_id: String,
    pub data: String,
    /// Phase of a bracketed paste split across several writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bracketed_paste: Option<WritePhase>,
    /// Phase of a plain write split across several writes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain_write: Option<WritePhase>,
    /// `data` is base64-free binary: each char is one byte (latin-1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<bool>,
    /// The write answers a terminal query; only the reply owner's answers reach the PTY.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<bool>,
    /// Reject the write unless the terminal still runs this process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_pid: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalResizeInput {
    pub thread_id: String,
    pub terminal_id: String,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalClearInput {
    pub thread_id: String,
    pub terminal_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalCloseInput {
    pub thread_id: String,
    /// Omit to close every terminal of the thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_history: Option<bool>,
}

/// Truncates a label to the wire limit, measured in UTF-16 code units like the contract.
pub fn truncate_terminal_label(value: &str) -> String {
    let mut units = 0;
    for (index, ch) in value.char_indices() {
        units += ch.len_utf16();
        if units > MAX_TERMINAL_LABEL_LENGTH {
            return value[..index].to_string();
        }
    }
    value.to_string()
}

fn is_uuid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(group, len)| group.len() == len && group.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The number in `term-N`, `terminal-N` or `term-N-<uuid>` (case-insensitive).
pub fn terminal_number(terminal_id: &str) -> Option<&str> {
    let lower = terminal_id.to_ascii_lowercase();
    let prefix = if lower.starts_with("terminal-") {
        9
    } else if lower.starts_with("term-") {
        5
    } else {
        return None;
    };
    let rest = &terminal_id[prefix..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let suffix = &rest[digits..];
    if suffix.is_empty() || suffix.strip_prefix('-').is_some_and(is_uuid) {
        Some(&rest[..digits])
    } else {
        None
    }
}

/// The default display label of a terminal: "Terminal N" for a numbered id, else the id itself.
pub fn terminal_label(terminal_id: &str) -> String {
    match terminal_number(terminal_id) {
        Some(number) => format!("Terminal {number}"),
        None => terminal_id.to_string(),
    }
}

/// The lowest unused `term-N` id. Append a UUID when metadata is unavailable to avoid reusing
/// unseen host sessions.
pub fn next_terminal_id(existing: &[&str], unique_suffix: Option<&str>) -> String {
    let used: std::collections::HashSet<&str> = existing
        .iter()
        .filter_map(|id| terminal_number(id))
        .collect();
    let mut next = 1u64;
    while used.contains(next.to_string().as_str()) {
        next += 1;
    }
    match unique_suffix {
        Some(suffix) => format!("term-{next}-{suffix}"),
        None => format!("term-{next}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_numbered_terminals() {
        assert_eq!(terminal_label("term-3"), "Terminal 3");
        assert_eq!(terminal_label("Terminal-12"), "Terminal 12");
        assert_eq!(
            terminal_label("term-2-123e4567-e89b-12d3-a456-426614174000"),
            "Terminal 2"
        );
        assert_eq!(terminal_label("term-2-x"), "term-2-x");
        assert_eq!(terminal_label("build"), "build");
        assert_eq!(next_terminal_id(&["term-1", "term-3", "x"], None), "term-2");
        assert_eq!(next_terminal_id(&[], Some("u")), "term-1-u");
    }

    #[test]
    fn events_use_the_wire_shape() {
        let event = TerminalEvent::Activity {
            thread_id: "t".into(),
            terminal_id: "term-1".into(),
            sequence: 4,
            has_running_subprocess: true,
            label: "vim".into(),
            cols: None,
            rows: None,
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            serde_json::json!({
                "type": "activity", "threadId": "t", "terminalId": "term-1",
                "sequence": 4, "hasRunningSubprocess": true, "label": "vim"
            })
        );
        let _: t3rs_contracts::TerminalEvent = to_contract(&event).unwrap();
        let _: t3rs_contracts::TerminalAttachStreamEvent =
            to_contract(&TerminalAttachEvent::from(event)).unwrap();
        let open: TerminalAttachInput = serde_json::from_value(serde_json::json!({
            "threadId": "t", "terminalId": "term-1", "worktreePath": null, "afterSequence": 2
        }))
        .unwrap();
        assert_eq!(open.worktree_path, Some(None));
        assert_eq!(open.observe.after_sequence, Some(2));
    }
}
