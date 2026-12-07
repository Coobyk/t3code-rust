//! Which turn items a thread's conversation shows.
//!
//! Port of upstream `createOrchestrationV2TurnItemVisibility`.

use std::collections::{HashMap, HashSet};

use t3rs_contracts::{
    OrchestrationV2Run, OrchestrationV2RunAttempt, OrchestrationV2RunAttemptStatus,
    OrchestrationV2RunStatus,
};

use crate::turn_item::TurnItemView;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HiddenRun {
    RolledBack,
    /// Queued, or cancelled before it ever started: its queued input was never delivered.
    Held,
}

/// A precomputed visibility test for the items of one thread.
#[derive(Debug, Clone, Default)]
pub struct TurnItemVisibility {
    hidden_runs: HashMap<String, HiddenRun>,
    superseded_roots: HashMap<String, HashSet<String>>,
    interrupt_runs: HashSet<String>,
}

impl TurnItemVisibility {
    pub fn new<Item: TurnItemView>(
        runs: &[OrchestrationV2Run],
        attempts: &[OrchestrationV2RunAttempt],
        items: &[Item],
    ) -> Self {
        let mut hidden_runs = HashMap::new();
        for run in runs {
            let hidden = match run.status {
                OrchestrationV2RunStatus::RolledBack => Some(HiddenRun::RolledBack),
                OrchestrationV2RunStatus::Queued => Some(HiddenRun::Held),
                OrchestrationV2RunStatus::Cancelled if run.started_at.is_none() => {
                    Some(HiddenRun::Held)
                }
                _ => None,
            };
            match hidden {
                Some(hidden) => hidden_runs.insert(run.id.as_str().to_owned(), hidden),
                None => hidden_runs.remove(run.id.as_str()),
            };
        }
        let mut superseded_roots: HashMap<String, HashSet<String>> = HashMap::new();
        for attempt in attempts {
            if attempt.status == OrchestrationV2RunAttemptStatus::Superseded {
                superseded_roots
                    .entry(attempt.run_id.as_str().to_owned())
                    .or_default()
                    .insert(attempt.root_node_id.as_str().to_owned());
            }
        }
        let mut interrupt_runs = HashSet::new();
        if !superseded_roots.is_empty() {
            for item in items {
                let fields = item.fields();
                if fields.kind == "run_interrupt_request" && fields.status != "cancelled" {
                    if let Some(run_id) = fields.run_id {
                        interrupt_runs.insert(run_id.to_owned());
                    }
                }
            }
        }
        Self {
            hidden_runs,
            superseded_roots,
            interrupt_runs,
        }
    }

    pub fn is_visible(&self, item: &impl TurnItemView) -> bool {
        let fields = item.fields();
        match fields
            .run_id
            .and_then(|run_id| self.hidden_runs.get(run_id))
        {
            Some(HiddenRun::RolledBack) => return false,
            // A steer can return to the queue before delivery; keep it out of
            // the conversation until its run starts.
            Some(HiddenRun::Held)
                if fields.kind == "user_message" && fields.input_intent == Some("queued_turn") =>
            {
                return false;
            }
            _ => {}
        }
        // Show paired stop-then-steer results; hide plain-steer results with no matching request.
        if fields.kind == "run_interrupt_result" {
            if let (Some(run_id), Some(node_id)) = (fields.run_id, fields.node_id) {
                let superseded = self
                    .superseded_roots
                    .get(run_id)
                    .is_some_and(|roots| roots.contains(node_id));
                return !(superseded && !self.interrupt_runs.contains(run_id));
            }
        }
        true
    }
}
