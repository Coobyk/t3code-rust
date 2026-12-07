//! Client for the `codex app-server` JSON-RPC protocol.

pub mod client;
pub mod errors;
pub mod protocol;
pub mod stdio;

pub use client::{CodexAppServerClient, FORCE_KILL_AFTER};
pub use errors::{AppServerError, ProtocolErrorShape, ProtocolParseError, RequestError};
pub use protocol::{
    BoxFuture, IncomingNotification, IncomingRequest, Protocol, ProtocolLogEvent, ProtocolOptions,
    RequestId,
};
pub use stdio::{spawn_app_server, stderr_excerpt, SpawnOptions};
