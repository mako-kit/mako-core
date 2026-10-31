//! Language-neutral host binding for the core runtime.
//!
//! This module is a thin forwarder over the Rust API: it owns opaque handles,
//! serializes events as length-prefixed JSON, and prevents panics from
//! crossing the C ABI boundary.

mod errors;
mod funcs;
mod handles;
mod images;

#[cfg(test)]
mod tests;

pub use errors::*;
pub use funcs::*;
pub use handles::{MakoEngine, MakoRun};
