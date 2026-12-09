//! SDK core for gateway programs.
//!
//! Wraps the Gateway Core so a gateway program can serve its gateway with
//! middleware implemented by a language binding (`encore_gateway` ADR 0001,
//! "Bindings"). Built as a separate crate and native library
//! (`libencore_sdk_core_gateway`) so regular services linking
//! `libencore_sdk_core` do not pull in Pingora. All symbols from
//! `encore_sdk_core` are re-exported so gateway programs link a single library
//! and share the same runtime, Tokio pool, and graceful shutdown.
//!
//! - [`host`]: middleware registration and event queue for language bindings.
//! - [`packed`]: binary encoding for hook events and replies.
//! - [`serve`]: serving a gateway on the SDK core's runtime (also used directly
//!   by Rust gateway programs).
//! - [`ffi`] (`ffi` feature): C ABI (`encore_gateway_*`), declared in
//!   `include/encore_sdk_core_gateway.h`.

#[cfg(feature = "ffi")]
pub use encore_sdk_core::ffi::*;

#[cfg(feature = "ffi")]
pub mod ffi;
pub mod host;
pub mod packed;
pub mod serve;
