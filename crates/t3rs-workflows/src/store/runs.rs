//! Runs and their steps.

use serde_json::json;

use super::{WorkflowStore, CANCEL_STOP_PASS, STEP_RESULT_KEPT};
use crate::model::*;

#[derive(Debug, Clone)]
pub struct RunStart {
    pub run_id: String,
    pub workflow: String,
    pub version: u32,
    pub engine_tag: String,
    pub idempotency_key: String,
    pub input: Json,
    pub parent: Option<RunParent>,
}

fn waiting_kind(kind: &WorkflowStepKind) -> bool {
    use WorkflowStepKind::*;
    matches!(kind, Wait | Ask | Agent | Sleep | Queue)
}

impl WorkflowStore {
    /// A start under a key that already has its run changes nothing, and tells nobody.
    pub fn run_started(&self, run: RunStart) {
        let at = self.now();
        let row = {
            let mut state = self.lock();
            let taken = state.runs.contains_key(&run.run_id)
                || state.runs.values().any(|row| {
                    row.workflow == run.workflow && row.idempotency_key == run.idempotency_key
                });
            if taken {
                return;
            }
            let row = RunRow {
                seq: state.next_seq(),
                title: format!("{} {}", run.workflow, run.idempotency_key),
                run_id: run.run_id.clone(),
                workflow: run.workflow,
                idempotency_key: run.idempotency_key,
                version: run.version,
                engine_tag: run.engine_tag,
                tags: Vec::new(),
                subject: None,
                status: WorkflowRunStatus::Running,
                detail: None,
                input: Some(run.input),
                result: None,
                parent_run_id: run.parent.as_ref().map(|parent| parent.run_id.clone()),
                parent_wait: run.parent.map(|parent| parent.wait),
                pauses: 0,
                held: false,
                started_at: at.clone(),
                updated_at: at.clone(),
                ended_at: None,
                engine_pruned_at: None,
            };
            state.runs.insert(row.run_id.clone(), row.clone());
            row
        };
        self.changed(&row.run_id);
        self.tell(
            Some(&row),
            &row.run_id,
            &at,
            json!({ "type": "workflow.run_started" }),
        );
    }

    pub fn run(&self, run_id: &str) -> Option<RunRow> {
        self.lock().runs.get(run_id).cloned()
    }

    fn live_unpaused(&self, run_id: &str, change: impl FnOnce(&mut RunRow)) {
        if let Some(run) = self.lock().runs.get_mut(run_id) {
            if run.ended_at.is_none() && run.status != WorkflowRunStatus::Paused {
                change(run);
            }
        }
        self.changed(run_id);
    }

    pub fn run_status(&self, run_id: &str, status: WorkflowRunStatus, detail: Option<String>) {
        let at = self.now();
        self.live_unpaused(run_id, |run| {
            run.status = status;
            run.detail = detail;
            run.updated_at = at;
        });
    }

    /// Back to what the run is doing: waiting on its oldest open wait, or running.
    pub fn run_resumed(&self, run_id: &str) {
        let at = self.now();
        let mut state = self.lock();
        let mut open: Vec<&StepRow> = state
            .steps
            .iter()
            .filter(|step| {
                step.run_id == run_id
                    && step.status == WorkflowStepStatus::Running
                    && waiting_kind(&step.kind)
            })
            .collect();
        open.sort_by(|a, b| (&a.started_at, a.seq).cmp(&(&b.started_at, b.seq)));
        let detail = open.first().map(|step| match step.kind {
            WorkflowStepKind::Agent | WorkflowStepKind::Sleep => {
                format!("{} {}", step.kind.as_str(), step.name)
            }
            WorkflowStepKind::Queue => {
                format!("queue {}", step.detail.as_deref().unwrap_or(&step.name))
            }
            _ => step.name.clone(),
        });
        if let Some(run) = state.runs.get_mut(run_id) {
            if run.ended_at.is_none() && run.status != WorkflowRunStatus::Paused {
                run.status = if detail.is_some() {
                    WorkflowRunStatus::Waiting
                } else {
                    WorkflowRunStatus::Running
                };
                run.detail = detail;
                run.updated_at = at;
            }
        }
        drop(state);
        self.changed(run_id);
    }

