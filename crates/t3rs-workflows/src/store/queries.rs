//! Reads over runs, and the upkeep that keeps their number down.

use std::collections::{HashMap, HashSet};

use t3rs_contracts::{WorkflowRunProgress, WorkflowRunProgressStep};

use super::{State, WorkflowStore, LISTED, WAITING_LISTED};
use crate::model::*;

const REFERENCE_TITLE_KEPT: usize = 300;
const SUBJECT_TITLE_KEPT: usize = 200;
const LISTED_RESULT_BYTES: usize = 2_000;
const LISTED_LINE_KEPT: usize = 300;
/// Kinds of reference a run is found by when asked what is about something.
const TOUCHED_KINDS: [&str; 2] = ["issue", "pullRequest"];

#[derive(Debug, Clone, PartialEq)]
pub enum SubjectFilter {
    /// A web address or a key, whichever the run was kept under.
    Text(String),
    Identity {
        kind: String,
        key: String,
    },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunFilter {
    pub workflow: Option<String>,
    pub status: Option<WorkflowRunStatus>,
    pub key_prefix: Option<String>,
    /// Only skipped runs nothing invoked, or only the others.
    pub skipped_top_level: Option<bool>,
    pub tag: Option<String>,
    pub subject: Option<SubjectFilter>,
    /// Runs with an open question of this kind.
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    pub needs_you: usize,
    pub active: usize,
    pub total: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WaitingOnPerson {
    pub runs: usize,
    pub questions: usize,
}

fn skipped_top_level(run: &RunRow) -> bool {
    run.status == WorkflowRunStatus::Skipped && run.parent_run_id.is_none()
}

fn newest_first(runs: &mut [RunRow]) {
    runs.sort_by(|a, b| (&b.started_at, b.seq).cmp(&(&a.started_at, a.seq)));
}

/// A long result as a list shows it: one line of it, since every run is in each whole list sent.
fn preview(mut run: RunRow) -> RunRow {
    if let Some(result) = &run.result {
        let text = result.to_string();
        if text.len() > LISTED_RESULT_BYTES {
            let line = match result {
                Json::String(text) => text.clone(),
                _ => text,
            };
            run.result = Some(Json::String(format!(
                "{}…",
                cut_units(&line, LISTED_LINE_KEPT)
            )));
        }
    }
    run
}

fn subject_matches(state: &State, run: &RunRow, filter: &SubjectFilter) -> bool {
    let touched = |matches: &dyn Fn(&WorkflowRunReference) -> bool| {
        state.references.iter().any(|(run_id, reference, _)| {
            *run_id == run.run_id
                && TOUCHED_KINDS.contains(&reference.kind.as_str())
                && matches(reference)
        })
    };
    match filter {
        SubjectFilter::Text(text) => {
            run.subject
                .as_ref()
                .is_some_and(|subject| subject.url.as_deref() == Some(text) || subject.key == *text)
                || touched(&|reference| {
                    reference.url.as_deref() == Some(text) || reference.key == *text
                })
        }
        SubjectFilter::Identity { kind, key } => {
            run.subject
                .as_ref()
                .is_some_and(|subject| subject.kind == *kind && subject.key == *key)
                || touched(&|reference| reference.kind == *kind && reference.key == *key)
        }
    }
}

/// A run's subject is also among what it touched: when a touch learns that thing's title or web
/// address, the subject the lists show learns it too.
fn subject_learned(
    state: &mut State,
    run_id: &str,
    kind: &str,
    key: &str,
    title: &str,
    url: Option<&str>,
) {
    let Some(subject) = state
        .runs
        .get_mut(run_id)
        .and_then(|run| run.subject.as_mut())
    else {
        return;
    };
    if subject.kind != kind || subject.key != key {
        return;
    }
    if !title.is_empty() {
        subject.title = cut_units(title, SUBJECT_TITLE_KEPT).to_owned();
    }
    if subject.url.is_none() {
        subject.url = url.map(str::to_owned);
    }
}

impl WorkflowStore {
    /// Whether a key has had its run, one since deleted included.
    pub fn run_seen(&self, workflow: &str, key: &str) -> bool {
        let state = self.lock();
        state
            .runs
            .values()
            .any(|run| run.workflow == workflow && run.idempotency_key == key)
            || state
                .opened_receipts
                .contains(&(workflow.to_owned(), key.to_owned()))
    }

    pub fn run_pruned(&self, workflow: &str, key: &str) -> bool {
        self.lock()
            .opened_receipts
            .contains(&(workflow.to_owned(), key.to_owned()))
    }

    pub fn run_by_key(&self, workflow: &str, key: &str) -> Option<RunRow> {
        self.lock()
            .runs
            .values()
            .filter(|run| run.workflow == workflow && run.idempotency_key == key)
            .min_by(|a, b| (&a.started_at, a.seq).cmp(&(&b.started_at, b.seq)))
            .cloned()
    }

    pub fn every_run(&self, status: WorkflowRunStatus) -> Vec<RunRow> {
        self.lock()
            .runs
            .values()
            .filter(|run| run.status == status)
            .cloned()
            .collect()
    }

    /// Runs that go on though the run that invoked them was cancelled.
    pub fn orphans(&self) -> Vec<RunRow> {
        let state = self.lock();
        state
            .runs
            .values()
            .filter(|child| {
                child.ended_at.is_none()
                    && child
                        .parent_run_id
                        .as_ref()
                        .and_then(|parent| state.runs.get(parent))
                        .is_some_and(|parent| parent.status == WorkflowRunStatus::Cancelled)
            })
            .cloned()
            .collect()
    }

    pub fn unfinished(&self) -> Vec<(String, u32)> {
        self.lock()
            .runs
            .values()
            .filter(|run| run.ended_at.is_none())
            .map(|run| (run.workflow.clone(), run.version))
            .collect()
    }

    pub fn children(&self, run_id: &str, unfinished_only: bool) -> Vec<RunRow> {
        self.lock()
            .runs
            .values()
            .filter(|run| run.parent_run_id.as_deref() == Some(run_id))
            .filter(|run| !unfinished_only || run.ended_at.is_none())
            .cloned()
            .map(preview)
            .collect()
    }

    /// Cancelled runs whose cleanup has not worked yet, with its tries and when the last ended.
    pub fn runs_to_end(&self, step: &str, tries: u32) -> Vec<(RunRow, u32, Option<String>)> {
        let state = self.lock();
        state
            .runs
            .values()
            .filter(|run| run.status == WorkflowRunStatus::Cancelled)
            .filter_map(|run| {
                let end = state
                    .steps
                    .iter()
                    .find(|row| row.run_id == run.run_id && row.name == step);
                match end {
                    None => Some((run.clone(), 0, None)),
                    Some(end)
                        if end.status != WorkflowStepStatus::Completed && end.attempts < tries =>
                    {
                        Some((run.clone(), end.attempts, end.ended_at.clone()))
                    }
                    Some(_) => None,
                }
            })
            .collect()
    }

    /// Cancelled runs with a step still marked running: their cancel was cut short.
    pub fn cancels_cut_short(&self, except: &str) -> Vec<RunRow> {
        let state = self.lock();
        state
            .runs
            .values()
            .filter(|run| {
                run.status == WorkflowRunStatus::Cancelled
                    && state.steps.iter().any(|step| {
                        step.run_id == run.run_id
                            && step.status == WorkflowStepStatus::Running
                            && step.name != except
                    })
            })
            .cloned()
            .collect()
    }

    /// Ended runs whose journal is no longer needed, oldest first.
    pub fn prunable(&self, before: &str, limit: usize) -> Vec<RunRow> {
        let state = self.lock();
        let mut runs: Vec<RunRow> = state
            .runs
            .values()
            .filter(|run| {
                run.engine_pruned_at.is_none()
                    && run.ended_at.as_deref().is_some_and(|ended| ended < before)
                    && !state.steps.iter().any(|step| {
                        step.run_id == run.run_id && step.status == WorkflowStepStatus::Running
                    })
            })
            .cloned()
            .collect();
        runs.sort_by(|a, b| a.ended_at.cmp(&b.ended_at));
        runs.truncate(limit);
        runs
    }

    pub fn engine_pruned(&self, run_id: &str) {
        let at = self.now();
        let mut state = self.lock();
        state.journals.remove(run_id);
        if let Some(run) = state.runs.get_mut(run_id) {
            run.engine_pruned_at = Some(at);
        }
    }

    /// Deletes skipped runs beyond the newest `kept` of each workflow, at most `limit` of them.
    /// Their keys are kept, so what they skipped is not started again.
    pub fn prune_skipped(&self, kept: usize, limit: usize) -> usize {
        let mut deleted: Vec<String> = Vec::new();
        {
            let mut state = self.lock();
            let mut by_workflow: HashMap<String, Vec<RunRow>> = HashMap::new();
            for run in state.runs.values().filter(|run| skipped_top_level(run)) {
                by_workflow
                    .entry(run.workflow.clone())
                    .or_default()
                    .push(run.clone());
            }
            let parents: HashSet<String> = state
                .runs
                .values()
                .filter_map(|run| run.parent_run_id.clone())
                .collect();
            for (_, mut runs) in by_workflow {
                newest_first(&mut runs);
                // Oldest first among those past the ones kept.
                for run in runs.into_iter().skip(kept).rev() {
                    if deleted.len() >= limit {
                        break;
                    }
                    if run.ended_at.is_none()
                        || run.engine_pruned_at.is_none()
                        || parents.contains(&run.run_id)
                    {
                        continue;
                    }
                    state
                        .opened_receipts
                        .insert((run.workflow.clone(), run.idempotency_key.clone()));
                    deleted.push(run.run_id);
                }
            }
            let gone: HashSet<&String> = deleted.iter().collect();
            state.steps.retain(|step| !gone.contains(&step.run_id));
            state.marks.retain(|(run_id, _), _| !gone.contains(run_id));
            state
                .references
                .retain(|(run_id, _, _)| !gone.contains(run_id));
            state.runs.retain(|run_id, _| !gone.contains(run_id));
        }
        if let Some(last) = deleted.last() {
            self.changed(last);
        }
        deleted.len()
    }

    /// Runs matching every filter given, newest first, at most 500.
    pub fn runs_where(&self, filter: &RunFilter) -> Vec<RunRow> {
        let state = self.lock();
        let mut runs: Vec<RunRow> = state
            .runs
            .values()
            .filter(|run| {
                filter
                    .workflow
                    .as_ref()
                    .is_none_or(|workflow| run.workflow == *workflow)
            })
            .filter(|run| {
                filter
                    .status
                    .as_ref()
                    .is_none_or(|status| run.status == *status)
            })
            .filter(|run| {
                filter
                    .key_prefix
                    .as_ref()
                    .is_none_or(|prefix| run.idempotency_key.starts_with(prefix))
            })
            .filter(|run| {
                filter
                    .skipped_top_level
                    .is_none_or(|wanted| skipped_top_level(run) == wanted)
            })
            .filter(|run| filter.tag.as_ref().is_none_or(|tag| run.tags.contains(tag)))
            .filter(|run| {
                filter
                    .subject
                    .as_ref()
                    .is_none_or(|subject| subject_matches(&state, run, subject))
            })
            .filter(|run| {
                filter.kind.as_ref().is_none_or(|kind| {
                    state.waits.iter().any(|wait| {
                        wait.run_id == run.run_id
                            && wait.signalled_at.is_none()
                            && wait
                                .request
                                .as_ref()
                                .and_then(|request| request.get("kind"))
                                .and_then(Json::as_str)
                                == Some(kind)
                    })
                })
            })
            .cloned()
            .collect();
        newest_first(&mut runs);
        runs.truncate(LISTED);
        runs
    }

    /// The list of runs. Without a status: the newest that did something, the newest skipped
    /// ones counted apart so they do not push the others out, and every run waiting on a person
    /// however old, up to its own limit.
    pub fn runs(&self, status: Option<WorkflowRunStatus>) -> Vec<RunRow> {
        let state = self.lock();
        let mut all: Vec<RunRow> = state.runs.values().cloned().collect();
        newest_first(&mut all);
        let listed: Vec<RunRow> = match status {
            Some(status) => all
                .into_iter()
                .filter(|run| run.status == status)
                .take(LISTED)
                .collect(),
            None => {
                let asked = state.open_question_runs();
                let mut seen = HashSet::new();
                let mut listed = Vec::new();
                let groups: [(&dyn Fn(&RunRow) -> bool, usize); 3] = [
                    (&|run| !skipped_top_level(run), LISTED),
                    (&|run| skipped_top_level(run), LISTED),
                    (
                        &|run| {
                            run.status == WorkflowRunStatus::Paused
                                || asked.contains(run.run_id.as_str())
                        },
                        WAITING_LISTED,
                    ),
                ];
                for (wanted, limit) in groups {
                    for run in all.iter().filter(|run| wanted(run)).take(limit) {
                        if seen.insert(run.run_id.clone()) {
                            listed.push(run.clone());
                        }
                    }
                }
                newest_first(&mut listed);
                listed
            }
        };
        listed.into_iter().map(preview).collect()
    }

    /// Of these runs, the ones that wait on a person.
    pub fn waiting_among(&self, run_ids: &[String]) -> Vec<RunRow> {
        let state = self.lock();
        let asked = state.open_question_runs();
        let mut runs: Vec<RunRow> = run_ids
            .iter()
            .filter_map(|run_id| state.runs.get(run_id))
            .filter(|run| {
                run.status == WorkflowRunStatus::Paused || asked.contains(run.run_id.as_str())
            })
            .cloned()
            .map(preview)
            .collect();
        newest_first(&mut runs);
        runs.dedup_by(|a, b| a.run_id == b.run_id);
        runs
    }

    pub fn waiting_on_person(&self) -> WaitingOnPerson {
        let state = self.lock();
        let asked = state.open_question_runs();
        WaitingOnPerson {
            runs: state
                .runs
                .values()
                .filter(|run| {
                    run.status == WorkflowRunStatus::Paused || asked.contains(run.run_id.as_str())
                })
                .count(),
            questions: state
                .waits
                .iter()
                .filter(|wait| wait.request.is_some() && wait.signalled_at.is_none())
                .count(),
        }
    }

    pub fn counts(&self) -> Counts {
        let state = self.lock();
        let questions = state
            .waits
            .iter()
            .filter(|wait| wait.request.is_some() && wait.signalled_at.is_none())
            .count();
        let paused = state
            .runs
            .values()
            .filter(|run| run.status == WorkflowRunStatus::Paused)
            .count();
        Counts {
            needs_you: questions + paused,
            active: state
                .runs
                .values()
                .filter(|run| run.ended_at.is_none())
                .count(),
            total: state.runs.len(),
        }
    }

    /// A run's steps in the order they began. A resumed run waiting to take back a held place is
    /// queued at that step again.
    pub fn steps(&self, run_id: &str) -> Vec<StepView> {
        let state = self.lock();
        let mut steps: Vec<&StepRow> = state
            .steps
            .iter()
            .filter(|step| step.run_id == run_id)
            .collect();
        steps.sort_by(|a, b| (&a.started_at, a.seq).cmp(&(&b.started_at, b.seq)));
        steps
            .into_iter()
            .map(|step| {
                let queue = step.kind == WorkflowStepKind::Queue;
                let back = queue
                    && state.places.iter().any(|place| {
                        place.run_id == run_id
                            && place.name == step.name
                            && matches!(place.state, PlaceState::Returning | PlaceState::Back)
                    });
                let mut shown = step.clone();
                if back {
                    shown.status = WorkflowStepStatus::Running;
                    shown.ended_at = None;
                }
                let ahead = (queue && shown.status == WorkflowStepStatus::Running)
                    .then(|| Self::ahead_of(&state, run_id, &step.name));
                StepView { step: shown, ahead }
            })
            .collect()
    }

    /// The thread each run's latest agent step works in.
    pub fn latest_threads(&self, run_ids: &[String]) -> HashMap<String, (String, Option<String>)> {
        let state = self.lock();
        let mut latest: HashMap<String, &StepRow> = HashMap::new();
        for step in state.steps.iter().filter(|step| step.thread_id.is_some()) {
            if !run_ids.contains(&step.run_id) {
                continue;
            }
            let newer = latest
                .get(&step.run_id)
                .is_none_or(|held| (&held.started_at, held.seq) < (&step.started_at, step.seq));
            if newer {
                latest.insert(step.run_id.clone(), step);
            }
        }
        latest
            .into_iter()
            .filter_map(|(run_id, step)| {
                Some((
                    run_id,
                    (step.thread_id.clone()?, step.environment_id.clone()),
                ))
            })
            .collect()
    }

    /// How far each run has got. With steps in parallel, one still running is the current one.
    pub fn progress(&self, run_ids: &[String]) -> HashMap<String, WorkflowRunProgress> {
        let state = self.lock();
        let mut found: HashMap<String, (u32, u32, &StepRow)> = HashMap::new();
        for step in &state.steps {
            if step.kind == WorkflowStepKind::Queue || !run_ids.contains(&step.run_id) {
                continue;
            }
            let rank = |row: &StepRow| {
                (
                    row.status == WorkflowStepStatus::Running,
                    row.started_at.clone(),
                    row.seq,
                )
            };
            let entry = found.entry(step.run_id.clone()).or_insert((0, 0, step));
            if step.status == WorkflowStepStatus::Completed {
                entry.0 += 1;
            }
            if step.status == WorkflowStepStatus::Failed {
                entry.1 += 1;
            }
            if rank(step) > rank(entry.2) {
                entry.2 = step;
            }
        }
        found
            .into_iter()
            .map(|(run_id, (done, failed, step))| {
                let progress = WorkflowRunProgress {
                    done: done as f64,
                    failed: failed as f64,
                    step: Some(WorkflowRunProgressStep {
                        name: step.name.clone(),
                        kind: step.kind.as_str().to_owned(),
                        status: step.status.as_str().to_owned(),
                        started_at: step.started_at.clone(),
                    }),
                };
                (run_id, progress)
            })
            .collect()
    }

    /// Notes something a run touched: from a step, or from the trigger that started the run.
    pub fn reference_noted(&self, run_id: &str, step: Option<&str>, reference: &ReferenceNote) {
        let at = self.now();
        let title = cut_units(&reference.title, REFERENCE_TITLE_KEPT).to_owned();
        let changed = {
            let mut state = self.lock();
            let found = state.references.iter().position(|(run, kept, _)| {
                run == run_id && kept.kind == reference.kind && kept.key == reference.key
            });
            let (title, url, changed) = match found {
                None => {
                    let row = WorkflowRunReference {
                        kind: reference.kind.clone(),
                        key: reference.key.clone(),
                        address: reference.address.clone(),
                        title: title.clone(),
                        url: reference.url.clone(),
                        state: reference.state.clone(),
                        steps: step.map(|step| vec![step.to_owned()]).unwrap_or_default(),
                        origin: if step.is_none() {
                            WorkflowRunReferenceOrigin::Trigger
                        } else {
                            WorkflowRunReferenceOrigin::Step
                        },
                    };
                    state.references.push((run_id.to_owned(), row, at));
                    (title, reference.url.clone(), true)
                }
                Some(index) => {
                    let kept = &mut state.references[index].1;
                    let before = kept.clone();
                    kept.address = reference.address.clone();
                    if !title.is_empty() {
                        kept.title = title;
                    }
                    kept.url = reference.url.clone().or(kept.url.take());
                    kept.state = reference.state.clone().or(kept.state.take());
                    if let Some(step) = step {
                        if !kept.steps.iter().any(|name| name == step) {
                            kept.steps.push(step.to_owned());
                        }
                    }
                    // A touch that says nothing new is no change, so a look every minute costs no list.
                    (kept.title.clone(), kept.url.clone(), *kept != before)
                }
            };
            if changed {
                subject_learned(
                    &mut state,
                    run_id,
                    &reference.kind,
                    &reference.key,
                    &title,
                    url.as_deref(),
                );
            }
            changed
        };
        if changed {
            self.changed(run_id);
        }
    }

    pub fn references(&self, run_id: &str) -> Vec<WorkflowRunReference> {
        self.lock()
            .references
            .iter()
            .filter(|(run, _, _)| run == run_id)
            .map(|(_, reference, _)| reference.clone())
            .collect()
    }
}
