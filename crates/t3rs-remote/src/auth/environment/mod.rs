//! The environment's auth facade: who a request is, and how credentials are issued, exchanged
//! and revoked.

mod error;
mod request;
mod service;

pub use error::{EnvironmentAuthError, McpApprovalCodeFailure};
pub use request::{
    is_browser_origin_allowed, parse_bearer_token, parse_dpop_token, select_request_credential,
    CredentialSource, RequestCredential, DESKTOP_RENDERER_ORIGINS,
};
pub use service::*;

#[cfg(test)]
mod tests;
