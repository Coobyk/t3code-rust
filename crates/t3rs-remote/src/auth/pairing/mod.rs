//! Bootstrap credentials: pairing links, seeded desktop grants and trusted T3 Connect devices.

pub mod codes;
pub mod repository;
pub mod store;

pub use repository::{MemoryPairingRepository, PairingRepository};
pub use store::*;

#[cfg(test)]
mod tests;
