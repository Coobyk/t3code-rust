//! The provider adapter boundary: a driver creates an instance, the instance owns an
//! adapter, and the adapter opens session runtimes that emit [`ProviderAdapterEvent`]s.

mod error;
mod event;
mod runtime;
mod types;

pub use error::*;
pub use event::*;
pub use runtime::*;
pub use types::*;
