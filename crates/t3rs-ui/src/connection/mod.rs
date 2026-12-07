//! Connection lifecycle: the supervisor is the only owner of retries.

pub mod model;
pub mod presentation;
pub mod supervisor;
pub mod wakeups;

#[cfg(test)]
mod tests;

pub use model::*;
pub use presentation::{present, status_text, ConnectionPresentation, PresentedPhase};
pub use supervisor::{Effect, Event, Supervisor};
pub use wakeups::Wakeup;
