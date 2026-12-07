//! SQLite persistence, event store, projections, settings, and secrets.

pub mod auth;
pub mod citations;
pub mod command_receipts;
pub mod error;
pub mod event_store;
pub mod issue_tracker_bindings;
pub mod message_search;
pub mod migrations;
pub mod provider_session_runtime;
pub mod pull_requests;
pub mod sqlite;
pub mod time;
pub mod tool_output_images;

pub use error::{ErrorCorrelation, MigrationErrorKind, StoreError, StoreResult};
pub use event_store::{ApplicationStoredEvent, EventStore};
pub use sqlite::{Database, MigrationMode, OpenOptions};

pub mod prelude {
    pub use t3rs_contracts::*;
}
