//! A runtime leaves the OpenTelemetry globals to the app.

use encore_sdk_core::encore::runtime::v1 as pb;
use encore_sdk_core::telemetry::opentelemetry::global;
use encore_sdk_core::telemetry::opentelemetry::metrics::MeterProvider as _;
use encore_sdk_core::telemetry::opentelemetry::trace::{Span as _, Tracer as _};

fn config() -> pb::RuntimeConfig {
    use pb::OtlpGrpc;
    use pb::telemetry_destination::Kind;
    pb::RuntimeConfig {
        deployment: Some(pb::Deployment {
            observability: Some(pb::Observability {
                metrics: vec![pb::MetricsProvider {
                    ..encore_runtimecfg::pb::MetricsProvider::from(pb::TelemetryDestination {
                        rid: "m".into(),
                        kind: Some(Kind::OtlpGrpc(OtlpGrpc {
                            auth: None,
                            endpoint: "http://127.0.0.1:1".into(),
                            ..Default::default()
                        })),
                    })
                }],

                telemetry: Some(pb::Telemetry {
                    ..Default::default()
                }),

                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn runtime_leaves_the_otel_globals_unset() {
    let rt = encore_sdk_core::Runtime::builder()
        .with_runtime_config(config())
        .build()
        .unwrap();

    let span = global::tracer("app").start("s");
    assert!(
        !span.span_context().is_valid(),
        "the runtime installed a global tracer provider"
    );

    let provider = rt.resources().meter_provider().expect("metrics exported");
    global::meter("app")
        .u64_counter("calls")
        .build()
        .add(1, &[]);
    provider
        .meter("own")
        .u64_counter("calls")
        .build()
        .add(1, &[]);
    let scopes: Vec<_> = encore_sdk_core::telemetry::testing::collect(provider)
        .into_iter()
        .map(|s| s.scope.name().to_string())
        .collect();
    assert_eq!(
        scopes,
        ["own"],
        "the runtime installed a global meter provider"
    );
}
