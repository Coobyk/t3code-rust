//! Pi's session tree as `get_entries` reports it.
//!
//! The listing contains abandoned branches in append order, so the active
//! conversation is found by following `parentId` from the leaf.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use super::rpc::{field, string};
use crate::runtime::clock::parse_iso_millis;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionEntry {
    pub parent_id: Option<String>,
    pub is_user_message: bool,
    pub is_label: bool,
    /// Pi's `timestamp` as epoch milliseconds; `None` when missing or unparsable.
    pub timestamp: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListing {
    pub entries: HashMap<String, SessionEntry>,
    pub leaf_id: Option<String>,
}

/// Rejects the whole listing on a malformed or duplicate entry: a partial tree proves nothing.
pub fn session_listing(data: &Value) -> Option<SessionListing> {
    let leaf_id = match field(data, "leafId")? {
        Value::Null => None,
        Value::String(id) => Some(id.clone()),
        _ => return None,
    };
    let mut entries = HashMap::new();
    for raw in field(data, "entries")?.as_array()? {
        let id = string(raw, "id")?;
        let parent_id = match field(raw, "parentId")? {
            Value::Null => None,
            Value::String(parent) => Some(parent.clone()),
            _ => return None,
        };
        let entry = SessionEntry {
            parent_id,
            is_user_message: string(raw, "type") == Some("message")
                && field(raw, "message").and_then(|m| string(m, "role")) == Some("user"),
            is_label: string(raw, "type") == Some("label"),
            timestamp: string(raw, "timestamp").and_then(parse_iso_millis),
        };
        if entries.insert(id.to_owned(), entry).is_some() {
            return None;
        }
    }
    Some(SessionListing { entries, leaf_id })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchWalk {
    pub entry_count: usize,
    /// User-message entries from the leaf back towards the root.
    pub user_entry_ids: Vec<String>,
    pub reached_stop: bool,
}

/// Walks from `leaf_id` towards the root until `stop_at`. `None` on a cycle.
pub fn walk_branch(
    entries: &HashMap<String, SessionEntry>,
    leaf_id: Option<&str>,
    stop_at: Option<&str>,
) -> Option<BranchWalk> {
    let mut visited = HashSet::new();
    let mut user_entry_ids = Vec::new();
    let mut current = leaf_id;
    while let Some(id) = current {
        if Some(id) == stop_at {
            break;
        }
        let Some(entry) = entries.get(id) else { break };
        if !visited.insert(id) {
            return None;
        }
        if entry.is_user_message {
            user_entry_ids.push(id.to_owned());
        }
        current = entry.parent_id.as_deref();
    }
    Some(BranchWalk {
        entry_count: visited.len(),
        user_entry_ids,
        reached_stop: current == stop_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn listing() -> SessionListing {
        session_listing(&json!({
            "leafId": "c",
            "entries": [
                {"id": "a", "parentId": null, "type": "message", "message": {"role": "user"}, "timestamp": "2026-01-01T00:00:00Z"},
                {"id": "b", "parentId": "a", "type": "message", "message": {"role": "assistant"}},
                {"id": "x", "parentId": "a", "type": "message", "message": {"role": "user"}},
                {"id": "c", "parentId": "b", "type": "message", "message": {"role": "user"}}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn walks_the_active_branch_only() {
        let listing = listing();
        let walk = walk_branch(&listing.entries, listing.leaf_id.as_deref(), None).unwrap();
        assert_eq!(walk.user_entry_ids, vec!["c", "a"]);
        assert_eq!(walk.entry_count, 3);
        assert!(walk.reached_stop);
        let since = walk_branch(&listing.entries, Some("c"), Some("a")).unwrap();
        assert_eq!(since.user_entry_ids, vec!["c"]);
        assert!(since.reached_stop);
        // The stop entry is on an abandoned branch, so the walk runs off the root.
        assert!(
            !walk_branch(&listing.entries, Some("c"), Some("x"))
                .unwrap()
                .reached_stop
        );
    }

    #[test]
    fn rejects_duplicates_malformed_entries_and_cycles() {
        assert!(session_listing(&json!({"leafId": null, "entries": [{"id": "a", "parentId": null}, {"id": "a", "parentId": null}]})).is_none());
        assert!(session_listing(&json!({"leafId": 3, "entries": []})).is_none());
        assert!(session_listing(&json!({"leafId": null, "entries": [{"id": "a"}]})).is_none());
        let cyclic = session_listing(&json!({"leafId": "a", "entries": [{"id": "a", "parentId": "b"}, {"id": "b", "parentId": "a"}]})).unwrap();
        assert!(walk_branch(&cyclic.entries, Some("a"), None).is_none());
    }
}
