use encore_runtimecfg::pb::{self, telemetry_destination::Kind};
use encore_tail_sampler::{ExportPolicy, Rejection, SamplerConfig};

fn destination() -> pb::TelemetryDestination {
    pb::TelemetryDestination {
        rid: "private-destination".into(),
        kind: Some(Kind::OtlpHttp(pb::OtlpHttp {
            endpoint: "https://private-endpoint.invalid/v1/traces".into(),
            ..Default::default()
        })),
    }
}

#[test]
fn preflight_validates_complete_policy_without_a_runtime() {
    let config = SamplerConfig::default();
    assert!(config.validate().is_ok());
    assert!(
        ExportPolicy::default().validate(&config).is_ok(),
        "empty routes remain valid"
    );
    let policy = ExportPolicy {
        destinations: vec![destination()],
        ..Default::default()
    };
    assert_eq!(
        policy.validate(&config),
        Err(Rejection::PermissionDenied(
            "destination 0: mixed trace/payload HTTP destination requires a root endpoint".into()
        ))
    );
    let mut root = destination();
    let Some(Kind::OtlpHttp(http)) = &mut root.kind else {
        unreachable!()
    };
    http.endpoint = "https://uncontacted.invalid".into();
    let valid = ExportPolicy {
        destinations: vec![root.clone()],
        ..Default::default()
    };
    assert!(
        valid.validate(&config).is_ok(),
        "no runtime or network required"
    );
    let duplicate = ExportPolicy {
        destinations: vec![root.clone(), root],
        ..Default::default()
    };
    assert_eq!(
        duplicate.validate(&config),
        Err(Rejection::PermissionDenied(
            "destination 1: duplicate destination configuration".into()
        ))
    );
    let invalid = SamplerConfig {
        ingest_queue: 0,
        ..config
    };
    let error = ExportPolicy::default().validate(&invalid).unwrap_err();
    assert!(format!("{error:?}").contains("ingest_queue"));
}
