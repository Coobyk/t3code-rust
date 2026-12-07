//! Provider orchestration services: which adapter serves an instance, when its session
//! process lives and dies, and how its events are batched.

mod adapter_registry;
mod installation_gate;
mod session_manager;

pub use adapter_registry::*;
pub use installation_gate::*;
pub use session_manager::*;
