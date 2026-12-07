//! Websocket RPC transport: envelopes, routing, flow control and authorization.

pub mod authorization;
pub mod frame_parts;
pub mod message;
pub mod output_window;
mod scope_table;
pub mod server;

pub use authorization::{AuthorizationFailure, RpcAuthorizer};
pub use message::{CauseEntry, Exit, FromClient, FromServer, Request, RequestId};
pub use server::{
    decode_payload, OnAuthorized, RpcCall, RpcConnection, RpcConnectionOptions, RpcError,
    RpcHandler, RpcReply, RpcRouter,
};
