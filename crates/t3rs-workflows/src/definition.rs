//! A workflow as its author defines it: a name, a version, what starts it, and its body.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;

use crate::duration::{duration_of, DurationInput, Span};
use crate::engine::{Run, StepContext};
use crate::error::RunError;
use crate::model::Json;
use crate::schema::Schema;
use crate::triggers::{check_triggers, Trigger};

/// The name of a workflow's cleanup step, which no body step may take.
pub const END_STEP: &str = "onEnd";
/// Names starting with this are kept for the steps that queue for a place in a pool.
pub const PLACE_PREFIX: &str = "@pool:";

/// How a run ended, as its cleanup is told.
#[derive(Debug, Clone, PartialEq)]
pub struct RunEnd {
    pub id: String,
    /// `completed`, `stopped`, `skipped` or `cancelled`.
    pub outcome: String,
    pub reason: Option<String>,
}

pub type Body = Arc<dyn Fn(Run, Json) -> BoxFuture<'static, Result<Json, RunError>> + Send + Sync>;
pub type OnEnd =
    Arc<dyn Fn(StepContext, Json, RunEnd) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

#[derive(Clone)]
pub struct WorkflowDefinition {
    pub name: String,
    pub version: u32,
    pub payload: Schema,
    /// What the run's result must fit; anything, when not given.
    pub returns: Option<Schema>,
    /// How long a paused run rests before the sweep resumes it, for each pause in a row.
    pub resume_after: Vec<Duration>,
    pub triggers: Vec<Trigger>,
    /// Kinds of question the workflow asks, each with its label.
    pub asks: BTreeMap<String, String>,
    /// How many runs of the workflow go on at once.
    pub concurrency: Option<u32>,
    pub on_end: Option<OnEnd>,
    pub body: Body,
}

impl fmt::Debug for WorkflowDefinition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WorkflowDefinition({})", self.engine_tag())
    }
}

impl WorkflowDefinition {
    pub fn builder(name: impl Into<String>, version: u32) -> WorkflowBuilder {
        WorkflowBuilder {
            name: name.into(),
            version,
            payload: Schema::any(),
            returns: None,
            resume_after: None,
            triggers: Vec::new(),
            asks: BTreeMap::new(),
            concurrency: None,
            on_end: None,
        }
    }

    /// The name a version's runs are executed under.
    pub fn engine_tag(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }
}

pub struct WorkflowBuilder {
    name: String,
    version: u32,
    payload: Schema,
    returns: Option<Schema>,
    resume_after: Option<Vec<DurationInput>>,
    triggers: Vec<Trigger>,
    asks: BTreeMap<String, String>,
    concurrency: Option<i64>,
    on_end: Option<OnEnd>,
}

/// Refuses a limit that is not a whole number of places of 1 or more.
pub(crate) fn check_limit(what: &str, limit: i64) -> Result<u32, String> {
    u32::try_from(limit)
        .ok()
        .filter(|limit| *limit >= 1)
        .ok_or_else(|| {
            format!("{what} takes a whole number of places of 1 or more, as in {{ limit: 4 }}.")
        })
}

impl WorkflowBuilder {
    pub fn payload(mut self, schema: Schema) -> Self {
        self.payload = schema;
        self
    }
    pub fn returns(mut self, schema: Schema) -> Self {
        self.returns = Some(schema);
        self
    }
    pub fn resume_after<D: Into<DurationInput>>(
        mut self,
        rests: impl IntoIterator<Item = D>,
    ) -> Self {
        self.resume_after = Some(rests.into_iter().map(Into::into).collect());
        self
    }
    pub fn trigger(mut self, trigger: Trigger) -> Self {
        self.triggers.push(trigger);
        self
    }
    pub fn ask_kind(mut self, kind: impl Into<String>, label: impl Into<String>) -> Self {
        self.asks.insert(kind.into(), label.into());
        self
    }
    pub fn concurrency(mut self, limit: i64) -> Self {
        self.concurrency = Some(limit);
        self
    }
    pub fn on_end<F, Fut>(mut self, on_end: F) -> Self
    where
        F: Fn(StepContext, Json, RunEnd) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), String>> + Send + 'static,
    {
        self.on_end = Some(Arc::new(move |step, payload, end| {
            on_end(step, payload, end).boxed()
        }));
        self
    }

    /// The definition, or what is wrong with it. Checked here, where it is written, and not when
    /// a run first gets to it.
    pub fn build<F, Fut>(self, body: F) -> Result<WorkflowDefinition, String>
    where
        F: Fn(Run, Json) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Json, RunError>> + Send + 'static,
    {
        let name = self.name;
        let concurrency = match self.concurrency {
            Some(limit) => Some(check_limit(
                &format!("workflow(\"{name}\")'s concurrency"),
                limit,
            )?),
            None => None,
        };
        let rests = self
            .resume_after
            .unwrap_or_else(|| vec!["5 minutes".into(), "20 minutes".into(), "80 minutes".into()]);
        let mut resume_after = Vec::new();
        for rest in &rests {
            match duration_of(&format!("workflow(\"{name}\")'s resumeAfter"), rest)? {
                Span::Finite(rest) => resume_after.push(rest),
                // A rest without end is no resume at all, nor any after it.
                Span::Infinite => break,
            }
        }
        check_triggers(&name, &self.triggers)?;
        for (kind, label) in &self.asks {
            if kind.trim().is_empty() || label.trim().is_empty() {
                return Err(format!(
                    "workflow(\"{name}\")'s asks gives the kind \"{kind}\" no label. Each kind takes one, as in asks: {{ feature: \"Feature wanted?\" }}."
                ));
            }
        }
        Ok(WorkflowDefinition {
            name,
            version: self.version,
            payload: self.payload,
            returns: self.returns,
            resume_after,
            triggers: self.triggers,
            asks: self.asks,
            concurrency,
            on_end: self.on_end,
            body: Arc::new(move |run, payload| body(run, payload).boxed()),
        })
    }
}
