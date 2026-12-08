//! HTTP/WebSocket server, RPC transport, service composition, and CLI host.

pub mod bootstrap;
pub mod dev;
pub mod filesystem;
pub mod host;
pub mod http;
pub mod lifecycle;
pub mod orchestration;
pub mod projects;
pub mod review;
pub mod rpc;
pub mod runtime_state;
pub mod server_config;
pub mod startup;
pub mod terminals;
pub mod vcs;
pub mod workspace;
pub mod ws_route;

pub mod prelude {
    pub use t3rs_contracts::*;
}
