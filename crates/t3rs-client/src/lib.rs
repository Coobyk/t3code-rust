//! Rust client runtime and synchronized domain state.
//!
//! - [`connection`]: targets, routes, the connection driver and the
//!   supervisor that owns every transport retry.
//! - [`rpc`]: the websocket RPC wire protocol, sessions and durable
//!   subscriptions.
//! - [`state`]: reducers and policies for synchronized domain state.

pub mod connection;
pub mod frame_parts;
pub mod hosts;
pub mod rpc;
pub mod state;

pub mod prelude {
    pub use t3rs_contracts::*;
}
