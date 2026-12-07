//! Workflow definitions, scheduled tasks, and automation runtime.

pub mod duration;
pub mod schedule;
pub mod triggers;

pub mod prelude {
    pub use t3rs_contracts::*;
}
