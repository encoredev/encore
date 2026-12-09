//! OTLP export: where telemetry is sent, and how it gets there.
//!
//! A [`Destination`] delivers one batch at a time: [`OtlpGrpcDestination`]
//! and [`OtlpHttpDestination`] send an [`OtlpBatch`] of export requests; a
//! caller may define its own, over its own [`Batch`] type. An [`Exporter`]
//! runs one destination on its own task:
//!
//! ```text
//! send ─ try ─▶ bounded queue ─▶ merged up to batch_items, or after flush_interval ─▶ export ─▶ retries ─▶ dropped
//! ```
//!
//! By default losses are counted. [`Exporter::spawn_uncounted`] reports losses
//! to a callback instead, without exporter logs.
//!
//! - **Queue.** [`Exporter::send`] never waits: a batch that does not fit
//!   the queue's [`queue_items`](ExportConfig::queue_items) is dropped and
//!   counted, so a slow or failing destination holds up neither its caller
//!   nor its siblings. [`Exporter::send_wait`] waits for room instead.
//! - **Batching.** Queued batches are merged into one export of up to
//!   [`batch_items`](ExportConfig::batch_items) items (a larger batch goes
//!   whole), sent once that many are queued or the oldest has waited
//!   [`flush_interval`](ExportConfig::flush_interval).
//! - **Retries.** A [retryable](ExportError::is_retryable) failure is
//!   retried up to [`retries`](ExportConfig::retries) times with exponential
//!   backoff, or after the delay the destination asks for (HTTP
//!   `Retry-After`, gRPC `RetryInfo`), capped at
//!   [`max_backoff`](ExportConfig::max_backoff). What is still undelivered
//!   then is dropped and counted.
//! - **Deadline.** With a [`deadline`](ExportConfig::deadline), what is
//!   undelivered that long after it was sent, queueing and retries
//!   included, is dropped and counted: the attempt is cut short, and no
//!   retry starts past it.
//! - **Partial success.** Downstream rejections count as dropped, not delivered,
//!   and are never retried. Rejection counts are clamped to the signal's item
//!   count; negative counts are ignored. Receiver warning text is not logged.
//! - **Flush and finish.** [`Exporter::flush`] exports what is queued now and
//!   waits for it; [`Exporter::finish`] exports everything and stops.

mod auth;
mod batch;
mod exporter;
mod grpc;
mod http;
#[cfg(test)]
mod partial_success_tests;
#[cfg(feature = "runtime-config")]
mod proto;
#[cfg(test)]
mod test_support;
mod tls;

pub use auth::{AuthError, RequestAuth};
pub use batch::{Batch, OtlpBatch};
pub use exporter::{
    BatchDropReason, ExportConfig, ExportControl, ExportCounters, ExportDrop, ExportStats, Exporter,
};
pub use grpc::{OtlpGrpcDestination, retry_status};
pub use http::OtlpHttpDestination;
#[cfg(feature = "runtime-config")]
pub use proto::{
    DestinationError, destination_from_proto, direct_destination_from_proto,
    validate_destination_from_proto,
};

use std::time::Duration;

use async_trait::async_trait;

/// A telemetry signal, for destinations whose endpoints differ per signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Traces,
    Logs,
    Metrics,
}

/// Where an [`Exporter`] delivers batches of `B`.
#[async_trait]
pub trait Destination<B: Send + 'static = OtlpBatch>: Send + Sync {
    /// Names the destination in logs.
    fn name(&self) -> &str;

    /// Deliver `batch`, to which it may add items it held. On an error,
    /// `batch` holds what was not delivered, which a retry sends, or which
    /// counts as dropped.
    async fn export(&self, batch: &mut B) -> Result<(), ExportError>;

    /// Report permanent downstream losses, including before an error or cancellation.
    async fn export_with_loss(
        &self,
        batch: &mut B,
        _loss: &mut ExportLoss,
    ) -> Result<(), ExportError> {
        self.export(batch).await
    }
}

/// Permanent losses removed from a batch. Rejection counts must not exceed items sent.
#[derive(Debug, Default)]
pub struct ExportLoss {
    pub spans: u64,
    pub log_records: u64,
    pub data_points: u64,
    /// Items discarded without a configured signal endpoint.
    pub unrouted: u64,
}

impl ExportLoss {
    pub(super) fn total(&self) -> u64 {
        self.spans + self.log_records + self.data_points + self.unrouted
    }
}

fn rejected(count: i64, sent: usize) -> u64 {
    (count.max(0) as u64).min(sent as u64)
}

/// Why an export failed.
#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("OTLP gRPC export failed: {0}")]
    Grpc(#[from] tonic::Status),
    #[error("OTLP gRPC connection failed: {0}")]
    GrpcTransport(#[from] tonic::transport::Error),
    #[error("OTLP HTTP export failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("OTLP HTTP endpoint returned status {status}")]
    HttpStatus {
        status: reqwest::StatusCode,
        /// The response's `Retry-After`, in seconds.
        retry_after: Option<Duration>,
    },
    #[error("OTLP authentication failed: {0}")]
    Auth(#[from] AuthError),
    #[error("export timed out")]
    Timeout,
    /// Destinations defined outside this crate. Never retried.
    #[error("destination failed: {0}")]
    Custom(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl ExportError {
    /// Whether a retry may succeed, as the OTLP specification has it:
    /// gRPC `CANCELLED`, `DEADLINE_EXCEEDED`, `ABORTED`, `OUT_OF_RANGE`,
    /// `UNAVAILABLE`, `DATA_LOSS`, and `RESOURCE_EXHAUSTED` with `RetryInfo`;
    /// HTTP 429, 502, 503 and 504; failed connections and timeouts.
    pub fn is_retryable(&self) -> bool {
        use tonic::Code;
        match self {
            ExportError::Grpc(status) => match status.code() {
                Code::Cancelled
                | Code::DeadlineExceeded
                | Code::Aborted
                | Code::OutOfRange
                | Code::Unavailable
                | Code::DataLoss => true,
                Code::ResourceExhausted => grpc::retry_delay(status).is_some(),
                _ => false,
            },
            ExportError::GrpcTransport(_) | ExportError::Timeout => true,
            ExportError::Http(err) => err.is_connect() || err.is_timeout(),
            ExportError::HttpStatus { status, .. } => matches!(status.as_u16(), 429 | 502..=504),
            ExportError::Custom(_) => false,
            ExportError::Auth(err) => matches!(err, AuthError::Transient),
        }
    }

    /// How long the destination asked to wait before a retry.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            ExportError::Grpc(status) => grpc::retry_delay(status),
            ExportError::HttpStatus { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// Invalid destination settings.
#[derive(Debug, thiserror::Error)]
pub enum DestinationConfigError {
    #[error("invalid request auth: {0}")]
    Auth(&'static str),
    #[error("invalid endpoint {endpoint:?}: {reason}")]
    Endpoint { endpoint: String, reason: String },
    #[error("invalid header {0:?}")]
    Header(String),
}
