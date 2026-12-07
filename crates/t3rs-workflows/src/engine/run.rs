//! What a workflow's body does things through: steps, waits, sleeps, pools and other runs.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Duration as ChronoDuration;
use futures::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::json;

use super::{SignalOptions, Signalled, Started, WorkflowEngine};
use crate::definition::{check_limit, END_STEP, PLACE_PREFIX};
use crate::duration::{duration_of, DurationInput, Span};
use crate::error::{RunError, WorkflowError};
use crate::model::*;
use crate::schema::Schema;
use crate::store::{MailOutcome, WorkflowStore};

/// How often a failed step is tried again before its run pauses, and how long between tries.
#[derive(Debug, Clone, PartialEq)]
pub struct Retry {
    pub times: u32,
    pub delay: Duration,
    /// Each delay is the one before times this.
    pub factor: f64,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            times: 0,
            delay: Duration::ZERO,
            factor: 1.0,
        }
    }
}

impl Retry {
    pub fn times(times: u32) -> Self {
        Self {
            times,
            ..Self::default()
        }
    }
    pub fn exponential(times: u32, first: Duration) -> Self {
        Self {
            times,
            delay: first,
            factor: 2.0,
        }
    }
    pub(crate) fn delay_before(&self, retry: u32) -> Duration {
        self.delay.mul_f64(self.factor.powi(retry as i32).max(0.0))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StepOptions {
    pub retry: Retry,
    pub kind: WorkflowStepKind,
}

impl Default for StepOptions {
    fn default() -> Self {
        Self {
            retry: Retry::default(),
            kind: WorkflowStepKind::Step,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WaitOptions {
    /// What a value must look like to end the wait.
    pub schema: Schema,
    /// A name signals can be sent to without knowing the run.
    pub channel: Option<String>,
    /// The question, when the wait is one a person answers.
    pub request: Option<Json>,
    /// What outside the engine ends the wait: a pull request, or an agent's turn.
    pub watch: Option<Json>,
    pub timeout: Option<DurationInput>,
    pub kind: WorkflowStepKind,
}

impl Default for WaitOptions {
    fn default() -> Self {
        Self {
            schema: Schema::any(),
            channel: None,
            request: None,
            watch: None,
            timeout: None,
            kind: WorkflowStepKind::Wait,
        }
    }
}

/// How a wait ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Waited {
    Value(Json),
    TimedOut,
    Withdrawn(Withdrawn),
}

impl Waited {
    pub fn value(self) -> Option<Json> {
        match self {
            Self::Value(value) => Some(value),
            _ => None,
        }
    }
    fn to_json(&self) -> Json {
        match self {
            Self::Value(value) => json!({ "value": value }),
            Self::TimedOut => json!({ "timedOut": true }),
            Self::Withdrawn(withdrawn) => json!({ "withdrawn": withdrawn }),
        }
    }
    fn from_json(kept: &Json) -> Self {
        if let Some(withdrawn) = kept
            .get("withdrawn")
            .and_then(|kept| serde_json::from_value(kept.clone()).ok())
        {
            return Self::Withdrawn(withdrawn);
        }
        match kept.get("value") {
            Some(value) => Self::Value(value.clone()),
            None => Self::TimedOut,
        }
    }
}

/// How a run another run invoked ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Invoked {
    pub run_id: String,
    /// `completed`, `stopped`, `skipped` or `cancelled`.
    pub outcome: String,
    pub detail: Option<String>,
    pub result: Option<Json>,
}

/// What a step's work is given: where it is, and the ways it reports what it touches.
#[derive(Clone)]
pub struct StepContext {
    pub run_id: String,
    pub step: String,
    /// Which try at the step this is, from 1.
    pub attempt: u32,
    engine: WorkflowEngine,
    sent: Arc<Mutex<HashMap<String, u32>>>,
}

impl StepContext {
    pub(crate) fn new(engine: WorkflowEngine, run_id: &str, step: &str, attempt: u32) -> Self {
        Self {
            run_id: run_id.to_owned(),
            step: step.to_owned(),
            attempt,
            engine,
            sent: Arc::default(),
        }
    }
    pub fn store(&self) -> &WorkflowStore {
        self.engine.store()
    }
    pub fn engine(&self) -> &WorkflowEngine {
        &self.engine
    }
    /// Shows a line of what the step is doing.
    pub fn detail(&self, text: &str) {
        self.store()
            .step_detail(&self.run_id, &self.step, &detail_cut(text));
    }
    /// Notes the agent's turn the step works in, so a cancel can stop it.
    pub fn thread(&self, turn: &TurnRef) {
        self.store().step_thread(&self.run_id, &self.step, turn);
    }
    /// Notes an issue, pull request or the like the step touched.
    pub fn touched(&self, reference: &ReferenceNote) {
        self.store()
            .reference_noted(&self.run_id, Some(&self.step), reference);
    }
    /// Sends a signal under an id that a retry of the step sends again, so it arrives once.
    pub fn signal(&self, address: &SignalAddress, value: Json) -> Result<Signalled, WorkflowError> {
        let to = match address {
            SignalAddress::Wait { run_id, wait } => format!("run/{run_id}/{wait}"),
            SignalAddress::Channel { workflow, channel } => format!("key/{workflow}/{channel}"),
        };
        let nth = {
            let mut sent = self
                .sent
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let nth = sent.entry(to.clone()).or_insert(0);
            *nth += 1;
            *nth - 1
        };
        let id = format!("{}/{}/signal/{to}/{nth}", self.run_id, self.step);
        self.engine.signal(
            address,
            value,
            SignalOptions {
                id: Some(id),
                ..SignalOptions::default()
            },
        )
    }
    /// Starts a run nothing waits for. The same step starting the same key starts it once.
    pub fn start(
        &self,
        workflow: &str,
        key: &str,
        payload: Json,
    ) -> Result<Started, WorkflowError> {
        self.engine.start(workflow, key, payload, None)
    }
    pub async fn cancel(&self, run_id: &str, reason: Option<&str>) -> Result<bool, WorkflowError> {
        self.engine.cancel(run_id, reason, Some(&self.run_id)).await
    }
}

#[derive(Default)]
struct Shared {
    names: Mutex<HashSet<String>>,
}

#[derive(Clone)]
pub struct Run {
    engine: WorkflowEngine,
    run_id: Arc<str>,
    workflow: Arc<str>,
    key: Arc<str>,
    shared: Arc<Shared>,
    /// The pools this part of the body is inside.
    pools: Arc<Vec<String>>,
}

/// Does every part, and gives all their results. Parts that wait leave the others to finish
/// first, so no step is cut off half done.
pub async fn all<T>(parts: Vec<BoxFuture<'_, Result<T, RunError>>>) -> Result<Vec<T>, RunError> {
    let mut done = Vec::new();
    let mut waits = false;
    let mut failed = None;
    for result in futures::future::join_all(parts).await {
        match result {
            Ok(value) => done.push(value),
            Err(RunError::Suspended) => waits = true,
            Err(other) => failed = failed.or(Some(other)),
        }
    }
    match failed {
        Some(failed) => Err(failed),
        None if waits => Err(RunError::Suspended),
        None => Ok(done),
    }
}

fn defect<T>(problem: String) -> Result<T, RunError> {
    Err(RunError::Defect(problem))
}

impl Run {
    pub(crate) fn new(engine: WorkflowEngine, row: &RunRow) -> Self {
        Self {
            engine,
            run_id: row.run_id.as_str().into(),
            workflow: row.workflow.as_str().into(),
            key: row.idempotency_key.as_str().into(),
            shared: Arc::default(),
            pools: Arc::default(),
        }
    }

    pub fn id(&self) -> &str {
        &self.run_id
    }
    pub fn workflow(&self) -> &str {
        &self.workflow
    }
    /// The key the run was started under.
    pub fn key(&self) -> &str {
        &self.key
    }
    fn store(&self) -> &WorkflowStore {
        self.engine.store()
    }

    /// Takes a name for a step. A run's steps are told apart by name, so each has its own.
    fn claim(&self, name: &str, internal: bool) -> Result<(), RunError> {
        if name == END_STEP && !internal {
            return defect(format!(
                "\"{END_STEP}\" is the name of the workflow's cleanup. Give the step another name."
            ));
        }
        if name.starts_with(PLACE_PREFIX) && !internal {
            return defect(format!(
                "Step names starting with \"{PLACE_PREFIX}\" are kept for pools. Give the step \"{name}\" another name."
            ));
        }
        let mut names = self
            .shared
            .names
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !names.insert(name.to_owned()) {
            return defect(format!(
                "Two steps of this run are named \"{name}\". Each step needs a name of its own, such as \"{name}-2\"."
            ));
        }
        Ok(())
    }

    async fn journaled<F, Fut>(
        &self,
        name: &str,
        options: StepOptions,
        mut work: F,
    ) -> Result<Result<Json, String>, RunError>
    where
        F: FnMut(StepContext) -> Fut,
        Fut: Future<Output = Result<Json, String>>,
    {
        self.claim(name, false)?;
        let store = self.store();
        if let Some(kept) = store.journal_activity(&self.run_id, name) {
            return Ok(match kept.get("failed").and_then(Json::as_str) {
                Some(reason) => Err(reason.to_owned()),
                None => Ok(kept.get("ok").cloned().unwrap_or(Json::Null)),
            });
        }
        store.run_status(&self.run_id, WorkflowRunStatus::Running, None);
        let mut retried = 0;
        loop {
            let attempt = store.step_started(&self.run_id, name, options.kind.clone());
            let context = StepContext::new(self.engine.clone(), &self.run_id, name, attempt);
            match work(context).await {
                Ok(value) => {
                    store.journal_record(&self.run_id, name, json!({ "ok": value }));
                    store.step_result(&self.run_id, name, &value, None);
                    store.step_ended(&self.run_id, name, WorkflowStepStatus::Completed, None);
                    return Ok(Ok(value));
                }
                Err(reason) => {
                    store.step_ended(
                        &self.run_id,
                        name,
                        WorkflowStepStatus::Failed,
                        Some(&reason),
                    );
                    if retried >= options.retry.times {
                        return Ok(Err(reason));
                    }
                    tokio::time::sleep(options.retry.delay_before(retried)).await;
                    retried += 1;
                }
            }
        }
    }

    fn decode<T: DeserializeOwned>(name: &str, value: Json) -> Result<T, RunError> {
        serde_json::from_value(value).map_err(|error| {
            RunError::Defect(format!(
                "Step \"{name}\" kept a result its code no longer reads: {error}"
            ))
        })
    }

    fn encode<T: Serialize>(value: T) -> Result<Json, String> {
        serde_json::to_value(value).map_err(|error| format!("The result cannot be kept: {error}"))
    }

    /// Does `work` once for the run and keeps what it gave. If it fails after its retries, the
    /// run pauses until it is resumed, and then tries the step again.
    pub async fn step<T, F, Fut>(&self, name: &str, work: F) -> Result<T, RunError>
    where
        T: Serialize + DeserializeOwned,
        F: FnMut(StepContext) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        self.step_with(name, StepOptions::default(), work).await
    }

    pub async fn step_with<T, F, Fut>(
        &self,
        name: &str,
        options: StepOptions,
        mut work: F,
    ) -> Result<T, RunError>
    where
        T: Serialize + DeserializeOwned,
        F: FnMut(StepContext) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        let done = self
            .journaled(name, options, |context| {
                let work = work(context);
                async move { Self::encode(work.await?) }
            })
            .await?;
        match done {
            Ok(value) => Self::decode(name, value),
            Err(reason) => Err(RunError::StepFailed {
                step: name.to_owned(),
                reason,
            }),
        }
    }

    /// A step whose failure the body handles: the failure is kept as the step's outcome, and the
    /// run goes on.
    pub async fn try_step<T, F, Fut>(
        &self,
        name: &str,
        options: StepOptions,
        mut work: F,
    ) -> Result<Result<T, String>, RunError>
    where
        T: Serialize + DeserializeOwned,
        F: FnMut(StepContext) -> Fut,
        Fut: Future<Output = Result<T, String>>,
    {
        let done = self
            .journaled(name, options, |context| {
                let work = work(context);
                async move { Self::encode(work.await?) }
            })
            .await?;
        match done {
            Ok(value) => Ok(Ok(Self::decode(name, value)?)),
            Err(reason) => {
                self.store()
                    .journal_record(&self.run_id, name, json!({ "failed": reason }));
                Ok(Err(reason))
            }
        }
    }

    /// Waits until `duration` has passed, however long the process is down meanwhile.
    pub async fn sleep(
        &self,
        name: &str,
        duration: impl Into<DurationInput>,
    ) -> Result<(), RunError> {
        let options = WaitOptions {
            schema: Schema::any(),
            timeout: Some(duration.into()),
            kind: WorkflowStepKind::Sleep,
            ..WaitOptions::default()
        };
        self.wait(name, options).await.map(|_| ())
    }

    /// Asks a person, and waits for the answer.
    pub async fn ask(&self, name: &str, request: Json, schema: Schema) -> Result<Waited, RunError> {
        let options = WaitOptions {
            schema,
            request: Some(request),
            kind: WorkflowStepKind::Ask,
            ..WaitOptions::default()
        };
        self.wait(name, options).await
    }

    /// Waits for a signal that fits, or for the timeout.
    pub async fn wait(&self, name: &str, options: WaitOptions) -> Result<Waited, RunError> {
        self.claim(name, false)?;
        self.wait_claimed(name, options).await
    }

    async fn wait_claimed(&self, name: &str, options: WaitOptions) -> Result<Waited, RunError> {
        let store = self.store();
        let run_id: &str = &self.run_id;
        if let Some(kept) = store.journal_activity(run_id, name) {
            return Ok(Waited::from_json(&kept));
        }
        let deadline = match &options.timeout {
            None => None,
            Some(timeout) => match duration_of(&format!("wait(\"{name}\")'s timeout"), timeout) {
                Err(problem) => return defect(problem),
                Ok(Span::Infinite) => None,
                Ok(Span::Finite(span)) => {
                    let span = ChronoDuration::from_std(span).unwrap_or(ChronoDuration::MAX);
                    Some(iso(store.clock().now() + span))
                }
            },
        };
        let reopened_key = format!("{name}/reopened");
        loop {
            let reopened = store
                .journal_activity(run_id, &reopened_key)
                .and_then(|kept| kept.as_u64())
                .unwrap_or(0);
            let token = format!("{name}#{reopened}");
            if let Some(woke) = store.journal_wake(run_id, &token) {
                let waited = match woke {
                    Woke {
                        withdrawn: Some(withdrawn),
                        ..
                    } => Waited::Withdrawn(withdrawn),
                    Woke { expired: true, .. } => Waited::TimedOut,
                    Woke { value, .. } => match options.schema.check(&value) {
                        Ok(()) => Waited::Value(value),
                        Err(problem) => {
                            // The wait opens again for a value that fits.
                            store.journal_record(run_id, &reopened_key, json!(reopened + 1));
                            store.wait_reopened(run_id, name, &format!("{name}#{}", reopened + 1));
                            store.step_detail(
                                run_id,
                                name,
                                &detail_cut(&format!("Not what was waited for: {problem}")),
                            );
                            continue;
                        }
                    },
                };
                store.journal_record(run_id, name, waited.to_json());
                store.wait_closed(run_id, name);
                if let Waited::Value(value) = &waited {
                    store.step_result(run_id, name, value, None);
                }
                let detail = match &waited {
                    Waited::Value(_) => None,
                    Waited::TimedOut if options.kind == WorkflowStepKind::Sleep => None,
                    Waited::TimedOut => Some("timed out"),
                    Waited::Withdrawn(_) => Some("withdrawn"),
                };
                store.step_ended(run_id, name, WorkflowStepStatus::Completed, detail);
                store.run_resumed(run_id);
                return Ok(waited);
            }
            match store.wait_row(run_id, name) {
                None => {
                    store.step_started(run_id, name, options.kind.clone());
                    store.wait_opened(WaitOpen {
                        run_id: run_id.to_owned(),
                        name: name.to_owned(),
                        workflow: self.workflow.to_string(),
                        token: token.clone(),
                        key: options.channel.clone(),
                        schema: options.schema.json().clone(),
                        request: options.request.clone(),
                        watch: options.watch.clone(),
                        deadline: deadline.clone(),
                    });
                }
                // Claimed, and the process stopped before the wake reached the journal.
                Some(WaitRow {
                    woke: Some(woke),
                    token: claimed,
                    ..
                }) if claimed == token => {
                    store.journal_woken(run_id, &token, woke);
                    continue;
                }
                Some(_) => {}
            }
            // A signal that came before the wait opened was kept for it.
            let mut addresses = vec![SignalAddress::Wait {
                run_id: run_id.to_owned(),
                wait: name.to_owned(),
            }];
            if let Some(channel) = &options.channel {
                addresses.push(SignalAddress::Channel {
                    workflow: self.workflow.to_string(),
                    channel: channel.clone(),
                });
            }
            let mut passed = Vec::new();
            let mut delivered = false;
            while let Some(mail) = store.mail_next(&addresses, &passed) {
                let woke = Woke {
                    expired: false,
                    value: mail.value.clone(),
                    withdrawn: None,
                };
                match store.mail_deliver(&mail.signal_id, run_id, name, &woke) {
                    MailOutcome::Delivered => {
                        store.journal_woken(run_id, &token, woke);
                        delivered = true;
                        break;
                    }
                    MailOutcome::Claimed => break,
                    MailOutcome::Gone => passed.push(mail.signal_id),
                }
            }
            if delivered {
                continue;
            }
            if let Some(Woke { .. }) = store.wait_row(run_id, name).and_then(|row| row.woke) {
                continue;
            }
            store.run_resumed(run_id);
            if options.watch.is_some() {
                self.engine.watch_turn(run_id, name);
            }
            return Err(RunError::Suspended);
        }
    }

    /// Starts another workflow's run and waits for it to end.
    pub async fn invoke(
        &self,
        name: &str,
        workflow: &str,
        payload: Json,
    ) -> Result<Invoked, RunError> {
        self.claim(name, false)?;
        let key = format!("{}/{name}", self.run_id);
        let child = match self.store().journal_activity(&self.run_id, name) {
            Some(_) => super::run_id_of(workflow, &key),
            None => {
                let parent = RunParent {
                    run_id: self.run_id.to_string(),
                    wait: name.to_owned(),
                };
                match self.engine.start(workflow, &key, payload, Some(parent)) {
                    Ok(started) => started.run_id,
                    Err(refused) => {
                        return Err(RunError::StepFailed {
                            step: name.to_owned(),
                            reason: refused.to_string(),
                        })
                    }
                }
            }
        };
        let waited = self.wait_claimed(name, WaitOptions::default()).await?;
        let ended = waited.value().unwrap_or(Json::Null);
        Ok(Invoked {
            run_id: child,
            outcome: ended
                .get("outcome")
                .and_then(Json::as_str)
                .unwrap_or("cancelled")
                .to_owned(),
            detail: ended
                .get("detail")
                .and_then(Json::as_str)
                .map(str::to_owned),
            result: ended
                .get("result")
                .filter(|result| !result.is_null())
                .cloned(),
        })
    }

    /// Does `work` holding one of the `limit` places of a pool, waiting in line for it if all
    /// are taken. `name` tells apart the times one run enters the same pool.
    pub async fn within<T, F, Fut>(
        &self,
        pool: &str,
        limit: i64,
        name: &str,
        work: F,
    ) -> Result<T, RunError>
    where
        F: FnOnce(Run) -> Fut,
        Fut: Future<Output = Result<T, RunError>>,
    {
        let size = check_limit(&format!("within(\"{pool}\")"), limit).map_err(RunError::Defect)?;
        self.within_pool(pool, size, name, work).await
    }

    pub(crate) async fn within_pool<T, F, Fut>(
        &self,
        pool: &str,
        size: u32,
        name: &str,
        work: F,
    ) -> Result<T, RunError>
    where
        F: FnOnce(Run) -> Fut,
        Fut: Future<Output = Result<T, RunError>>,
    {
        if self.pools.iter().any(|held| held == pool) {
            return defect(format!(
                "within(\"{pool}\") is inside another within(\"{pool}\"), and would wait for the place it already holds."
            ));
        }
        let step = format!("{PLACE_PREFIX}{pool}:{name}");
        self.claim(&step, true)?;
        let store = self.store();
        let run_id: &str = &self.run_id;
        let left_key = format!("{step}/left");
        let held_key = format!("{step}/held");
        let left = store.journal_activity(run_id, &left_key).is_some();
        if !left {
            if store
                .journal_activity(run_id, &format!("{step}/asked"))
                .is_none()
            {
                store.step_started(run_id, &step, WorkflowStepKind::Queue);
                store.step_detail(run_id, &step, pool);
                store.journal_record(run_id, &format!("{step}/asked"), Json::Bool(true));
            }
            let asked = store.place_asked(run_id, &step, pool, size);
            for given in &asked.given {
                self.engine.kick(&given.run_id);
            }
            if !asked.held {
                store.run_resumed(run_id);
                return Err(RunError::Suspended);
            }
            if store.journal_activity(run_id, &held_key).is_none() {
                store.journal_record(run_id, &held_key, Json::Bool(true));
                store.step_ended(run_id, &step, WorkflowStepStatus::Completed, Some(pool));
                store.run_resumed(run_id);
            }
        }
        let mut pools = self.pools.as_ref().clone();
        pools.push(pool.to_owned());
        let inside = Run {
            pools: Arc::new(pools),
            ..self.clone()
        };
        let result = work(inside).await;
        // A run that waits or pauses inside keeps its claim on the place.
        let leaves = !matches!(
            result,
            Err(RunError::Suspended | RunError::StepFailed { .. } | RunError::Defect(_))
        );
        if leaves && !left {
            store.journal_record(run_id, &left_key, Json::Bool(true));
            store.place_left(run_id, &step);
            self.engine.give_places();
        }
        result
    }

    /// What lists call the run.
    pub fn title(&self, title: &str) {
        self.store().run_title(&self.run_id, title);
    }
    pub fn tags(&self, tags: &[&str]) {
        let mut kept: Vec<String> = Vec::new();
        for tag in tags
            .iter()
            .map(|tag| tag.trim())
            .filter(|tag| !tag.is_empty())
        {
            if !kept.iter().any(|other| other == tag) {
                kept.push(tag.to_owned());
            }
        }
        self.store().run_tags(&self.run_id, kept);
    }
    /// What the run is about: the issue or pull request it works on.
    pub fn subject(&self, subject: ReferenceNote) {
        self.store().run_subject(&self.run_id, subject);
    }
}
