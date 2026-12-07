//! Runs as clients are shown them.

use t3rs_contracts::{
    WorkflowCounts, WorkflowQuestion, WorkflowQuestionThread, WorkflowRun, WorkflowRunDetail,
    WorkflowRunsSnapshot, WorkflowRunsUnlisted, WorkflowStep, WorkflowSummary,
    WorkflowSummaryAsksItem,
};

use super::WorkflowEngine;
use crate::error::WorkflowError;
use crate::model::*;
use crate::store::{RunFilter, WAITING_LISTED};
use crate::triggers::trigger_text;

impl WorkflowEngine {
    fn run_views(&self, rows: Vec<RunRow>) -> Vec<WorkflowRun> {
        let ids: Vec<String> = rows.iter().map(|run| run.run_id.clone()).collect();
        let mut progress = self.inner.store.progress(&ids);
        rows.into_iter()
            .map(|run| {
                let retired = self
                    .latest(&run.workflow)
                    .is_none_or(|latest| latest.version != run.version);
                WorkflowRun {
                    resumes_at: self.resumes_at(&run),
                    progress: progress.remove(&run.run_id),
                    run_id: run.run_id,
                    workflow: run.workflow,
                    version: f64::from(run.version),
                    title: run.title,
                    status: run.status,
                    detail: run.detail,
                    result: run.result,
                    pauses: f64::from(run.pauses),
                    retired,
                    parent_run_id: run.parent_run_id,
                    parent_step: run.parent_wait,
                    tags: (!run.tags.is_empty()).then_some(run.tags),
                    subject: run.subject,
                    started_at: run.started_at,
                    updated_at: run.updated_at,
                    ended_at: run.ended_at,
                }
            })
            .collect()
    }

    fn question_views(&self, waits: Vec<WaitRow>) -> Vec<WorkflowQuestion> {
        let ids: Vec<String> = waits.iter().map(|wait| wait.run_id.clone()).collect();
        let threads = self.inner.store.latest_threads(&ids);
        waits
            .into_iter()
            .filter_map(|wait| {
                let request = wait.request?;
                Some(WorkflowQuestion {
                    kind: request
                        .get("kind")
                        .and_then(Json::as_str)
                        .map(str::to_owned),
                    thread: threads
                        .get(&wait.run_id)
                        .map(|(thread_id, environment_id)| WorkflowQuestionThread {
                            thread_id: thread_id.clone(),
                            environment_id: environment_id.clone(),
                        }),
                    run_id: wait.run_id,
                    name: wait.name,
                    request,
                    asked_at: wait.opened_at,
                })
            })
            .collect()
    }

    /// The registered workflows, each with what starts it.
    pub fn summaries(&self) -> Vec<WorkflowSummary> {
        self.every_latest()
            .into_iter()
            .map(|definition| WorkflowSummary {
                name: definition.name.clone(),
                version: f64::from(definition.version),
                triggers: definition.triggers.iter().map(trigger_text).collect(),
                asks: (!definition.asks.is_empty()).then(|| {
                    definition
                        .asks
                        .iter()
                        .map(|(kind, label)| WorkflowSummaryAsksItem {
                            kind: kind.clone(),
                            label: label.clone(),
                        })
                        .collect()
                }),
            })
            .collect()
    }

    pub fn list(&self, status: Option<WorkflowRunStatus>) -> Vec<WorkflowRun> {
        self.run_views(self.inner.store.runs(status))
    }

    pub fn list_where(&self, filter: &RunFilter) -> Vec<WorkflowRun> {
        self.run_views(self.inner.store.runs_where(filter))
    }

    pub fn questions(&self) -> Vec<WorkflowQuestion> {
        self.question_views(self.inner.store.requests(None))
    }

    pub fn counts(&self) -> WorkflowCounts {
        let counts = self.inner.store.counts();
        WorkflowCounts {
            needs_you: counts.needs_you as f64,
            active: counts.active as f64,
            total: counts.total as f64,
        }
    }

    /// Everything a client starts from: the workflows, the listed runs, and the open questions
    /// of those runs.
    pub fn snapshot(&self) -> WorkflowRunsSnapshot {
        let store = &self.inner.store;
        let runs = self.run_views(store.runs(None));
        let listed: Vec<String> = runs.iter().map(|run| run.run_id.clone()).collect();
        let questions = self.question_views(store.requests(Some(&listed)));
        let waiting = store.waiting_on_person();
        let listed_waiting = store.waiting_among(&listed).len();
        let unlisted =
            (waiting.runs > WAITING_LISTED.min(listed_waiting)).then(|| WorkflowRunsUnlisted {
                runs: waiting.runs.saturating_sub(listed_waiting) as f64,
                questions: waiting.questions.saturating_sub(questions.len()) as f64,
            });
        WorkflowRunsSnapshot {
            workflows: self.summaries(),
            runs,
            questions,
            definition: None,
            unlisted: unlisted.filter(|unlisted| unlisted.runs > 0.0 || unlisted.questions > 0.0),
        }
    }

    pub fn detail(&self, run_id: &str) -> Result<WorkflowRunDetail, WorkflowError> {
        let store = &self.inner.store;
        let row = store
            .run(run_id)
            .ok_or_else(|| WorkflowError::RunNotFound {
                run_id: run_id.to_owned(),
            })?;
        let run = self.run_views(vec![row]).remove(0);
        let steps = store
            .steps(run_id)
            .into_iter()
            .map(|StepView { step, ahead }| WorkflowStep {
                name: step.name,
                kind: step.kind,
                status: step.status,
                attempts: f64::from(step.attempts),
                detail: step.detail,
                thread_id: step.thread_id,
                environment_id: step.environment_id,
                result: step.result,
                said: step.said,
                ahead: ahead.map(f64::from),
                started_at: step.started_at,
                ended_at: step.ended_at,
            })
            .collect();
        let questions = self.question_views(store.requests(Some(&[run_id.to_owned()])));
        let children = self.run_views(store.children(run_id, false));
        Ok(WorkflowRunDetail {
            run,
            steps,
            references: store.references(run_id),
            questions: (!questions.is_empty()).then_some(questions),
            children: (!children.is_empty()).then_some(children),
        })
    }
}
