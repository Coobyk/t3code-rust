//! A workflow's durable state: runs, steps, waits, signals, pool places, triggers and hooks.
//!
//! Every operation is one transaction over the whole state, so the engine never sees half of a
//! write. The state serializes as one document; see [`WorkflowStore::snapshot`].

pub mod places;
mod queries;
mod runs;
mod waits;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::Duration;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::model::*;

pub use queries::{Counts, RunFilter, SubjectFilter, WaitingOnPerson};
pub use runs::RunStart;
pub use waits::MailOutcome;

/// The most runs waiting on a person the whole list holds, newest first.
pub const WAITING_LISTED: usize = 500;
pub(crate) const LISTED: usize = 500;
pub(crate) const STEP_RESULT_KEPT: usize = 8_000;
pub(crate) const CANCEL_STOP_PASS: &str = "engine/cancel-stop-pass";

/// What the engine keeps of a run so its body can be replayed: the results of the activities it
/// has done, and the wakes its waits were sent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunJournal {
    pub activities: HashMap<String, Json>,
    pub wakes: HashMap<String, Woke>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct State {
    pub seq: u64,
    pub runs: BTreeMap<String, RunRow>,
    pub steps: Vec<StepRow>,
    pub waits: Vec<WaitRow>,
    pub mail: Vec<MailRow>,
    /// Ids of signals that woke a wait, with when each may be forgotten.
    pub signals: HashMap<String, String>,
    pub marks: HashMap<(String, String), u32>,
    pub places: Vec<PlaceRow>,
    pub triggers: BTreeMap<String, String>,
    pub hooks: BTreeMap<String, String>,
    pub key_values: BTreeMap<String, Json>,
    pub references: Vec<(String, WorkflowRunReference, String)>,
    pub opened_receipts: HashSet<(String, String)>,
    pub journals: HashMap<String, RunJournal>,
}

impl State {
    pub fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }
    pub fn step_mut(&mut self, run_id: &str, name: &str) -> Option<&mut StepRow> {
        self.steps
            .iter_mut()
            .find(|step| step.run_id == run_id && step.name == name)
    }
    pub fn wait_mut(&mut self, run_id: &str, name: &str) -> Option<&mut WaitRow> {
        self.waits
            .iter_mut()
            .find(|wait| wait.run_id == run_id && wait.name == name)
    }
    pub fn open_question_runs(&self) -> HashSet<&str> {
        self.waits
            .iter()
            .filter(|wait| wait.request.is_some() && wait.signalled_at.is_none())
            .map(|wait| wait.run_id.as_str())
            .collect()
    }
}

/// The state's serialized form. Tuple keys do not serialize as JSON object keys, so marks and
/// receipts travel as lists.
#[derive(Serialize, Deserialize)]
struct Snapshot {
    seq: u64,
    runs: Vec<RunRow>,
    steps: Vec<StepRow>,
    waits: Vec<WaitRow>,
    mail: Vec<MailRow>,
    signals: HashMap<String, String>,
    marks: Vec<(String, String, u32)>,
    places: Vec<PlaceRow>,
    triggers: BTreeMap<String, String>,
    hooks: BTreeMap<String, String>,
    key_values: BTreeMap<String, Json>,
    references: Vec<(String, WorkflowRunReference, String)>,
    opened_receipts: Vec<(String, String)>,
    journals: HashMap<String, RunJournal>,
}

#[derive(Clone)]
pub struct WorkflowStore {
    state: Arc<Mutex<State>>,
    clock: SharedClock,
    changes: broadcast::Sender<String>,
    milestones: broadcast::Sender<WorkflowMilestone>,
}

impl WorkflowStore {
    pub fn new(clock: SharedClock) -> Self {
        Self::with_state(clock, State::default())
    }

