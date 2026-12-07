//! HTTP helpers shared by the server's routes.

pub mod assets;
pub mod conditional;
pub mod cors;
pub mod event_stream;
pub mod request_url;
pub mod startup_guard;
pub mod static_files;

/// The default body limit for API routes. Routes that take more set their own.
pub const API_MAX_BODY_BYTES: usize = 1024 * 1024;
