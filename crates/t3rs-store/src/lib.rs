//! SQLite persistence, event store, projections, settings, and secrets.

pub mod citations;
pub mod error;
pub mod message_search;
pub mod migrations;
pub mod tool_output_images;

pub use error::{ErrorCorrelation, MigrationErrorKind, StoreError, StoreResult};

pub mod prelude {
    pub use t3rs_contracts::*;
}
