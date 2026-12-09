//! Receiver: OTLP traces and logs over gRPC, each request authenticated and
//! its policy revision admitted, beside an unauthenticated
//! `grpc.health.v1.Health`.

mod inflight;
mod ingress_rate;
mod otlp;
pub(crate) use otlp::{IngestCharge, QueuedCharge};

pub(crate) use otlp::{OtlpGrpcService, otlp_routes};

use encore_telemetry::otlp::collector::logs::v1::logs_service_server::LogsServiceServer;
use encore_telemetry::otlp::collector::trace::v1::trace_service_server::TraceServiceServer;
pub use encore_telemetry::otlp::server::ServeError;
pub(crate) use encore_telemetry::otlp::server::{bind, serve_otlp_grpc};
use tonic::server::NamedService;

/// Names of the services [`otlp_routes`] serves, for health checks.
pub(crate) const GRPC_SERVICES: [&str; 2] = [
    <TraceServiceServer<OtlpGrpcService> as NamedService>::NAME,
    <LogsServiceServer<OtlpGrpcService> as NamedService>::NAME,
];
