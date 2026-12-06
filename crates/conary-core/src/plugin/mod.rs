//! Executable plugins; the wire contract lives in `docs/plugins.md` and the
//! `conary-plugin` crate.
pub mod reference;
mod runner;
pub use conary_plugin::*;
pub use runner::{Cancel, EXCEEDED_DEADLINE, EXCEEDED_WAIT, Limits, Plugin, WaitWatch};
