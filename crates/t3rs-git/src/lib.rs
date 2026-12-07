//! Git worktrees, checkpoints, diffs, review state, and local source control.

pub mod checkpoint;
pub mod commit;
pub mod diffs;
pub mod error;
pub mod git;
pub mod process;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod git_tests;

pub mod prelude {
    pub use t3rs_contracts::*;
}
