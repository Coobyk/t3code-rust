//! The rows a workflow's durable state is kept in, and the values that pass between them.

use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
pub use t3rs_contracts::{
    WorkflowRunReference, WorkflowRunReferenceOrigin, WorkflowRunStatus, WorkflowRunSubject,
    WorkflowStepKind, WorkflowStepStatus,
};

pub type Json = serde_json::Value;

/// The time, which tests set by hand.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::<Utc>::from(std::time::SystemTime::now())
    }
}
pub type SharedClock = Arc<dyn Clock>;

/// Times are kept as ISO text with milliseconds, which compares as the times do.
pub fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}
pub fn parse_iso(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// Where a signal goes: one wait of one run, or whichever wait is oldest on a channel.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SignalAddress {
    Wait {
        #[serde(rename = "runId")]
        run_id: String,
        wait: String,
    },
    Channel {
        workflow: String,
        channel: String,
    },
}

impl SignalAddress {
    pub fn wait(run_id: impl Into<String>, wait: impl Into<String>) -> Self {
        Self::Wait {
            run_id: run_id.into(),
            wait: wait.into(),
        }
    }
    pub fn channel(workflow: impl Into<String>, channel: impl Into<String>) -> Self {
        Self::Channel {
            workflow: workflow.into(),
            channel: channel.into(),
        }
    }
}

/// Who sent a signal and when it came.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct SignalSender {
    #[serde(
        rename = "answeredBy",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub answered_by: Option<String>,
    #[serde(
        rename = "answeredBySession",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub answered_by_session: Option<String>,
    #[serde(rename = "answeredAt")]
    pub answered_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Withdrawn {
    pub by: String,
    pub reason: Option<String>,
}

/// What ended a wait.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Woke {
    pub expired: bool,
    pub value: Json,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawn: Option<Withdrawn>,
}

impl Woke {
    pub fn value(value: Json) -> Self {
        Self {
            expired: false,
            value,
            withdrawn: None,
        }
    }
    pub fn expired() -> Self {
        Self {
            expired: true,
            value: Json::Null,
            withdrawn: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunParent {
    pub run_id: String,
    pub wait: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRow {
    /// Insertion order, which breaks ties between runs started in one moment.
    pub seq: u64,
    pub run_id: String,
    pub workflow: String,
    pub idempotency_key: String,
    pub version: u32,
    pub engine_tag: String,
    pub title: String,
    pub tags: Vec<String>,
    pub subject: Option<WorkflowRunSubject>,
    pub status: WorkflowRunStatus,
    pub detail: Option<String>,
    pub input: Option<Json>,
    pub result: Option<Json>,
    pub parent_run_id: Option<String>,
    pub parent_wait: Option<String>,
    pub pauses: u32,
    pub held: bool,
    pub started_at: String,
    pub updated_at: String,
    pub ended_at: Option<String>,
    pub engine_pruned_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepRow {
    pub seq: u64,
    pub run_id: String,
    pub name: String,
    pub kind: WorkflowStepKind,
    pub status: WorkflowStepStatus,
    pub attempts: u32,
    pub detail: Option<String>,
    pub thread_id: Option<String>,
    pub environment_id: Option<String>,
    pub turn_id: Option<String>,
    pub result: Option<Json>,
    pub said: Option<String>,
    pub started_at: String,
    pub ended_at: Option<String>,
}

/// A step as a run's detail shows it, with how many are ahead of a queued one.
#[derive(Debug, Clone, PartialEq)]
pub struct StepView {
    pub step: StepRow,
    pub ahead: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitRow {
    pub seq: u64,
    pub run_id: String,
    pub name: String,
    pub workflow: String,
    pub token: String,
    pub key: Option<String>,
    pub schema: Json,
    pub request: Option<Json>,
    pub watch: Option<Json>,
    pub deadline: Option<String>,
    pub opened_at: String,
    pub signalled_at: Option<String>,
    pub woke: Option<Woke>,
}

/// A wait about to be opened.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitOpen {
    pub run_id: String,
    pub name: String,
    pub workflow: String,
    pub token: String,
    pub key: Option<String>,
    pub schema: Json,
    pub request: Option<Json>,
    pub watch: Option<Json>,
    pub deadline: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaceState {
    /// Waiting for room in the pool.
    Queued,
    Held,
    /// Given up by a paused run, which takes it back before anyone queued.
    Away,
    /// Wanted back by a resumed run.
    Returning,
    /// Given back, until the resume it was given back for reaches the engine.
    Back,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaceRow {
    pub seq: u64,
    pub pool: String,
    pub size: u32,
    pub run_id: String,
    pub name: String,
    pub state: PlaceState,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MailRow {
    pub seq: u64,
    pub signal_id: String,
    pub address: SignalAddress,
    pub value: Json,
    pub expires_at: String,
    pub sender: Option<SignalSender>,
}

/// An agent's turn a running step waits on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnRef {
    pub thread_id: String,
    pub environment: Option<String>,
    pub turn_id: Option<String>,
}

/// A transition of a run, told to whoever listens for milestones.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkflowMilestone {
    pub id: String,
    #[serde(rename = "occurredAt")]
    pub occurred_at: String,
    #[serde(rename = "workflowRunId")]
    pub workflow_run_id: String,
    pub workflow: String,
    #[serde(rename = "runTitle")]
    pub run_title: String,
    #[serde(rename = "parentWorkflowRunId")]
    pub parent_workflow_run_id: Option<String>,
    /// The milestone's own fields, `type` among them.
    #[serde(flatten)]
    pub news: serde_json::Map<String, Json>,
}

/// Something a run touched, as a step reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceNote {
    pub kind: String,
    pub key: String,
    pub address: Json,
    pub title: String,
    pub url: Option<String>,
    pub state: Option<String>,
}

/// Cuts text to `kept` UTF-16 units without splitting a character.
pub fn cut_units(text: &str, kept: usize) -> &str {
    let mut units = 0;
    for (index, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > kept {
            return &text[..index];
        }
    }
    text
}

pub const DETAIL_KEPT: usize = 2_000;
pub fn detail_cut(text: &str) -> String {
    cut_units(text, DETAIL_KEPT).to_owned()
}
