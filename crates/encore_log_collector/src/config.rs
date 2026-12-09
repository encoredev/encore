//! The collector's settings.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use encore_runtimecfg::pb;
use encore_telemetry::log_format::Encoder;
use encore_telemetry::otlp::common::v1::KeyValue;
use encore_telemetry::otlp::export::{
    Destination, DestinationError, ExportConfig, Signal, destination_from_proto,
};

/// A destination and its rid.
pub type NamedDestination = (String, Arc<dyn Destination>);

/// An unusable log collector destination.
pub type ConfigError = DestinationError;

/// Where the files present at the collector's first look are read from.
/// Files appearing later are read from their start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartPosition {
    #[default]
    Beginning,
    End,
}

#[derive(Clone)]
pub struct LogCollectorConfig {
    /// The directory of the process log files.
    pub dir: PathBuf,
    /// How often the directory and files are read.
    pub poll_interval: Duration,
    pub start: StartPosition,
    /// A line joined from `P` pieces is emitted at this many bytes; the rest
    /// is the next record.
    pub max_line: usize,
    /// The console sink's encoder, on this process's stdout and stderr; none
    /// when [`Encoder::Off`].
    pub encoder: Encoder,
    /// One OTLP sink each, named `otlp:<name>`.
    pub destinations: Vec<NamedDestination>,
    /// Resource attributes beside `service.name` on exported records.
    pub resource: Vec<KeyValue>,
    /// Records per batch handed to the sinks, and per OTLP export.
    pub batch_records: usize,
    /// How often sinks flush what they buffer.
    pub flush_interval: Duration,
    /// Batches queued per sink, and batches of `batch_records` queued per
    /// OTLP export.
    pub sink_queue: usize,
    /// In-process records queued.
    pub in_process_queue: usize,
    /// The units that run Workers (parser ADR 0014), each with its service
    /// and the Worker's name: their records are labeled with the service,
    /// and carry `encore.worker.name`, rather than labeled with the unit.
    pub workers: HashMap<String, (String, String)>,
}

impl LogCollectorConfig {
    /// `dir`'s files read from their start every 200 ms, and no sinks: no
    /// encoder, no destinations.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        LogCollectorConfig {
            dir: dir.into(),
            poll_interval: Duration::from_millis(200),
            start: StartPosition::Beginning,
            max_line: 1 << 20,
            encoder: Encoder::Off,
            destinations: Vec::new(),
            resource: Vec::new(),
            batch_records: 512,
            flush_interval: Duration::from_secs(1),
            sink_queue: 64,
            in_process_queue: 4096,
            workers: HashMap::new(),
        }
    }

    /// How an OTLP sink's exporter batches and queues.
    pub fn export(&self) -> ExportConfig {
        ExportConfig {
            queue_items: self.sink_queue.saturating_mul(self.batch_records),
            batch_items: self.batch_records,
            flush_interval: self.flush_interval,
            ..ExportConfig::default()
        }
    }

    /// A supervisor's collector: [`new`](Self::new), printing in `encoder`,
    /// and sending to each usable one of `destinations`, the runtime config's
    /// logs destinations; `skipped` is told why each other one is unusable.
    /// Without any, records are only printed.
    pub fn from_proto(
        dir: impl Into<PathBuf>,
        encoder: Encoder,
        destinations: &[impl encore_runtimecfg::observability::OtlpConfig],
        skipped: impl FnMut(ConfigError),
    ) -> Self {
        LogCollectorConfig {
            encoder,
            destinations: destinations_from_proto(destinations, skipped),
            ..Self::new(dir)
        }
    }
}

