//! OTLP transport adapters for observability providers.
use crate::pb::{self, telemetry_destination::Kind};

pub(crate) fn secret_headers<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<std::collections::HashMap<String, pb::SecretData>, D::Error> {
    use serde::{Deserialize, de::Error};
    std::collections::HashMap::deserialize(d)
        .map_err(|_| D::Error::custom("invalid secret headers"))
}

/// Strict JSON distinguishes absent maps from explicitly empty maps.
#[derive(serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum JsonHeaderAuth {
    Single {
        name: String,
        value: pb::SecretData,
    },
    Map {
        headers: std::collections::HashMap<String, pb::SecretData>,
    },
}

impl From<JsonHeaderAuth> for pb::HeaderAuth {
    #[allow(deprecated)]
    fn from(auth: JsonHeaderAuth) -> Self {
        match auth {
            JsonHeaderAuth::Single { name, value } => Self {
                name,
                value: Some(value),
                ..Default::default()
            },
            JsonHeaderAuth::Map { headers } => Self {
                headers,
                ..Default::default()
            },
        }
    }
}

impl std::fmt::Debug for pb::HeaderAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeaderAuth")
            .field("headers", &"[redacted]")
            .finish()
    }
}

macro_rules! redacted_destination {
    ($ty:ty) => {
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($ty))
                    .field("endpoint", &self.endpoint)
                    .field("headers", &"[redacted]")
                    .field("public_headers", &self.public_headers)
                    .field("auth", &self.auth)
                    .finish()
            }
        }
    };
}
redacted_destination!(pb::OtlpHttp);
redacted_destination!(pb::OtlpGrpc);

pub trait OtlpConfig {
    fn otlp_destination(&self) -> pb::TelemetryDestination;
    fn is_sampling_only(&self) -> bool {
        false
    }
    fn is_unsupported_provider(&self) -> bool {
        false
    }
}

impl OtlpConfig for pb::TelemetryDestination {
    fn otlp_destination(&self) -> pb::TelemetryDestination {
        self.clone()
    }
}

