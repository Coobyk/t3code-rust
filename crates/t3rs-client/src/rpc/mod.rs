//! Websocket RPC: wire messages, the session that owns one socket, and
//! durable subscriptions that follow session replacement.

pub mod client;
pub mod session;
pub mod transport;
pub mod wire;

pub use session::{RpcError, RpcSession, RpcSessionOptions, RpcStream, ServerConfigSubscription};
