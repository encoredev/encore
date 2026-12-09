//! Process isolation for environment and global logging state.

pub(super) fn subprocess(test: &str, case: &str, env: &[(&str, &str)]) -> bool {
    if std::env::var("OTLP_AUTH_TEST_CASE").as_deref() == Ok(case) {
        return true;
    }
    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env("HOME", home.path())
        .env("AWS_CONFIG_FILE", home.path().join("config"))
        .env(
            "AWS_SHARED_CREDENTIALS_FILE",
            home.path().join("credentials"),
        )
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env("GCE_METADATA_HOST", "127.0.0.1:9")
        .env("NO_PROXY", "*")
        .env("OTLP_AUTH_TEST_CASE", case)
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"),
        "{case}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

#[cfg(feature = "runtime-config")]
pub(super) fn header_map_auth() -> encore_runtimecfg::pb::RequestAuth {
    use encore_runtimecfg::pb;
    pb::RequestAuth {
        method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
            headers: [
                (
                    "authorization".into(),
                    pb::SecretData {
                        source: Some(pb::secret_data::Source::Embedded(
                            br#"{"value":"Basic complete-secret"}"#.to_vec(),
                        )),
                        sub_path: Some(pb::secret_data::SubPath::JsonKey("value".into())),
                        ..Default::default()
                    },
                ),
                (
                    "x-api-key".into(),
                    pb::SecretData {
                        source: Some(pb::secret_data::Source::Embedded(b"second-secret".to_vec())),
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            ..Default::default()
        })),
    }
}

// Encoded with the original runtime descriptor at 1644ff22.
#[cfg(feature = "runtime-config")]
pub(super) fn legacy_configs(grpc: bool) -> Vec<encore_runtimecfg::pb::OtlpHttp> {
    use encore_runtimecfg::{
        infracfg::{InfraConfig, map_infra_to_runtime},
        observability::OtlpConfig,
        pb,
    };
    use prost::Message;
    let wire =
        pb::OtlpHttp::decode(&include_bytes!("../../testdata/otlp-legacy-headers.pb")[..]).unwrap();
    let json = serde_json::from_value(serde_json::json!({
        "endpoint": "http://collector.example",
        "headers": {
            "x-key": {"source": {"embedded": "bGl0ZXJhbC1zZWNyZXQ="}},
            "x-env": {"source": {"env": "ENCORE_OTLP_LEGACY_KEY"}}
        }
    }))
    .unwrap();
    let infra: InfraConfig = serde_json::from_value(serde_json::json!({"logs": {"destinations": [{
        "type": if grpc { "otlp_grpc" } else { "otlp_http" }, "endpoint": "http://collector.example",
        "headers": {"x-key": "literal-secret", "x-env": {"$env": "ENCORE_OTLP_LEGACY_KEY"}}
    }]}}))
    .unwrap();
    assert!(!format!("{infra:?}").contains("literal-secret"));
    let runtime = map_infra_to_runtime(infra).unwrap();
    let obs = runtime.deployment.unwrap().observability.unwrap();
    let mapped = match obs.logs[0].otlp_destination().kind.unwrap() {
        pb::telemetry_destination::Kind::OtlpHttp(h) => h,
        pb::telemetry_destination::Kind::OtlpGrpc(g) => {
            pb::OtlpHttp::decode(g.encode_to_vec().as_slice()).unwrap()
        }
    };
    vec![wire, json, mapped]
}

#[cfg(feature = "runtime-config")]
pub(super) fn legacy_auth_configs(grpc: bool) -> Vec<encore_runtimecfg::pb::OtlpHttp> {
    use encore_runtimecfg::{
        infracfg::{InfraConfig, map_infra_to_runtime},
        observability::OtlpConfig,
        pb,
    };
    use prost::Message;
    let wire =
        pb::OtlpHttp::decode(&include_bytes!("../../testdata/otlp-legacy-auth.pb")[..]).unwrap();
    let json = serde_json::from_value(serde_json::json!({
        "endpoint": "https://collector.example", "auth": {"method": {"header": {
            "name": "authorization", "value": {"source": {"env": "ENCORE_OTLP_LEGACY_KEY"}}
        }}}
    }))
    .unwrap();
    let infra: InfraConfig = serde_json::from_value(serde_json::json!({"logs": {"destinations": [{
        "type": if grpc { "otlp_grpc" } else { "otlp_http" }, "endpoint": "https://collector.example", "auth": {
            "type": "header", "name": "authorization", "value": {"$env": "ENCORE_OTLP_LEGACY_KEY"}
        }
    }]}}))
    .unwrap();
    let runtime = map_infra_to_runtime(infra).unwrap();
    let obs = runtime.deployment.unwrap().observability.unwrap();
    let mapped = match obs.logs[0].otlp_destination().kind.unwrap() {
        pb::telemetry_destination::Kind::OtlpHttp(h) => h,
        pb::telemetry_destination::Kind::OtlpGrpc(g) => {
            pb::OtlpHttp::decode(g.encode_to_vec().as_slice()).unwrap()
        }
    };
    vec![wire, json, mapped]
}

// Original-descriptor fixtures accepted by the original runtime.
#[cfg(feature = "runtime-config")]
pub(super) fn legacy_blank_configs(grpc: bool) -> Vec<encore_runtimecfg::pb::OtlpHttp> {
    use encore_runtimecfg::{
        infracfg::{InfraConfig, map_infra_to_runtime},
        observability::OtlpConfig,
        pb,
    };
    use prost::Message;
    let bytes: &[u8] = if grpc {
        include_bytes!("../../testdata/otlp-legacy-blank-grpc.pb")
    } else {
        include_bytes!("../../testdata/otlp-legacy-blank-http.pb")
    };
    let wire = pb::TelemetryDestination::decode(bytes).unwrap();
    let endpoint = |kind| match kind {
        pb::telemetry_destination::Kind::OtlpHttp(h) => h,
        pb::telemetry_destination::Kind::OtlpGrpc(g) => {
            pb::OtlpHttp::decode(g.encode_to_vec().as_slice()).unwrap()
        }
    };
    let mut configs = vec![endpoint(wire.kind.unwrap())];
    for env in [false, true] {
        let (runtime_headers, infra_headers) = if env {
            (
                serde_json::json!({
                    "x-empty": {"source": {"env": "ENCORE_OTLP_LEGACY_EMPTY"}},
                    "x-spaces": {"source": {"env": "ENCORE_OTLP_LEGACY_SPACES"}}
                }),
                serde_json::json!({
                    "x-empty": {"$env": "ENCORE_OTLP_LEGACY_EMPTY"},
                    "x-spaces": {"$env": "ENCORE_OTLP_LEGACY_SPACES"}
                }),
            )
        } else {
            (
                serde_json::json!({
                    "x-empty": {"source": {"embedded": ""}},
                    "x-spaces": {"source": {"embedded": "ICAg"}}
                }),
                serde_json::json!({"x-empty": "", "x-spaces": "   "}),
            )
        };
        configs.push(serde_json::from_value(serde_json::json!({"endpoint": "http://collector.example", "headers": runtime_headers})).unwrap());
        let infra: InfraConfig = serde_json::from_value(serde_json::json!({"logs": {"destinations": [{
            "type": if grpc { "otlp_grpc" } else { "otlp_http" }, "endpoint": "http://collector.example", "headers": infra_headers
        }]}})).unwrap();
        let runtime = map_infra_to_runtime(infra).unwrap();
        let obs = runtime.deployment.unwrap().observability.unwrap();
        configs.push(endpoint(obs.logs[0].otlp_destination().kind.unwrap()));
    }
    configs
}