macro_rules! provider {
    ($ty:ty, $module:ident, $sampling:expr $(, $field:ident)*) => {
        impl OtlpConfig for $ty {
            fn is_sampling_only(&self) -> bool {
                ($sampling)(self)
            }
            fn is_unsupported_provider(&self) -> bool {
                self.provider.as_ref().is_some_and(|p| {
                    !matches!(
                        p,
                        pb::$module::Provider::OtlpGrpc(_) | pb::$module::Provider::OtlpHttp(_)
                    )
                })
            }
            fn otlp_destination(&self) -> pb::TelemetryDestination {
                let kind = match &self.provider {
                    Some(pb::$module::Provider::OtlpGrpc(g)) => Some(Kind::OtlpGrpc(g.clone())),
                    Some(pb::$module::Provider::OtlpHttp(h)) => Some(Kind::OtlpHttp(h.clone())),
                    _ => None,
                };
                pb::TelemetryDestination {
                    rid: self.rid.clone(),
                    kind,
                }
            }
        }
        impl From<pb::TelemetryDestination> for $ty {
            fn from(destination: pb::TelemetryDestination) -> Self {
                let provider = destination.kind.map(|kind| match kind {
                    Kind::OtlpGrpc(g) => pb::$module::Provider::OtlpGrpc(g),
                    Kind::OtlpHttp(h) => pb::$module::Provider::OtlpHttp(h),
                });
                Self {
                    rid: destination.rid,
                    provider,
                    $($field: Default::default(),)*
                }
            }
        }
    };
}
provider!(
    pb::TracingProvider,
    tracing_provider,
    |p: &pb::TracingProvider| p.provider.is_none() && !p.sampling_config.is_empty(),
    sampling_config
);
provider!(
    pb::MetricsProvider,
    metrics_provider,
    |_: &pb::MetricsProvider| false,
    collection_interval,
    temporality
);
provider!(pb::LogsProvider, logs_provider, |_: &pb::LogsProvider| {
    false
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sampling::{head_for_observability, sampling_rule::Scope};
    use prost::Message;

    #[test]
    fn header_auth_debug_redacts_embedded_secrets() {
        let auth = pb::RequestAuth {
            method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                headers: [(
                    "authorization".into(),
                    pb::SecretData {
                        source: Some(pb::secret_data::Source::Embedded(
                            b"private-embedded-token".to_vec(),
                        )),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            })),
        };
        let debug = format!("{auth:?}");
        assert!(!debug.contains("private-embedded-token"));
        assert!(
            !debug.contains("112, 114, 105"),
            "embedded token bytes leaked"
        );
    }

    // Encoded with ../encore/proto/encore/runtime/v1/runtime.proto.
    #[test]
    fn decodes_v1_sampling_and_skips_reserved_metric_providers() {
        let bytes = include_bytes!("../resources/test/v1-observability.pb");
        let config = pb::RuntimeConfig::decode(bytes.as_slice()).unwrap();
        let obs = config.deployment.unwrap().observability.unwrap();
        assert!(obs.telemetry.is_none());
        let Some(pb::tracing_provider::Provider::Encore(trace)) = &obs.tracing[0].provider else {
            panic!("expected Encore tracing")
        };
        assert_eq!(trace.trace_endpoint, "https://traces.example.com");
        let head = head_for_observability(&obs);
        assert_eq!(head.default_ratio(), 0.25);
        head.validate().unwrap();
        assert_eq!(
            head.rules.iter().map(|r| r.rate).collect::<Vec<_>>(),
            [0.25, 0.5, 1.0, 0.2, 0.3]
        );
        assert!(matches!(&head.rules[1].scope, Some(Scope::Service(s)) if s == "users"));
        assert!(
            matches!(&head.rules[2].scope, Some(Scope::Endpoint(e)) if e.service == "users" && e.endpoint == "Get")
        );
        assert!(matches!(&head.rules[3].scope, Some(Scope::Topic(t)) if t == "events"));
        assert!(
            matches!(&head.rules[4].scope, Some(Scope::PubsubSubscription(s)) if s.topic == "events" && s.subscription == "consume")
        );
        assert_eq!(obs.metrics.len(), 5);
        assert!(obs.metrics.iter().all(|m| m.provider.is_none()));
        assert_eq!(
            obs.metrics
                .iter()
                .map(|m| m.rid.as_str())
                .collect::<Vec<_>>(),
            ["encore", "gcp", "aws", "prom", "datadog"]
        );
        assert_eq!(
            obs.metrics
                .iter()
                .map(|m| m.collection_interval.as_ref().unwrap().seconds)
                .collect::<Vec<_>>(),
            [30, 45, 60, 15, 10]
        );
        assert_eq!(obs.logs[0].rid, "legacy-logs");
        assert!(obs.logs[0].provider.is_none());
    }

    #[test]
    #[allow(deprecated)]
    fn common_sampling_overrides_legacy_rules_then_rate() {
        let mut obs = pb::Observability {
            tracing: vec![pb::TracingProvider {
                provider: Some(pb::tracing_provider::Provider::Encore(
                    pb::tracing_provider::EncoreTracingProvider {
                        sampling_rate: Some(0.75),
                        sampling_config: vec![pb::tracing_provider::SamplingConfig {
                            rate: 0.5,
                            scope: Some(Scope::Default(())),
                        }],
                        ..Default::default()
                    },
                )),
                sampling_config: vec![pb::tracing_provider::SamplingConfig {
                    rate: 0.25,
                    scope: Some(Scope::Default(())),
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(head_for_observability(&obs).default_ratio(), 0.25);
        obs.tracing[0].sampling_config.clear();
        assert_eq!(head_for_observability(&obs).default_ratio(), 0.5);
        let Some(pb::tracing_provider::Provider::Encore(legacy)) = &mut obs.tracing[0].provider
        else {
            unreachable!()
        };
        legacy.sampling_config.clear();
        assert_eq!(head_for_observability(&obs).default_ratio(), 0.75);
        obs.tracing.clear();
        assert_eq!(head_for_observability(&obs).default_ratio(), 1.0);
    }
}
