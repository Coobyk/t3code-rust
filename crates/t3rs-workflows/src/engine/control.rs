//! Cancelling and resuming runs, their cleanup, and the sweep that keeps everything moving.

use std::sync::Arc;
use std::time::Duration;

use chrono::Duration as ChronoDuration;
use serde_json::json;

use super::{StepContext, WorkflowEngine};
use crate::definition::{RunEnd, WorkflowDefinition, END_STEP};
use crate::error::WorkflowError;
use crate::model::*;

/// How often the sweep is to be run.
pub const SWEEP_EVERY: Duration = Duration::from_secs(15);
/// Tries at a cleanup straight after the run ends, with a pause between them that doubles.
const END_RETRIES: u32 = 3;
const END_FIRST_DELAY: Duration = Duration::from_secs(2);
/// Rounds of tries at a cancelled run's cleanup, and the rest before each round after the first.
const END_ROUNDS: u32 = 5;
const END_RESTS_MINUTES: [i64; 4] = [5, 20, 80, 300];
const PRUNED_AFTER_MINUTES: i64 = 60;
const PRUNE_BATCH: usize = 100;
const SKIPPED_PRUNE_BATCH: usize = 500;

impl WorkflowEngine {
    /// Ends a run where it is, with the runs it invoked. False when it had ended already.
    pub async fn cancel(
        &self,
        run_id: &str,
        reason: Option<&str>,
        by_run: Option<&str>,
    ) -> Result<bool, WorkflowError> {
        let store = &self.inner.store;
        if by_run == Some(run_id) {
            return Err(WorkflowError::input(
                "A run cannot cancel itself. End it from its body with `stop`.",
            ));
        }
        let Some(run) = store.run(run_id) else {
            return Err(WorkflowError::RunNotFound {
                run_id: run_id.to_owned(),
            });
        };
        if !store.run_ended(
            run_id,
            WorkflowRunStatus::Cancelled,
            reason.map(detail_cut),
            None,
        ) {
            return Ok(false);
        }
        // The run and every run under it, each cancelled before the runs it invoked.
        let mut cancelled = vec![run];
        let mut next = 0;
        while next < cancelled.len() {
            for child in store.children(&cancelled[next].run_id, true) {
                // The run that asked for the cancel is not ended from under itself.
                if by_run == Some(child.run_id.as_str()) {
                    continue;
                }
                if store.run_ended(
                    &child.run_id,
                    WorkflowRunStatus::Cancelled,
                    Some("parent cancelled".to_owned()),
                    None,
                ) {
                    cancelled.push(child);
                }
            }
            next += 1;
        }
        for run in &cancelled {
            self.abort(&run.run_id);
            store.steps_cancelled(&run.run_id, END_STEP, &[], false);
        }
        for run in &cancelled {
            self.stop_agents(&run.run_id).await;
        }
        self.give_places();
        for run in cancelled {
            self.ended(&run.run_id);
            if let Some(definition) = self.by_tag(&run.engine_tag) {
                let end = RunEnd {
                    id: run.run_id.clone(),
                    outcome: WorkflowRunStatus::Cancelled.as_str().to_owned(),
                    reason: store.run(&run.run_id).and_then(|run| run.detail),
                };
                let engine = self.clone();
                let input = run.input.unwrap_or(Json::Null);
                self.beside(format!("{}/{END_STEP}", run.run_id), async move {
                    engine.clean_up(&definition, input, end).await;
                });
            }
        }
        Ok(true)
    }

    /// Stops the agents' turns a cancelled run's steps wait on, and closes those steps.
    async fn stop_agents(&self, run_id: &str) {
        let store = &self.inner.store;
        let turns = store.running_threads(run_id);
        let mut stopped = Vec::new();
        for (step, turn) in turns {
            let ended = match &self.inner.agents {
                None => true,
                Some(agents) => match agents.interrupt(&turn).await {
                    Ok(()) => true,
                    // Asking again would not help, so the step is closed as it is.
                    Err(refused) => refused.is_final,
                },
            };
            if ended {
                stopped.push((step, turn));
            }
        }
        store.steps_cancelled(run_id, END_STEP, &stopped, true);
    }

    /// Has a paused run go on. False when it was not paused.
    pub fn resume(&self, run_id: &str) -> Result<bool, WorkflowError> {
        let store = &self.inner.store;
        if store.run(run_id).is_none() {
            return Err(WorkflowError::RunNotFound {
                run_id: run_id.to_owned(),
            });
        }
        if !store.run_unpaused(run_id, None) {
            return Ok(false);
        }
        self.resumed(run_id);
        Ok(true)
    }

    fn resumed(&self, run_id: &str) {
        // It takes back the places its pause gave up before it goes on.
        self.inner.store.places_back(run_id);
        self.give_places();
        self.kick(run_id);
    }

