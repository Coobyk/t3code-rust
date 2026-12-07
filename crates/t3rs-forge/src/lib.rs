//! GitHub, GitLab, and other forge/pull-request integrations.
//!
//! The crate is layered like upstream's `source-control-*` packages:
//!
//! - [`git_remote`], [`definition`], [`registry`] and [`definitions`] are pure: what a remote or
//!   URL names, and which forge claims it.
//! - [`thread_pull_requests`], [`checks`], [`merge_message`] and [`diff_revisions`] are the pure
//!   pull-request helpers every provider shares.
//! - [`provider`], [`issue_tracker`], [`host`], [`rate_limit`] and [`discovery`] are the ports a
//!   server wires side effects through.

pub mod checks;
pub mod definition;
pub mod definitions;
pub mod diff_revisions;
pub mod git_remote;
pub mod merge_message;
pub mod rate_limit;
pub mod registry;
pub mod text;
pub mod thread_pull_requests;

pub mod prelude {
    pub use crate::definition::*;
    pub use crate::definitions::built_in_source_control_definitions;
    pub use crate::git_remote::*;
    pub use crate::registry::*;
    pub use t3rs_contracts::*;
}
