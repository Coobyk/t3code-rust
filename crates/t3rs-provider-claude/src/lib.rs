//! Claude Code provider adapter.

pub mod approval;
pub mod capabilities;
pub mod error;
pub mod failure;
pub mod launch_args;
pub mod options;
pub mod plan;
pub mod policy;
pub mod protocol;
pub mod result;
pub mod sleep_timer;
pub mod time;
pub mod tool_search;
pub mod tools;
pub mod transport;

pub mod prelude {
    pub use t3rs_contracts::*;
}