    /// Pauses a run that goes on. `held` keeps the sweep from resuming it by itself.
    pub fn run_paused(&self, run_id: &str, detail: &str, held: Option<bool>) {
        let at = self.now();
        let reason = detail_cut(detail);
        let paused = {
            let mut state = self.lock();
            let paused = match state.runs.get_mut(run_id) {
                Some(run) if run.ended_at.is_none() && run.status != WorkflowRunStatus::Paused => {
                    run.status = WorkflowRunStatus::Paused;
                    run.detail = Some(reason.clone());
                    run.pauses += 1;
                    if let Some(held) = held {
                        run.held = held;
                    }
                    run.updated_at = at.clone();
                    Some(run.clone())
                }
                _ => None,
            };
            // Nothing of a paused run goes on, so the places it holds go to the next in line.
            if paused.is_some() {
                for place in state
                    .places
                    .iter_mut()
                    .filter(|place| place.run_id == run_id)
                {
                    if matches!(place.state, PlaceState::Held | PlaceState::Back) {
                        place.state = PlaceState::Away;
                    }
                }
            }
            paused
        };
        self.changed(run_id);
        if paused.is_some() {
            let news = json!({ "type": "workflow.run_paused", "reason": reason });
            self.tell(paused.as_ref(), &format!("{run_id}:{at}"), &at, news);
        }
    }

    /// With `current`, only the pause that was read, not a later one.
    pub fn run_unpaused(&self, run_id: &str, current: Option<(u32, &str)>) -> bool {
        let at = self.now();
        let resumed = {
            let mut state = self.lock();
            match state.runs.get_mut(run_id) {
                Some(run)
                    if run.ended_at.is_none()
                        && run.status == WorkflowRunStatus::Paused
                        && current.is_none_or(|(pauses, updated_at)| {
                            run.pauses == pauses && run.updated_at == updated_at
                        }) =>
                {
                    run.status = WorkflowRunStatus::Running;
                    run.detail = None;
                    run.updated_at = at.clone();
                    Some(run.clone())
                }
                _ => None,
            }
        };
        self.changed(run_id);
        if resumed.is_some() {
            let news = json!({ "type": "workflow.run_resumed" });
            self.tell(resumed.as_ref(), &format!("{run_id}:{at}"), &at, news);
        }
        resumed.is_some()
    }

    /// A pause since then set its own `held`, and gave its places up.
    pub fn run_unheld(&self, run_id: &str) {
        let mut state = self.lock();
        if let Some(run) = state.runs.get_mut(run_id) {
            if run.status != WorkflowRunStatus::Paused {
                run.held = false;
            }
        }
        for place in state
            .places
            .iter_mut()
            .filter(|place| place.run_id == run_id)
        {
            if place.state == PlaceState::Back {
                place.state = PlaceState::Held;
            }
        }
        drop(state);
        self.changed(run_id);
    }

    /// False when another outcome was recorded first: the run ended some other way.
    pub fn run_ended(
        &self,
        run_id: &str,
        status: WorkflowRunStatus,
        detail: Option<String>,
        result: Option<Json>,
    ) -> bool {
        let at = self.now();
        let (ended, closed) = {
            let mut state = self.lock();
            let ended = match state.runs.get_mut(run_id) {
                Some(run) if run.ended_at.is_none() => {
                    // Only a cancelled run's cleanup reads its input again.
                    if status == WorkflowRunStatus::Skipped && run.parent_run_id.is_none() {
                        run.input = None;
                    }
                    run.status = status.clone();
                    run.detail = detail.clone();
                    run.result = result;
                    run.pauses = 0;
                    run.updated_at = at.clone();
                    run.ended_at = Some(at.clone());
                    Some(run.clone())
                }
                _ => None,
            };
            let mut closed = Vec::new();
            state.waits.retain(|wait| {
                if wait.run_id != run_id {
                    return true;
                }
                if wait.request.is_some() {
                    closed.push((wait.name.clone(), wait.opened_at.clone()));
                }
                false
            });
            if ended.is_some() {
                state.places.retain(|place| place.run_id != run_id);
            }
            (ended, closed)
        };
        self.changed(run_id);
        let Some(run) = ended else { return false };
        for (name, opened_at) in closed {
            let news = json!({ "type": "workflow.input_resolved", "step": name, "resolution": "cancelled" });
            self.tell(
                Some(&run),
                &format!("{run_id}:{name}:{opened_at}"),
                &at,
                news,
            );
        }
        let news =
            json!({ "type": "workflow.run_ended", "outcome": status.as_str(), "detail": detail });
        self.tell(Some(&run), run_id, &at, news);
        true
    }