/// Builds each usable destination of a log collector, with its rid;
/// `skipped` is told why each other one is unusable. An OTLP/HTTP endpoint's
/// path is used for log records. Header values are resolved here.
pub fn destinations_from_proto(
    destinations: &[impl encore_runtimecfg::observability::OtlpConfig],
    mut skipped: impl FnMut(ConfigError),
) -> Vec<NamedDestination> {
    destinations
        .iter()
        .filter_map(|d| {
            let otlp = destination_from_proto(d, Signal::Logs);
            Some((d.otlp_destination().rid, otlp.map_err(&mut skipped).ok()?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use pb::telemetry_destination::Kind;
    use pb::{OtlpGrpc, OtlpHttp};

    use super::*;

    fn destination(rid: &str, kind: Kind) -> pb::TelemetryDestination {
        pb::TelemetryDestination {
            rid: rid.into(),
            kind: Some(kind),
        }
    }

    #[test]
    fn from_proto_builds_named_destinations() {
        let destinations = [
            destination(
                "grpc",
                Kind::OtlpGrpc(OtlpGrpc {
                    auth: None,
                    endpoint: "http://localhost:4317".into(),
                    ..Default::default()
                }),
            ),
            destination(
                "http",
                Kind::OtlpHttp(OtlpHttp {
                    auth: Some(pb::RequestAuth {
                        method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                            headers: [(
                                "x-key".to_string(),
                                pb::SecretData {
                                    source: Some(pb::secret_data::Source::Embedded(b"v".to_vec())),
                                    ..Default::default()
                                },
                            )]
                            .into(),
                            ..Default::default()
                        })),
                    }),
                    endpoint: "https://localhost:4318/logs".into(),
                    ..Default::default()
                }),
            ),
        ];
        let skipped = |err: ConfigError| panic!("{err}");
        let config = LogCollectorConfig::from_proto("/logs", Encoder::Json, &destinations, skipped);
        let names: Vec<(&str, &str)> = config
            .destinations
            .iter()
            .map(|(rid, d)| (rid.as_str(), d.name()))
            .collect();
        assert_eq!(names, [("grpc", "otlp-grpc"), ("http", "otlp-http")]);
        assert_eq!(config.encoder, Encoder::Json);
        assert_eq!(config.dir, PathBuf::from("/logs"));

        let none = LogCollectorConfig::from_proto(
            "/logs",
            Encoder::Json,
            &[] as &[pb::LogsProvider],
            skipped,
        );
        assert!(none.destinations.is_empty());
    }

    #[test]
    fn from_proto_skips_unusable_destinations() {
        let unset = pb::SecretData {
            source: Some(pb::secret_data::Source::Env(
                "ENCORE_LOG_COLLECTOR_UNSET_HEADER".into(),
            )),
            ..Default::default()
        };
        let destinations = [
            pb::TelemetryDestination {
                rid: "no-kind".into(),
                kind: None,
            },
            destination(
                "unset-header",
                Kind::OtlpGrpc(OtlpGrpc {
                    auth: Some(pb::RequestAuth {
                        method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                            headers: [("authorization".to_string(), unset)].into(),
                            ..Default::default()
                        })),
                    }),
                    endpoint: "https://localhost:4317".into(),
                    ..Default::default()
                }),
            ),
            destination(
                "bad-endpoint",
                Kind::OtlpHttp(OtlpHttp {
                    auth: None,
                    endpoint: "not a url".into(),
                    ..Default::default()
                }),
            ),
            destination(
                "ok",
                Kind::OtlpGrpc(OtlpGrpc {
                    auth: None,
                    endpoint: "http://localhost:4317".into(),
                    ..Default::default()
                }),
            ),
        ];
        let mut skipped = Vec::new();
        let config = LogCollectorConfig::from_proto("/logs", Encoder::Json, &destinations, |err| {
            skipped.push(err)
        });
        let kept: Vec<&str> = config
            .destinations
            .iter()
            .map(|(rid, _)| rid.as_str())
            .collect();
        assert_eq!(kept, ["ok"]);
        assert!(matches!(
            skipped.as_slice(),
            [
                ConfigError::NoKind { rid: a },
                ConfigError::Config { rid: b, .. },
                ConfigError::Config { rid: c, .. },
            ] if a == "no-kind" && b == "unset-header" && c == "bad-endpoint"
        ));
    }
}
