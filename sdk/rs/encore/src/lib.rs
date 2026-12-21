//! The [Encore Cloud SDK](https://encore.dev/docs/rs) lets you declare
//! infrastructure in Rust and keep your existing web framework. For example,
//! the [Axum service](https://github.com/encoredev/examples/tree/cloud-sdk/services/rust-axum-object-storage)
//! saves receipts in a private [bucket](objects::Bucket) and uses a conditional
//! write to prevent a second request from overwriting the first receipt.
//!
//! The Encore CLI runs your service and its infrastructure locally for
//! development and testing. The optional Encore Platform can provision
//! those resources and deploy your service to your AWS account or Google
//! Cloud project.
//!
//! This crate links `encore_sdk_core` directly with no marshalling layer.
//! Declare resources as module-level `static`s using `const` constructors.
//!
//! ```ignore
//! use encore::{pubsub, secrets};
//! use encore::storage::postgres;
//! use encore::pubsub::Topic;
//! use serde::{Serialize, Deserialize};
//!
//! static DB: postgres::Database = postgres::Database::new("hello").migrations("./migrations");
//!
//! #[derive(Serialize, Deserialize)]
//! struct SignupEvent { user_id: String }
//!
//! static SIGNUPS: Topic<SignupEvent> = Topic::new("signups");
//!
//! static API_KEY: secrets::Secret = secrets::Secret::new("ApiKey");
//! ```
//!
//! A service is a directory containing an `encore.service.json` (`{ "name": ..., "lang":
//! "rust" }`) and ordinary Rust code.

// For the tests of `#[encore::test]`, whose output names this crate.
#[cfg(test)]
extern crate self as encore;

mod error;
mod runtime;
mod server;

pub mod clients;
pub mod config;
mod console_log;
pub mod cron;
pub mod env;
#[cfg(feature = "gateway")]
pub mod gateway;
/// The standard logging facade, usable with [`telemetry::log::logger`].
pub use ::log;
pub mod metrics;
pub mod objects;
#[doc(hidden)]
pub mod perm;
pub mod pubsub;
pub mod redaction;
pub mod reqctx;
pub mod secrets;
pub mod shutdown;
pub mod storage;
pub mod telemetry;
pub mod testing;

/// The OpenTelemetry API implemented by Encore's tracer and meter providers.
pub use encore_sdk_core::telemetry::opentelemetry;

pub use error::{ErrCode, Error};

/// Marks a test function (like `#[tokio::test]`) and registers it with Encore
/// before it runs. See [`testing`].
///
/// ```ignore
/// #[encore::test]
/// async fn creates_a_user() -> Result<(), encore::Error> {
///     // …
/// }
///
/// #[encore::test(flavor = "multi_thread", worker_threads = 2)]
/// async fn handles_concurrent_requests() {
///     // …
/// }
/// ```
pub use encore_macros::test;

/// Registers `#[encore(sensitive)]` on fields for schema-based redaction.
///
/// This does not change Serde serialization.
///
/// ```
/// #[derive(serde::Serialize, serde::Deserialize, encore::Schema)]
/// struct Signup {
///     user_id: String,
///     #[encore(sensitive)]
///     email: String,
/// }
/// ```
pub use encore_macros::Schema;
#[allow(deprecated)]
pub use runtime::{
    Builder, builder, initialize, listen_addr, run, run_blocking, run_worker, start, tokio_handle,
};
pub use server::Incoming;