    pub fn run_title(&self, run_id: &str, title: &str) {
        if let Some(run) = self.lock().runs.get_mut(run_id) {
            run.title = cut_units(title, 200).to_owned();
        }
        self.changed(run_id);
    }

    pub fn run_tags(&self, run_id: &str, tags: Vec<String>) {
        if let Some(run) = self.lock().runs.get_mut(run_id) {
            run.tags = tags;
        }
        self.changed(run_id);
    }

    /// What a step already learned of it stands in for what the workflow did not say.
    pub fn run_subject(&self, run_id: &str, subject: ReferenceNote) {
        let mut state = self.lock();
        let known = state
            .references
            .iter()
            .find(|(run, reference, _)| {
                run == run_id && reference.kind == subject.kind && reference.key == subject.key
            })
            .map(|(_, reference, _)| (reference.title.clone(), reference.url.clone()));
        let title = if subject.title.is_empty() {
            known
                .as_ref()
                .map(|(title, _)| title.clone())
                .unwrap_or_default()
        } else {
            subject.title
        };
        if let Some(run) = state.runs.get_mut(run_id) {
            run.subject = Some(WorkflowRunSubject {
                kind: subject.kind,
                key: subject.key,
                address: subject.address,
                title: cut_units(&title, 200).to_owned(),
                url: subject.url.or(known.and_then(|(_, url)| url)),
            });
        }
        drop(state);
        self.changed(run_id);
    }

    /// Begins a step, or another attempt at it. Returns which attempt this is.
    pub fn step_started(&self, run_id: &str, name: &str, kind: WorkflowStepKind) -> u32 {
        let at = self.now();
        let attempts = {
            let mut state = self.lock();
            match state.step_mut(run_id, name) {
                Some(step) => {
                    step.status = WorkflowStepStatus::Running;
                    step.attempts += 1;
                    step.detail = None;
                    step.ended_at = None;
                    step.started_at = at;
                    step.attempts
                }
                None => {
                    let seq = state.next_seq();
                    state.steps.push(StepRow {
                        seq,
                        run_id: run_id.to_owned(),
                        name: name.to_owned(),
                        kind,
                        status: WorkflowStepStatus::Running,
                        attempts: 1,
                        detail: None,
                        thread_id: None,
                        environment_id: None,
                        turn_id: None,
                        result: None,
                        said: None,
                        started_at: at,
                        ended_at: None,
                    });
                    1
                }
            }
        };
        self.changed(run_id);
        attempts
    }

    pub fn step_ended(
        &self,
        run_id: &str,
        name: &str,
        status: WorkflowStepStatus,
        detail: Option<&str>,
    ) {
        let at = self.now();
        let mut state = self.lock();
        let completed = status == WorkflowStepStatus::Completed;
        if let Some(step) = state.step_mut(run_id, name) {
            step.status = status;
            step.detail = detail.map(detail_cut);
            step.ended_at = Some(at);
        }
        // A step that finished is progress: the next pause is the first in a row again. Not while
        // paused: a step beside the one that failed is no progress past it.
        if completed {
            if let Some(run) = state.runs.get_mut(run_id) {
                if run.ended_at.is_none() && run.status != WorkflowRunStatus::Paused {
                    run.pauses = 0;
                }
            }
        }
        drop(state);
        self.changed(run_id);
    }

