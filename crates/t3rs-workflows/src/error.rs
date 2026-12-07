//! How workflow operations fail.

use thiserror::Error;

/// Why a body stopped before its end.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum RunError {
    /// A step that could not be completed. Its run is paused until someone resumes it.
    #[error("{step}: {reason}")]
    StepFailed { step: String, reason: String },
    /// The workflow's own decision to end without a result. Skipped: the run was never for this
    /// workflow to do, which lists leave out.
    #[error("{reason}")]
    Stop { reason: String, skipped: bool },
    /// The body waits for something. It is replayed when that comes.
    #[error("the run waits")]
    Suspended,
    /// A mistake in the workflow itself, such as two steps of one name.
    #[error("{0}")]
    Defect(String),
}

/// Ends the run here, as stopped. Not a failure.
pub fn stop(reason: impl Into<String>) -> RunError {
    RunError::Stop {
        reason: reason.into(),
        skipped: false,
    }
}

/// Ends the run here, as one that was never this workflow's to do.
pub fn skip(reason: impl Into<String>) -> RunError {
    RunError::Stop {
        reason: reason.into(),
        skipped: true,
    }
}

/// Why a request to the workflow service was refused.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum WorkflowError {
    #[error("{problem}")]
    Input { problem: String },
    #[error("Workflow {workflow} is not registered")]
    NotRegistered {
        workflow: String,
        version: Option<u32>,
    },
    #[error("Workflow run {run_id} was not found")]
    RunNotFound { run_id: String },
    #[error("Hook {hook} is starting too many runs")]
    HookBusy { hook: String },
}

impl WorkflowError {
    pub(crate) fn input(problem: impl Into<String>) -> Self {
        Self::Input {
            problem: problem.into(),
        }
    }
}
