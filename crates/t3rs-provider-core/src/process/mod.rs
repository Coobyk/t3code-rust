//! Provider subprocesses and the line-framed JSON-RPC they speak.

mod child;
mod jsonrpc;

pub use child::*;
pub use jsonrpc::*;