    pub fn step_result(&self, run_id: &str, name: &str, value: &Json, said: Option<&str>) {
        let cut = |text: &str| format!("{}…", cut_units(text, STEP_RESULT_KEPT));
        let full = value.to_string();
        let kept = if full.encode_utf16().count() <= STEP_RESULT_KEPT {
            value.clone()
        } else {
            Json::String(cut(&full))
        };
        let words = said.map(str::trim).unwrap_or_default();
        let said = match words {
            "" => None,
            words if words.encode_utf16().count() <= STEP_RESULT_KEPT => Some(words.to_owned()),
            words => Some(cut(words)),
        };
        if let Some(step) = self.lock().step_mut(run_id, name) {
            step.result = Some(kept);
            step.said = said;
        }
    }

    pub fn step_detail(&self, run_id: &str, name: &str, detail: &str) {
        if let Some(step) = self.lock().step_mut(run_id, name) {
            step.detail = Some(detail.to_owned());
        }
        self.changed(run_id);
    }

    pub fn step_thread(&self, run_id: &str, name: &str, turn: &TurnRef) {
        if let Some(step) = self.lock().step_mut(run_id, name) {
            step.thread_id = Some(turn.thread_id.clone());
            step.environment_id = turn.environment.clone();
            step.turn_id = turn.turn_id.clone();
        }
        self.changed(run_id);
    }

    pub fn running_threads(&self, run_id: &str) -> Vec<(String, TurnRef)> {
        self.lock()
            .steps
            .iter()
            .filter(|step| step.run_id == run_id && step.status == WorkflowStepStatus::Running)
            .filter_map(|step| {
                let turn = TurnRef {
                    thread_id: step.thread_id.clone()?,
                    environment: step.environment_id.clone(),
                    turn_id: step.turn_id.clone(),
                };
                Some((step.name.clone(), turn))
            })
            .collect()
    }

    /// Closes a cancelled run's running steps: those with no agent's turn, and, once nothing of
    /// the run is in flight, the agent steps whose turns were stopped.
    pub fn steps_cancelled(
        &self,
        run_id: &str,
        except: &str,
        stopped: &[(String, TurnRef)],
        close_agent_steps: bool,
    ) -> usize {
        let at = self.now();
        let mut state = self.lock();
        let mut closed = 0;
        for step in state.steps.iter_mut() {
            if step.run_id != run_id
                || step.status != WorkflowStepStatus::Running
                || step.name == except
            {
                continue;
            }
            let plain = step.thread_id.is_none()
                && (step.kind != WorkflowStepKind::Agent || close_agent_steps);
            let stopped_turn = close_agent_steps
                && stopped.iter().any(|(name, turn)| {
                    *name == step.name
                        && step.thread_id.as_ref() == Some(&turn.thread_id)
                        && step.environment_id == turn.environment
                        && step.turn_id == turn.turn_id
                });
            if plain || stopped_turn {
                step.status = WorkflowStepStatus::Failed;
                step.detail = Some("cancelled".to_owned());
                step.ended_at = Some(at.clone());
                closed += 1;
            }
        }
        if close_agent_steps {
            let agents_left = state.steps.iter().any(|step| {
                step.run_id == run_id
                    && step.kind == WorkflowStepKind::Agent
                    && step.status == WorkflowStepStatus::Running
            });
            if agents_left {
                state
                    .marks
                    .entry((run_id.to_owned(), CANCEL_STOP_PASS.to_owned()))
                    .or_insert(1);
            }
        }
        drop(state);
        if closed > 0 {
            self.changed(run_id);
        }
        closed
    }

    /// Whether a cancelled run's cleanup may start: its agents were stopped, or it has none going.
    pub fn cancel_stop_ready(&self, run_id: &str) -> bool {
        let state = self.lock();
        state
            .marks
            .contains_key(&(run_id.to_owned(), CANCEL_STOP_PASS.to_owned()))
            || !state.steps.iter().any(|step| {
                step.run_id == run_id
                    && step.kind == WorkflowStepKind::Agent
                    && step.status == WorkflowStepStatus::Running
            })
    }
}
