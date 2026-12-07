//! Pure orchestration state machines and domain decisions.
//!
//! Nothing here touches the filesystem, network, processes, a database, or a
//! clock. Callers pass in the current time and fresh identifiers; decisions
//! return the events to append and the effects to enqueue as plain values.
//!
//! - [`decide`]: commands decide events and [`effect`] requests.
//! - [`projection`]: events fold into `OrchestrationV2ThreadProjection` data.
//! - [`timeline`], [`queue`], [`modes`], [`session_transition`],
//!   [`guest_share`]: the pure policies those two build on.
//!
//! # Gaps
//!
//! Upstream's orchestrator interleaves decisions with store reads and
//! provider calls. Ported so far: the projection fold, timeline visibility,
//! queue ordering, mode limits, provider-session transitions, the effect
//! request model, and the thread-management commands listed in
//! [`decide::decide_thread_command`]. Every other command returns
//! [`decide::DecideError::Unsupported`]; run dispatch, steering, rollback,
//! fork, delegated tasks, guest-share commands, and pull-request/issue link
//! commands are not decided here yet. Pull-request key canonicalization is
//! delegated to [`pull_requests::PullRequestKeys`].

pub mod decide;
pub mod effect;
pub mod guest_share;
pub mod modes;
pub mod projection;
pub mod pull_requests;
pub mod queue;
pub mod session_transition;
pub mod time;
pub mod timeline;
pub mod turn_item;

pub mod prelude {
    pub use t3rs_contracts::*;
}
