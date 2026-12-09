//! Tenant-aware OTLP/gRPC sampling with verified, whole-policy admissions.
//!
//! [`AdmissionResolver`] borrows request headers once and returns a credential-free
//! [`TenantId`] plus an [`ExportPolicy`]. Resolvers authorize destinations;
//! endpoint syntax validation is not an SSRF allowlist. Concrete outbound secrets
//! are intentionally snapshotted; incoming request credentials are never retained.
//! Header references resolve at client construction; unchanged destinations reuse
//! clients across revisions, so a revision bump alone does not rotate header secrets.
//! Workload identity instead refreshes per attempt.
//! New traces use the current resident policy when processed; buffered traces and
//! cached Keep decisions retain their original delivery plan.
//!
//! [`SamplerBuilder::spawn`] owns a plaintext HTTP/2 (h2c) server and public health,
//! listening on `127.0.0.1:0` by default. Use external TLS termination or a caller-owned
//! TLS server with [`SamplerBuilder::spawn_services`] for secure ingress.
//! [`SamplerConfig::validate`] and [`ExportPolicy::validate`] provide preflight without
//! binding, spawning or constructing clients. An admission with an unconditional rate-one rule
//! keeps every trace that reaches evaluation; empty destination lists deliver no copies.
//!
//! Feature `binary` enables the `encore-tail-sampler` host in single-tenant and
//! multi-tenant modes. See the README and bundled TOML examples.
//!
//! ```no_run
//! use std::sync::Arc;
//! use encore_tail_sampler::{AdmissionResolver, TailSampler};
//! # async fn run(resolver: Arc<dyn AdmissionResolver>) -> Result<(), Box<dyn std::error::Error>> {
//! let sampler = TailSampler::builder(resolver).spawn().await?;
//! let report = sampler.stop().await;
//! assert!(report.drained);
//! # Ok(())
//! # }
//! ```
#![warn(unreachable_pub)]
mod auth;
mod clock;
mod destination;
mod drop_log;
#[cfg(feature = "binary")]
mod duration;
mod item;
mod metrics;
mod policy;
mod receive;
mod registry;
mod runtime;
mod sampler;
mod sync;
mod tenant;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;

pub use auth::{Admission, AdmissionResolver, Rejection};
pub use destination::DestinationFactory;
pub use encore_telemetry::otlp;
pub use encore_telemetry::otlp::items::{Item, LogItem, Origin, SpanId, SpanItem, TraceId};
pub use metrics::Metrics;
pub use policy::{Comparison, Filter, Operator, PolicyError, SamplingPolicy, SamplingRule, Value};
pub use receive::ServeError;
pub use registry::ExportPolicy;
pub use runtime::{
    Pipeline, SamplerBuilder, SamplerConfig, ShutdownReport, StartError, TailSampler,
};
pub use sampler::{DEFAULT_LIMITS, Limits};
pub use tenant::TenantId;
type ItemTx = tokio::sync::mpsc::Sender<item::QueuedItem>;
type ItemRx = tokio::sync::mpsc::Receiver<item::QueuedItem>;
