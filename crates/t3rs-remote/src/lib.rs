//! Authentication, pairing, peer links, remote access, and relay support.

pub mod auth;
pub mod encoding;
pub mod host;
pub mod time;

pub mod prelude {
    pub use t3rs_contracts::*;
}
