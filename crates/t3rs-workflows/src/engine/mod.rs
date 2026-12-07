//! Runs workflows: starts them, replays their bodies, and wakes them when what they wait for comes.
//!
//! A body is replayed from its start each time its run goes on. What a step did is kept in the
//! run's journal, so a replayed step gives what it gave before and does nothing again.

mod control;
mod run;
mod signals;
mod triggers;
mod views;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use chrono::{DateTime, FixedOffset, Utc};
use futures::FutureExt;
use tokio::sync::Notify;
use tokio::task::AbortHandle;

use crate::definition::{RunEnd, WorkflowDefinition};
use crate::error::{RunError, WorkflowError};
use crate::model::*;
use crate::services::{WorkflowAgents, WorkflowForge};
#[cfg(test)]
use crate::store::{RunFilter, SubjectFilter};
use crate::store::{RunStart, WorkflowStore};

pub use run::{all, Invoked, Retry, Run, StepContext, StepOptions, WaitOptions, Waited};
pub use signals::{answer_problem, SignalOptions, Signalled};

/// What a start came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub run_id: String,
    /// The key already had its run, which this start did not begin again.
    pub existing: bool,
}

#[derive(Default)]
struct Registry {
    by_tag: HashMap<String, Arc<WorkflowDefinition>>,
    latest: BTreeMap<String, Arc<WorkflowDefinition>>,
}

struct Flight {
    again: bool,
    abort: Option<AbortHandle>,
}

struct Inner {
    store: WorkflowStore,
    registry: RwLock<Registry>,
    forge: Option<Arc<dyn WorkflowForge>>,
    agents: Option<Arc<dyn WorkflowAgents>>,
    zone: FixedOffset,
    skipped_runs_kept: usize,
    flights: Mutex<HashMap<String, Flight>>,
    idle: Notify,
    hook_runs: Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>,
}

pub struct EngineOptions {
    pub forge: Option<Arc<dyn WorkflowForge>>,
    pub agents: Option<Arc<dyn WorkflowAgents>>,
    /// The offset daily triggers read their time of day in.
    pub zone: FixedOffset,
    pub skipped_runs_kept: usize,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            forge: None,
            agents: None,
            zone: FixedOffset::east_opt(0).expect("zero is an offset"),
            skipped_runs_kept: t3rs_contracts::DEFAULT_WORKFLOW_SKIPPED_RUNS_KEPT as usize,
        }
    }
}

#[derive(Clone)]
pub struct WorkflowEngine {
    inner: Arc<Inner>,
}

/// The id of the run a key of a workflow has: the same key, the same run.
pub fn run_id_of(workflow: &str, key: &str) -> String {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("{workflow}\n{key}").as_bytes(),
    )
    .to_string()
}

