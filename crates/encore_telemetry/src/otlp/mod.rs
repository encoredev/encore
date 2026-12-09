//! OTLP message types and gRPC services, generated from the protos vendored
//! under `proto/opentelemetry` (see its README for the version).
//! [`items`] provides neutral validated items and metadata-preserving conversion.
//! The `export` feature adds delivery; `server` adds owned gRPC transport.

// Tonic's generated API returns its unboxed Status type.
#![allow(clippy::result_large_err)]

pub mod common {
    pub mod v1 {
        include!("generated/opentelemetry.proto.common.v1.rs");
    }
}

pub mod resource {
    pub mod v1 {
        include!("generated/opentelemetry.proto.resource.v1.rs");
    }
}

pub mod trace {
    pub mod v1 {
        include!("generated/opentelemetry.proto.trace.v1.rs");
    }
}

pub mod logs {
    pub mod v1 {
        include!("generated/opentelemetry.proto.logs.v1.rs");
    }
}

pub mod metrics {
    // The upstream docs draw ASCII diagrams clippy reads as lists.
    #[allow(clippy::doc_overindented_list_items, clippy::doc_lazy_continuation)]
    pub mod v1 {
        include!("generated/opentelemetry.proto.metrics.v1.rs");
    }
}

/// gRPC clients and servers.
pub mod collector {
    pub mod trace {
        pub mod v1 {
            include!("generated/opentelemetry.proto.collector.trace.v1.rs");
        }
    }

    pub mod logs {
        pub mod v1 {
            include!("generated/opentelemetry.proto.collector.logs.v1.rs");
        }
    }

    pub mod metrics {
        pub mod v1 {
            include!("generated/opentelemetry.proto.collector.metrics.v1.rs");
        }
    }
}

#[cfg(feature = "export")]
pub mod export;

/// Validated items and request conversion, independent of admission and delivery.
pub mod items;

#[cfg(feature = "server")]
pub mod server;