    fn with_state(clock: SharedClock, state: State) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
            clock,
            changes: broadcast::channel(1024).0,
            milestones: broadcast::channel(1024).0,
        }
    }

    /// The whole state as one JSON document, for whoever keeps it between processes.
    pub fn snapshot(&self) -> Json {
        let state = self.lock().clone();
        serde_json::to_value(Snapshot {
            seq: state.seq,
            runs: state.runs.into_values().collect(),
            steps: state.steps,
            waits: state.waits,
            mail: state.mail,
            signals: state.signals,
            marks: state
                .marks
                .into_iter()
                .map(|((run, name), count)| (run, name, count))
                .collect(),
            places: state.places,
            triggers: state.triggers,
            hooks: state.hooks,
            key_values: state.key_values,
            references: state.references,
            opened_receipts: state.opened_receipts.into_iter().collect(),
            journals: state.journals,
        })
        .unwrap_or(Json::Null)
    }

    /// A store holding what [`snapshot`](Self::snapshot) wrote.
    pub fn restore(clock: SharedClock, snapshot: Json) -> Result<Self, serde_json::Error> {
        let kept: Snapshot = serde_json::from_value(snapshot)?;
        Ok(Self::with_state(
            clock,
            State {
                seq: kept.seq,
                runs: kept
                    .runs
                    .into_iter()
                    .map(|run| (run.run_id.clone(), run))
                    .collect(),
                steps: kept.steps,
                waits: kept.waits,
                mail: kept.mail,
                signals: kept.signals,
                marks: kept
                    .marks
                    .into_iter()
                    .map(|(run, name, count)| ((run, name), count))
                    .collect(),
                places: kept.places,
                triggers: kept.triggers,
                hooks: kept.hooks,
                key_values: kept.key_values,
                references: kept.references,
                opened_receipts: kept.opened_receipts.into_iter().collect(),
                journals: kept.journals,
            },
        ))
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    pub(crate) fn now(&self) -> String {
        iso(self.clock.now())
    }
    pub(crate) fn now_plus(&self, by: Duration) -> String {
        iso(self.clock.now() + by)
    }
    pub fn clock(&self) -> &SharedClock {
        &self.clock
    }
    pub(crate) fn changed(&self, run_id: &str) {
        let _ = self.changes.send(run_id.to_owned());
    }
    /// The id of each run as something of it changes.
    pub fn changes(&self) -> broadcast::Receiver<String> {
        self.changes.subscribe()
    }
    pub fn milestones(&self) -> broadcast::Receiver<WorkflowMilestone> {
        self.milestones.subscribe()
    }

    /// Tells listeners of a transition just written, under an id stable for it.
    pub(crate) fn tell(&self, run: Option<&RunRow>, key: &str, at: &str, news: Json) {
        let (Some(run), Json::Object(news)) = (run, news) else {
            return;
        };
        let kind = news.get("type").and_then(Json::as_str).unwrap_or_default();
        let _ = self.milestones.send(WorkflowMilestone {
            id: format!("{kind}:{key}"),
            occurred_at: at.to_owned(),
            workflow_run_id: run.run_id.clone(),
            workflow: run.workflow.clone(),
            run_title: run.title.clone(),
            parent_workflow_run_id: run.parent_run_id.clone(),
            news,
        });
    }

    // The engine's journal.

    pub fn journal_activity(&self, run_id: &str, name: &str) -> Option<Json> {
        self.lock()
            .journals
            .get(run_id)?
            .activities
            .get(name)
            .cloned()
    }
    pub fn journal_record(&self, run_id: &str, name: &str, value: Json) {
        self.lock()
            .journals
            .entry(run_id.to_owned())
            .or_default()
            .activities
            .insert(name.to_owned(), value);
    }
    pub fn journal_wake(&self, run_id: &str, token: &str) -> Option<Woke> {
        self.lock().journals.get(run_id)?.wakes.get(token).cloned()
    }
    /// The first wake a token is sent is the one it keeps.
    pub fn journal_woken(&self, run_id: &str, token: &str, woke: Woke) {
        self.lock()
            .journals
            .entry(run_id.to_owned())
            .or_default()
            .wakes
            .entry(token.to_owned())
            .or_insert(woke);
    }
    pub fn journal_exists(&self, run_id: &str) -> bool {
        self.lock().journals.contains_key(run_id)
    }
    pub fn journal_clear(&self, run_id: &str) {
        self.lock().journals.remove(run_id);
    }

    // Values shared between runs.

    pub fn kv_get(&self, key: &str) -> Option<Json> {
        self.lock().key_values.get(key).cloned()
    }
    pub fn kv_set(&self, key: &str, value: Json) {
        self.lock().key_values.insert(key.to_owned(), value);
    }
    pub fn kv_delete(&self, key: &str) {
        self.lock().key_values.remove(key);
    }
    /// Every key that starts with `prefix`, in order. A range, so `%` and `_` are plain text.
    pub fn kv_list(&self, prefix: &str) -> Vec<(String, Json)> {
        self.lock()
            .key_values
            .range(prefix.to_owned()..)
            .take_while(|(key, _)| key.starts_with(prefix))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }
    /// Reads and writes one key with nothing in between.
    pub fn kv_update<T>(
        &self,
        key: &str,
        change: impl FnOnce(Option<&Json>) -> (Option<Json>, T),
    ) -> T {
        let mut state = self.lock();
        let (next, out) = change(state.key_values.get(key));
        match next {
            Some(value) => state.key_values.insert(key.to_owned(), value),
            None => state.key_values.remove(key),
        };
        out
    }

    // Triggers and hooks.

    pub fn trigger_next(&self, trigger_id: &str) -> Option<String> {
        self.lock().triggers.get(trigger_id).cloned()
    }
    pub fn trigger_set(&self, trigger_id: &str, next_at: &str) {
        self.lock()
            .triggers
            .insert(trigger_id.to_owned(), next_at.to_owned());
    }
    pub fn trigger_ids(&self) -> Vec<String> {
        self.lock().triggers.keys().cloned().collect()
    }
    pub fn triggers_keep(&self, trigger_ids: &[String]) {
        self.lock()
            .triggers
            .retain(|id, _| trigger_ids.contains(id));
    }
    /// The hook's token: the one it has, or `fresh` for a hook that is new.
    pub fn hook_token(&self, hook_id: &str, fresh: String) -> String {
        self.lock()
            .hooks
            .entry(hook_id.to_owned())
            .or_insert(fresh)
            .clone()
    }

    pub fn mark(&self, run_id: &str, name: &str) -> u32 {
        let mut state = self.lock();
        let count = state
            .marks
            .entry((run_id.to_owned(), name.to_owned()))
            .or_insert(0);
        *count += 1;
        *count
    }
}