impl WorkflowEngine {
    pub fn new(store: WorkflowStore, options: EngineOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                registry: RwLock::default(),
                forge: options.forge,
                agents: options.agents,
                zone: options.zone,
                skipped_runs_kept: options.skipped_runs_kept,
                flights: Mutex::default(),
                idle: Notify::new(),
                hook_runs: Mutex::default(),
            }),
        }
    }

    pub fn store(&self) -> &WorkflowStore {
        &self.inner.store
    }

    fn now(&self) -> DateTime<Utc> {
        self.inner.store.clock().now()
    }

    fn flights(&self) -> MutexGuard<'_, HashMap<String, Flight>> {
        self.inner
            .flights
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Adds a workflow. Versions registered before stay, so their runs can finish.
    pub fn register(&self, definition: WorkflowDefinition) {
        let definition = Arc::new(definition);
        let mut registry = self
            .inner
            .registry
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .by_tag
            .insert(definition.engine_tag(), definition.clone());
        let newer = registry
            .latest
            .get(&definition.name)
            .is_none_or(|latest| latest.version <= definition.version);
        if newer {
            registry.latest.insert(definition.name.clone(), definition);
        }
    }

    /// Takes a workflow away. Runs of it pause when they next go on.
    pub fn unregister(&self, workflow: &str) {
        let mut registry = self
            .inner
            .registry
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.latest.remove(workflow);
        registry
            .by_tag
            .retain(|_, definition| definition.name != workflow);
    }

    pub(crate) fn latest(&self, workflow: &str) -> Option<Arc<WorkflowDefinition>> {
        self.inner
            .registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .latest
            .get(workflow)
            .cloned()
    }

    pub(crate) fn every_latest(&self) -> Vec<Arc<WorkflowDefinition>> {
        self.inner
            .registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .latest
            .values()
            .cloned()
            .collect()
    }

    pub(crate) fn by_tag(&self, tag: &str) -> Option<Arc<WorkflowDefinition>> {
        self.inner
            .registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .by_tag
            .get(tag)
            .cloned()
    }

    /// Starts the run `key` of a workflow, unless the key has had its run.
    pub fn start(
        &self,
        workflow: &str,
        key: &str,
        payload: Json,
        parent: Option<RunParent>,
    ) -> Result<Started, WorkflowError> {
        let definition = self
            .latest(workflow)
            .ok_or_else(|| WorkflowError::NotRegistered {
                workflow: workflow.to_owned(),
                version: None,
            })?;
        let store = &self.inner.store;
        if let Some(run) = store.run_by_key(workflow, key) {
            return Ok(Started {
                run_id: run.run_id,
                existing: true,
            });
        }
        let run_id = run_id_of(workflow, key);
        if store.run_pruned(workflow, key) {
            return Ok(Started {
                run_id,
                existing: true,
            });
        }
        definition.payload.check(&payload).map_err(|problem| {
            WorkflowError::input(format!(
                "The payload does not fit workflow \"{workflow}\": {problem}"
            ))
        })?;
        store.run_started(RunStart {
            run_id: run_id.clone(),
            workflow: workflow.to_owned(),
            version: definition.version,
            engine_tag: definition.engine_tag(),
            idempotency_key: key.to_owned(),
            input: payload,
            parent,
        });
        self.kick(&run_id);
        Ok(Started {
            run_id,
            existing: false,
        })
    }

    /// Has the run's body go on, now or as soon as the pass over it in flight is done.
    pub(crate) fn kick(&self, run_id: &str) {
        let mut flights = self.flights();
        if let Some(flight) = flights.get_mut(run_id) {
            flight.again = true;
            return;
        }
        let engine = self.clone();
        let id = run_id.to_owned();
        let task = tokio::spawn(async move {
            loop {
                engine.execute(&id).await;
                let mut flights = engine.flights();
                match flights.get_mut(&id) {
                    Some(flight) if flight.again => flight.again = false,
                    _ => {
                        flights.remove(&id);
                        break;
                    }
                }
            }
            engine.inner.idle.notify_waiters();
        });
        flights.insert(
            run_id.to_owned(),
            Flight {
                again: false,
                abort: Some(task.abort_handle()),
            },
        );
    }

    /// Does something beside the runs' bodies that [`settled`](Self::settled) waits for too.
    pub(crate) fn beside(&self, key: String, work: impl Future<Output = ()> + Send + 'static) {
        let mut flights = self.flights();
        if flights.contains_key(&key) {
            return;
        }
        let engine = self.clone();
        let id = key.clone();
        let task = tokio::spawn(async move {
            work.await;
            engine.flights().remove(&id);
            engine.inner.idle.notify_waiters();
        });
        flights.insert(
            key,
            Flight {
                again: false,
                abort: Some(task.abort_handle()),
            },
        );
    }

    pub(crate) fn abort(&self, run_id: &str) {
        if let Some(flight) = self.flights().remove(run_id) {
            if let Some(abort) = flight.abort {
                abort.abort();
            }
        }
        self.inner.idle.notify_waiters();
    }

    /// Returns once nothing is in flight: every run has ended or waits.
    pub async fn settled(&self) {
        loop {
            let idle = self.inner.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.flights().is_empty() {
                return;
            }
            idle.await;
        }
    }

    /// Goes on with every run that was going when the process before this one stopped.
    pub fn recover(&self) {
        let store = &self.inner.store;
        for status in [WorkflowRunStatus::Running, WorkflowRunStatus::Waiting] {
            for run in store.every_run(status) {
                self.kick(&run.run_id);
            }
        }
        for run in store.cancels_cut_short(crate::definition::END_STEP) {
            store.steps_cancelled(&run.run_id, crate::definition::END_STEP, &[], true);
        }
    }

    async fn execute(&self, run_id: &str) {
        let store = &self.inner.store;
        let Some(row) = store.run(run_id) else { return };
        if row.ended_at.is_some() || row.status == WorkflowRunStatus::Paused {
            return;
        }
        // A resumed run goes on when it has back every place its pause gave up.
        if store.places_returning(run_id) {
            return;
        }
        store.run_unheld(run_id);
        let Some(definition) = self.by_tag(&row.engine_tag) else {
            let detail = format!(
                "Workflow {} version {} is not registered.",
                row.workflow, row.version
            );
            store.run_paused(run_id, &detail, Some(true));
            self.give_places();
            return;
        };
        let input = row.input.clone().unwrap_or(Json::Null);
        let run = Run::new(self.clone(), &row);
        let body = {
            let definition = definition.clone();
            let input = input.clone();
            async move {
                match definition.concurrency {
                    Some(limit) => {
                        let pool = format!("workflow:{}", definition.name);
                        let body = definition.body.clone();
                        run.within_pool(&pool, limit, "run", move |run| body(run, input))
                            .await
                    }
                    None => (definition.body)(run, input).await,
                }
            }
        };
        let outcome = match AssertUnwindSafe(body).catch_unwind().await {
            Ok(outcome) => outcome,
            Err(_) => Err(RunError::Defect("The workflow's body panicked.".to_owned())),
        };
        match outcome {
            Ok(value) => match definition
                .returns
                .as_ref()
                .map(|schema| schema.check(&value))
            {
                Some(Err(problem)) => {
                    let detail =
                        format!("The result does not fit what the workflow returns: {problem}");
                    store.run_paused(run_id, &detail, Some(true));
                    self.give_places();
                }
                _ => {
                    self.finish(
                        &definition,
                        run_id,
                        input,
                        WorkflowRunStatus::Completed,
                        None,
                        Some(value),
                    )
                    .await
                }
            },
            Err(RunError::Stop { reason, skipped }) => {
                let status = if skipped {
                    WorkflowRunStatus::Skipped
                } else {
                    WorkflowRunStatus::Stopped
                };
                self.finish(&definition, run_id, input, status, Some(reason), None)
                    .await;
            }
            Err(RunError::Suspended) => {}
            Err(failed @ RunError::StepFailed { .. }) => {
                store.run_paused(run_id, &failed.to_string(), Some(false));
                self.give_places();
            }
            Err(RunError::Defect(problem)) => {
                // Resuming would only find the mistake again, so the sweep leaves it be.
                store.run_paused(run_id, &problem, Some(true));
                self.give_places();
            }
        }
    }

    async fn finish(
        &self,
        definition: &Arc<WorkflowDefinition>,
        run_id: &str,
        input: Json,
        status: WorkflowRunStatus,
        detail: Option<String>,
        result: Option<Json>,
    ) {
        let outcome = status.as_str().to_owned();
        if !self
            .inner
            .store
            .run_ended(run_id, status, detail.clone(), result)
        {
            return;
        }
        self.give_places();
        self.ended(run_id);
        let end = RunEnd {
            id: run_id.to_owned(),
            outcome,
            reason: detail,
        };
        self.clean_up(definition, input, end).await;
    }

    /// Lets in whoever there is room for, and has their runs go on.
    pub(crate) fn give_places(&self) {
        for place in self.inner.store.places_given() {
            self.kick(&place.run_id);
        }
    }
}