    /// Runs the workflow's cleanup for a run that ended, trying again a few times if it fails.
    pub(crate) async fn clean_up(
        &self,
        definition: &Arc<WorkflowDefinition>,
        input: Json,
        end: RunEnd,
    ) {
        let Some(on_end) = definition.on_end.clone() else {
            return;
        };
        let store = &self.inner.store;
        let run_id = end.id.clone();
        if store.journal_activity(&run_id, END_STEP).is_some() {
            return;
        }
        for retried in 0..=END_RETRIES {
            let attempt = store.step_started(&run_id, END_STEP, WorkflowStepKind::Step);
            let context = StepContext::new(self.clone(), &run_id, END_STEP, attempt);
            match on_end(context, input.clone(), end.clone()).await {
                Ok(()) => {
                    store.journal_record(&run_id, END_STEP, json!({ "ok": null }));
                    store.step_ended(&run_id, END_STEP, WorkflowStepStatus::Completed, None);
                    return;
                }
                Err(reason) => {
                    store.step_ended(&run_id, END_STEP, WorkflowStepStatus::Failed, Some(&reason));
                    if retried < END_RETRIES {
                        tokio::time::sleep(END_FIRST_DELAY * 2u32.pow(retried)).await;
                    }
                }
            }
        }
    }

    /// When a paused run resumes by itself, if it does.
    pub(crate) fn resumes_at(&self, run: &RunRow) -> Option<String> {
        if run.status != WorkflowRunStatus::Paused || run.held || run.ended_at.is_some() {
            return None;
        }
        let definition = self.by_tag(&run.engine_tag)?;
        let rest = definition
            .resume_after
            .get(run.pauses.checked_sub(1)? as usize)?;
        let paused_at = parse_iso(&run.updated_at)?;
        Some(iso(
            paused_at.checked_add_signed(ChronoDuration::from_std(*rest).ok()?)?
        ))
    }

    /// One pass over everything time moves: deadlines, wakes a crash swallowed, paused runs due
    /// to resume, cleanups to retry, old journals, and the triggers.
    pub async fn sweep(&self) {
        let store = &self.inner.store;
        let now = iso(self.now());
        store.mail_expire();

        for wait in store.waits_past_deadline() {
            let woke = Woke {
                expired: true,
                value: Json::Null,
                withdrawn: None,
            };
            if store.wait_signalled(&wait.run_id, &wait.name, &woke, None) {
                self.deliver(&wait, woke);
            }
        }
        for wait in store.waits_to_wake() {
            if let Some(woke) = wait.woke.clone() {
                self.deliver(&wait, woke);
            }
        }
        for place in store.places_unwoken() {
            self.kick(&place.run_id);
        }
        self.give_places();

        for run in store.every_run(WorkflowRunStatus::Paused) {
            let due = self.resumes_at(&run).is_some_and(|at| at <= now);
            if due && store.run_unpaused(&run.run_id, Some((run.pauses, &run.updated_at))) {
                self.resumed(&run.run_id);
            }
        }

        for child in store.untold() {
            self.ended(&child.run_id);
        }
        for orphan in store.orphans() {
            let _ = self
                .cancel(&orphan.run_id, Some("parent cancelled"), None)
                .await;
        }
        for run in store.cancels_cut_short(END_STEP) {
            if !self.flights().contains_key(&run.run_id) {
                self.stop_agents(&run.run_id).await;
            }
        }

        for (run, tries, last) in store.runs_to_end(END_STEP, END_ROUNDS * (END_RETRIES + 1)) {
            let Some(definition) = self.by_tag(&run.engine_tag) else {
                continue;
            };
            if definition.on_end.is_none() || !store.cancel_stop_ready(&run.run_id) {
                continue;
            }
            let round = (tries / (END_RETRIES + 1)) as usize;
            let due = match (round, last.as_deref().and_then(parse_iso)) {
                (0, _) | (_, None) => true,
                (round, Some(last)) => {
                    let rest = END_RESTS_MINUTES[(round - 1).min(END_RESTS_MINUTES.len() - 1)];
                    iso(last + ChronoDuration::minutes(rest)) <= now
                }
            };
            if !due {
                continue;
            }
            let end = RunEnd {
                id: run.run_id.clone(),
                outcome: WorkflowRunStatus::Cancelled.as_str().to_owned(),
                reason: run.detail.clone(),
            };
            let engine = self.clone();
            let input = run.input.clone().unwrap_or(Json::Null);
            self.beside(format!("{}/{END_STEP}", run.run_id), async move {
                engine.clean_up(&definition, input, end).await;
            });
        }

        let before = iso(self.now() - ChronoDuration::minutes(PRUNED_AFTER_MINUTES));
        for run in store.prunable(&before, PRUNE_BATCH) {
            // A cancelled run's cleanup still reads its journal.
            let cleaning = self
                .flights()
                .contains_key(&format!("{}/{END_STEP}", run.run_id));
            if !cleaning {
                store.engine_pruned(&run.run_id);
            }
        }
        store.prune_skipped(self.inner.skipped_runs_kept, SKIPPED_PRUNE_BATCH);

        self.fire_due();
        self.look().await;
        self.look_at_watches().await;
    }

    /// Sweeps every [`SWEEP_EVERY`] until dropped.
    pub async fn run_sweeps(&self) {
        self.recover();
        let mut every = tokio::time::interval(SWEEP_EVERY);
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            every.tick().await;
            self.sweep().await;
        }
    }
}
