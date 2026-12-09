//! `_encore_runtime` — the native Python extension wrapping `encore_sdk_core` over
//! PyO3, the Python analogue of sdk/ts's napi `encore-runtime.node`. The ergonomic,
//! typed user API lives in the pure-Python `encore` package, which wraps the classes
//! exposed here.

mod aio;
mod clickhouse;
mod config;
mod error;
#[cfg(feature = "gateway")]
mod gateway;
mod metrics;
mod object;
mod postgres;
mod pubsub;
mod pvalue;
mod redis;
mod runtime;
mod runtime_log;
mod secret;
mod server;
mod server_span;
mod telemetry;
mod test_scope;

use pyo3::prelude::*;

#[pymodule(gil_used = false)]
mod _encore_runtime {
    #[pymodule_export]
    use crate::redis::{RedisDatabase, RedisSubscription};

    #[pymodule_export]
    use crate::runtime::{Runtime, ShutdownPhase, ShutdownResult};

    #[pymodule_export]
    use crate::secret::Secret;

    #[pymodule_export]
    use crate::config::Config;

    #[pymodule_export]
    use crate::metrics::{Instrument, Meters};

    #[pymodule_export]
    use crate::postgres::{PostgresAccess, PostgresCursor, PostgresHandle};

    #[pymodule_export]
    use crate::clickhouse::{ClickHouseAccess, ClickHouseCursor, ClickHouseDatabase};

    #[pymodule_export]
    use crate::pubsub::{PubSubMessage, PubSubSubscription, PubSubSubscriptionConfig, PubSubTopic};

    #[pymodule_export]
    use crate::telemetry::Pipeline;

    #[pymodule_export]
    use crate::test_scope::TestScope;

    /// The most messages one `deliver` hands a subscription: more is a
    /// handler that publishes to its own topic for ever.
    #[pymodule_export]
    const MAX_DELIVERIES: usize = encore_sdk_core::test_scope::MAX_DELIVERIES;

    #[pymodule_export]
    use crate::server::{HttpRequest, HttpServer, HttpWorker};

    #[pymodule_export]
    use crate::runtime_log::{encode_log, flush_runtime_log, set_runtime_log_handler};

    #[pymodule_export]
    use crate::aio::exiting;

    /// The logger of the runtime's own lines.
    #[pymodule_export]
    const RUNTIME_LOGGER: &str = encore_sdk_core::log::RUNTIME_LOGGER;

    #[pymodule_export]
    use crate::object::{
        AttrsOptions, Bucket, BucketObject, ByteRange, DeleteOptions, Download, DownloadOptions,
        DownloadUrlOptions, ExistsOptions, ExtendRetentionOptions, ListEntry, ListIterator,
        ListOptions, ObjectAttrs, ObjectVersion, Revision, UpdateAttrs, UpdateAttrsOptions,
        UploadOptions, UploadPreconditions, UploadStream, UploadUrlOptions, VersionIterator,
    };

    #[pymodule_export]
    use crate::error::EncoreError;

    #[cfg(feature = "gateway")]
    #[pymodule_export]
    use crate::gateway::{
        GatewayCompleted, GatewayEvent, GatewayView, gateway_continue, gateway_dropped,
        gateway_fail, gateway_next, gateway_register, gateway_respond, gateway_response_edits,
        gateway_serve, gateway_waited,
    };

    #[pymodule_export]
    use crate::object::{
        InvalidArgument, ObjectNotFound, ObjectRetained, ObjectsError, PreconditionFailed,
    };
}
