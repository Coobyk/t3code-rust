//! Cursor, OpenCode, Grok, Antigravity, Kiro, Pi, Muse Code, and fx adapters.

// Adapter errors carry the ids needed to route a failure; boxing every result would only move the cost.
#![allow(clippy::result_large_err)]

pub mod pi;
pub mod runtime;

pub mod prelude {
    pub use t3rs_contracts::*;
}
