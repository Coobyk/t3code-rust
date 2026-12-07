//! The adapter seam shared by every provider in this crate.
//!
//! `t3rs-provider-core` is the intended home for these types; they live here
//! until that crate lands them, and are kept free of provider specifics so the
//! move is mechanical.

pub mod adapter;
pub mod clock;
pub mod error;
pub mod events;
pub mod failure;
pub mod ids;
pub mod jsonl;
pub mod model;
pub mod process;
pub mod redact;
pub mod transport;
pub mod wire;
