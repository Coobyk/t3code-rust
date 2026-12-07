//! Client-side copies of server state, kept current from streams.

pub mod outbox;
pub mod projection;
pub mod row;
pub mod shell;
pub mod thread;
pub mod visibility;

#[cfg(test)]
mod tests;
