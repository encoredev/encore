//! C ABI for the Encore SDK core runtime.
//!
//! This module exposes the runtime's infrastructure integrations — secrets,
//! SQL databases, Pub/Sub, caches, object storage, metrics, and structured
//! logging — as a flat set of `extern "C"` functions suitable for consumption
//! from any language with a C FFI. It is the basis for the `cdylib`/`staticlib`
//! artifacts produced when the crate is built with the `ffi` feature, and the
//! source from which `include/encore_sdk_core.h` is generated.
//!
//! See [`abi`] for the calling conventions (status codes, error reporting,
//! ownership, and threading) that every function here follows, and the
//! crate-level `FFI.md` for an integration guide aimed at the Go SDK.
//!
//! Modules map one-to-one to integrations:
//!
//! * [`runtime`] — lifecycle (construction, freeing).
//! * [`shutdown`] — the graceful shutdown, begun by the host on a signal.
//! * [`meta`] — metadata about the running application.
//! * [`api`] — the routes the API framework binds its handlers by.
//! * [`secrets`] — application secret resolution.
//! * [`postgres`] — local PostgreSQL proxy connection strings, query summaries.
//! * [`clickhouse`] — ClickHouse queries, statements, inserts and connection
//!   strings.
//! * [`pubsub`] — publish and subscribe.
//! * [`cache`] — the Redis command set.
//! * [`objects`] — bucket/object storage with streaming.
//! * [`config`] — app config values, and waiting for new ones.
//! * [`metrics`] — host instruments, backed by the meter provider.
//! * [`telemetry`] — host spans.
//! * [`log`] — host log records and the runtime's own lines, printed by the
//!   core's console writer.
//! * [`test_scope`] — each test's infrastructure, published messages and
//!   overrides, in test mode.

// Every function here is an `unsafe` C entry point whose safety contract its
// doc states; its body is one unsafe context, as before edition 2024.
#![allow(unsafe_op_in_unsafe_fn)]

use std::sync::Once;

pub mod abi;
pub mod api;
pub mod cache;
pub mod clickhouse;
pub mod config;
pub mod log;
pub mod meta;
pub mod metrics;
pub mod objects;
pub mod postgres;
pub mod pubsub;
pub mod redaction;
pub mod runtime;
pub mod secrets;
pub mod shutdown;
pub mod telemetry;
#[cfg(feature = "test-orchestration")]
pub mod test_scope;

// Re-export the shared ABI surface so the symbols are part of the crate's
// public API (and visible to cbindgen) without callers needing the submodule
// path.
pub use abi::*;

/// Install the global logger and any other process-wide state exactly once.
///
/// Idempotent and safe to call from any FFI entry point; the runtime
/// constructors and [`log::encore_log_print_runtime_lines`] call it.
pub(crate) fn ensure_initialized() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        crate::log::init();
    });
}
