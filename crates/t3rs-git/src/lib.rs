//! Git worktrees, checkpoints, diffs, review state, and local source control.

pub mod branch_names;
pub mod checkout_guard;
pub mod checkpoint;
pub mod commit;
pub mod diffs;
pub mod error;
pub mod git;
#[cfg(test)]
mod git_tests;
pub mod manager;
pub mod process;
#[cfg(test)]
pub(crate) mod testing;

pub mod prelude {
    pub use t3rs_contracts::*;
}
