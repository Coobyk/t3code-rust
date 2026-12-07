//! Claude Code provider adapter.

pub mod approval;
pub mod capabilities;
pub mod failure;
pub mod plan;
pub mod policy;
pub mod result;
pub mod sleep_timer;
pub mod time;
pub mod tools;

pub mod prelude {
    pub use t3rs_contracts::*;
}
