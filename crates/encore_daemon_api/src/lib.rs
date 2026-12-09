//! The daemon's API (`encore.daemon.v3`): the messages, the service traits
//! the daemon implements, and the clients the CLI calls it with; and in
//! [`otlp`], the OpenTelemetry messages it carries.
//!
//! One protocol for every client. The CLI speaks it as gRPC over the daemon's
//! local socket and the dev dashboard as Connect from a browser; both reach
//! the same handlers.

// The generator emits more than is used; silence the resulting warnings for
// the generated module wholesale.
#[allow(unused_imports, dead_code, clippy::all)]
mod generated {
    ::connectrpc::include_generated!();
}

pub use generated::encore::daemon::v3::*;

/// OTLP (`opentelemetry.proto`), as the API's messages carry it.
pub mod otlp {
    pub use super::generated::opentelemetry::proto::*;
}
