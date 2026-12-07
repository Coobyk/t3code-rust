//! SQLite persistence, event store, projections, settings, and secrets.

pub mod citations;
pub mod command_receipts;
pub mod error;
pub mod event_store;
pub mod message_search;
pub mod migrations;
pub mod sqlite;
pub mod tool_output_images;

pub use error::{ErrorCorrelation, MigrationErrorKind, StoreError, StoreResult};
pub use event_store::{ApplicationStoredEvent, EventStore};
pub use sqlite::{Database, MigrationMode, OpenOptions};

pub mod prelude {
    pub use t3rs_contracts::*;
}
