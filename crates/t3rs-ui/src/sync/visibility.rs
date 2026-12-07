//! Which turn items belong in the conversation timeline.

use std::collections::{HashMap, HashSet};

use super::row::{self, Row};

/// A run that started received its queued input, even if recovery cancelled it later.
fn is_held_run(run: &Row) -> bool {
    match row::str_field(run, "status") {
        Some("queued") => true,
        Some("cancelled") => row::is_nullish(run, "startedAt"),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hidden {
    RolledBack,
    Held,
}

/// Run and attempt state indexed once, for checking many items.
pub struct VisibilityIndex {
    statuses: HashMap<String, Hidden>,
    superseded_roots: HashSet<(String, String)>,
    interrupt_runs: HashSet<String>,
}

impl VisibilityIndex {
    pub fn new(runs: &[Row], attempts: &[Row], items: &[Row]) -> Self {
        let mut statuses = HashMap::new();
        for run in runs {
            let hidden = if row::str_field(run, "status") == Some("rolled_back") {
                Some(Hidden::RolledBack)
            } else if is_held_run(run) {
                Some(Hidden::Held)
            } else {
                None
            };
            match hidden {
                Some(hidden) => statuses.insert(row::id(run).to_owned(), hidden),
                None => statuses.remove(row::id(run)),
            };
        }
        let superseded_roots: HashSet<(String, String)> = attempts
            .iter()
            .filter(|attempt| row::str_field(attempt, "status") == Some("superseded"))
            .filter_map(|attempt| {
                Some((
                    row::str_field(attempt, "runId")?.to_owned(),
                    row::str_field(attempt, "rootNodeId")?.to_owned(),
                ))
            })
            .collect();
        let mut interrupt_runs = HashSet::new();
        if !superseded_roots.is_empty() {
            for item in items {
                if row::str_field(item, "type") == Some("run_interrupt_request")
                    && row::str_field(item, "status") != Some("cancelled")
                {
                    if let Some(run_id) = row::str_field(item, "runId") {
                        interrupt_runs.insert(run_id.to_owned());
                    }
                }
            }
        }
        Self {
            statuses,
            superseded_roots,
            interrupt_runs,
        }
    }

    pub fn shows_everything(&self) -> bool {
        self.statuses.is_empty() && self.superseded_roots.is_empty()
    }

    pub fn shows(&self, item: &Row) -> bool {
        let run_id = row::str_field(item, "runId");
        match run_id.and_then(|run_id| self.statuses.get(run_id)) {
            Some(Hidden::RolledBack) => return false,
            // A steer can return to the queue before delivery; its retained item stays out
            // of the conversation until its run starts.
            Some(Hidden::Held)
                if row::str_field(item, "type") == Some("user_message")
                    && row::str_field(item, "inputIntent") == Some("queued_turn") =>
            {
                return false
            }
            _ => {}
        }
        // Show paired stop-then-steer results; hide plain-steer results without a request.
        let (Some(run_id), Some(node_id)) = (run_id, row::str_field(item, "nodeId")) else {
            return true;
        };
        !(row::str_field(item, "type") == Some("run_interrupt_result")
            && self
                .superseded_roots
                .contains(&(run_id.to_owned(), node_id.to_owned()))
            && !self.interrupt_runs.contains(run_id))
    }
}

pub fn is_turn_item_visible(item: &Row, runs: &[Row], attempts: &[Row], items: &[Row]) -> bool {
    VisibilityIndex::new(runs, attempts, items).shows(item)
}
