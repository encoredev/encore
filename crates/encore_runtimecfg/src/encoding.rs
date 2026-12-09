//! The forms a runtime config is handed to a process in.
//!
//! A process gets its config in `ENCORE_RUNTIME_CONFIG`, or in a file named by
//! `ENCORE_RUNTIME_CONFIG_PATH`. The variable holds the encoded proto in
//! base64, optionally gzipped first and then marked with a `gzip:` prefix; the
//! file holds the encoded proto, gzipped or not.
//!
//! Either can instead hold the config as JSON: its messages as objects with
//! snake_case fields, oneofs as an object holding the one variant set, and
//! the field types `crate::json` describes written as it says. Nothing Encore
//! deploys writes it; it is for writing a config by hand, as a test does.
//! Neither base64 nor an encoded config starts with `{` (as a proto's first
//! byte, it would open a group, which these messages don't have), so JSON is
//! told apart by its first character other than whitespace. In a file that
//! whitespace may be the start of a proto (`\n` is the key of field 1, and
//! its length can be `{`), so there a config that is not valid JSON is read
//! as a proto too.
//!
//! The readers scattered across the tree each accepted a slightly different
//! subset of these. Decoding here accepts all of them, so a config any existing
//! writer produced still reads.

use std::io::{Read, Write};

use base64::Engine;
use prost::Message;

use crate::pb::RuntimeConfig;

/// Marks an `ENCORE_RUNTIME_CONFIG` value whose base64 decodes to gzipped
/// bytes.
const GZIP_PREFIX: &str = "gzip:";

/// The first two bytes of every gzip stream.
///
/// No encoded protobuf message can start with them: `0x1f` would be the key
/// of field 3 with wire type 7, and there is no wire type 7. So a file can be
/// told apart by its first two bytes alone.
const GZIP_MAGIC: [u8; 2] = [0x1f, 0x8b];

/// Why a runtime config could not be decoded.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("not valid base64: {0}")]
    Base64(#[from] base64::DecodeError),

    #[error("not valid gzip data: {0}")]
    Gzip(#[source] std::io::Error),

    #[error("not a valid runtime config: {0}")]
    Proto(#[from] prost::DecodeError),

    #[error("not a valid runtime config in JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Routes(#[from] crate::RouteError),
}

/// Decodes an `ENCORE_RUNTIME_CONFIG` value.
///
/// Every current writer uses standard base64. Some older ones used URL-safe
/// base64 without padding, which the Go SDK still accepts, so that is tried
/// when standard base64 fails. Whitespace is ignored, as Go ignores it, so a
/// value wrapped by `base64` or ending in a newline still decodes.
pub fn decode_env_value(value: &str) -> Result<RuntimeConfig, DecodeError> {
    checked(decode_env_value_unchecked(value)?)
}

fn decode_env_value_unchecked(value: &str) -> Result<RuntimeConfig, DecodeError> {
    let value = value.trim_start();
    if value.starts_with('{') {
        return Ok(serde_json::from_str(value)?);
    }
    let (encoded, gzipped) = match value.strip_prefix(GZIP_PREFIX) {
        Some(rest) => (rest, true),
        None => (value, false),
    };
    let encoded: String = encoded
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&encoded)
        .or_else(|err| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&encoded)
                // Report the standard-encoding error: it is the one a current
                // writer would have produced.
                .map_err(|_| err)
        })?;

    let bytes = if gzipped { gunzip(&bytes)? } else { bytes };
    Ok(RuntimeConfig::decode(bytes.as_slice())?)
}

/// Decodes the contents of a runtime config file: the encoded proto, gzipped
/// or not, or JSON.
pub fn decode_file(bytes: &[u8]) -> Result<RuntimeConfig, DecodeError> {
    checked(decode_file_unchecked(bytes)?)
}

/// `cfg`, if its routes are usable ([`crate::check_routes`]), with origins
/// for the gateways of one written before them
/// ([`crate::origins::fill_legacy`]).
fn checked(mut cfg: RuntimeConfig) -> Result<RuntimeConfig, DecodeError> {
    crate::origins::fill_legacy(&mut cfg);
    crate::check_routes(&cfg)?;
    Ok(cfg)
}

fn decode_file_unchecked(bytes: &[u8]) -> Result<RuntimeConfig, DecodeError> {
    let json = bytes.trim_ascii_start();
    if json.starts_with(b"{") {
        match serde_json::from_slice(json) {
            Ok(cfg) => Ok(cfg),
            // A proto can't start with `{`, but one can start with `\n` and
            // go on with `{`, its first field's length. Report the JSON
            // error if it isn't one: a file that looks like JSON most likely
            // is.
            Err(err) if !bytes.starts_with(b"{") => {
                RuntimeConfig::decode(bytes).map_err(|_| err.into())
            }
            Err(err) => Err(err.into()),
        }
    } else if bytes.starts_with(&GZIP_MAGIC) {
        Ok(RuntimeConfig::decode(gunzip(bytes)?.as_slice())?)
    } else {
        Ok(RuntimeConfig::decode(bytes)?)
    }
}

/// Encodes a runtime config as an `ENCORE_RUNTIME_CONFIG` value.
///
/// Always gzipped: a config sliced for one process still carries the whole
/// infra section, which on a large app outgrows what is comfortable in an
/// environment variable.
pub fn encode_env_value(cfg: &RuntimeConfig) -> String {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&cfg.encode_to_vec())
        .expect("writing to a Vec cannot fail");
    let bytes = gz.finish().expect("writing to a Vec cannot fail");
    format!(
        "{GZIP_PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

fn gunzip(bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut out)
        .map_err(DecodeError::Gzip)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb;

    fn sample() -> RuntimeConfig {
        RuntimeConfig {
            environment: Some(pb::Environment {
                app_id: "app".into(),
                env_name: "prod".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(bytes).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn encoded_values_round_trip() {
        let value = encode_env_value(&sample());
        assert!(value.starts_with(GZIP_PREFIX));
        assert_eq!(decode_env_value(&value).unwrap(), sample());
    }

    #[test]
    fn plain_base64_decodes() {
        let value = base64::engine::general_purpose::STANDARD.encode(sample().encode_to_vec());
        assert_eq!(decode_env_value(&value).unwrap(), sample());
    }

    #[test]
    fn wrapped_base64_decodes() {
        let mut cfg = sample();
        cfg.environment.as_mut().unwrap().app_id = "a".repeat(200);

        // As `base64` writes it: wrapped at 76 columns, ending in a newline.
        let encoded = base64::engine::general_purpose::STANDARD.encode(cfg.encode_to_vec());
        let mut wrapped = String::new();
        for line in encoded.as_bytes().chunks(76) {
            wrapped.push_str(std::str::from_utf8(line).unwrap());
            wrapped.push('\n');
        }
        assert!(wrapped.trim_end().contains('\n'), "the value spans lines");
        assert_eq!(decode_env_value(&wrapped).unwrap(), cfg);

        let gzipped = encode_env_value(&cfg);
        assert_eq!(decode_env_value(&format!("{gzipped}\n")).unwrap(), cfg);
    }

    #[test]
    fn url_safe_base64_decodes() {
        let value =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sample().encode_to_vec());
        assert_eq!(decode_env_value(&value).unwrap(), sample());
    }

    #[test]
    fn raw_and_gzipped_files_decode() {
        let raw = sample().encode_to_vec();
        assert_eq!(decode_file(&raw).unwrap(), sample());
        assert_eq!(decode_file(&gzip(&raw)).unwrap(), sample());
    }

    #[test]
    fn invalid_base64_is_a_base64_error() {
        assert!(matches!(
            decode_env_value("not base64!"),
            Err(DecodeError::Base64(_))
        ));
    }

    #[test]
    fn a_gzip_prefix_over_plain_bytes_is_a_gzip_error() {
        let value = format!(
            "{GZIP_PREFIX}{}",
            base64::engine::general_purpose::STANDARD.encode(sample().encode_to_vec())
        );
        assert!(matches!(
            decode_env_value(&value),
            Err(DecodeError::Gzip(_))
        ));
    }

    /// A config written by hand: enums by name and by number, a oneof with
    /// bytes in base64, a duration, a timestamp, and what it leaves out at
    /// its defaults.
    const JSON: &str = r#"{
        "environment": {"app_id": "app", "env_type": "development", "cloud": 1},
        "infra": {"resources": {"app_secrets": [{
            "rid": "secret", "encore_name": "Key",
            "data": {"source": {"embedded": "aHVudGVyMg=="}}
        }]}},
        "deployment": {
            "deployed_at": "2026-10-18T12:00:00Z",
            "hosted_services": [{"name": "svc"}],
            "graceful_shutdown": {"total": "1.5s"}
        }
    }"#;

    fn json_sample() -> RuntimeConfig {
        RuntimeConfig {
            environment: Some(pb::Environment {
                app_id: "app".into(),
                env_type: pb::environment::Type::Development.into(),
                cloud: 1,
                ..Default::default()
            }),
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    app_secrets: vec![pb::AppSecret {
                        rid: "secret".into(),
                        encore_name: "Key".into(),
                        data: Some(pb::SecretData {
                            source: Some(pb::secret_data::Source::Embedded(b"hunter2".to_vec())),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            deployment: Some(pb::Deployment {
                deployed_at: Some("2026-10-18T12:00:00Z".parse().unwrap()),
                hosted_services: vec![pb::HostedService {
                    name: "svc".into(),
                    ..Default::default()
                }],
                graceful_shutdown: Some(pb::GracefulShutdown {
                    total: Some(prost_types::Duration {
                        seconds: 1,
                        nanos: 500_000_000,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_json_value_decodes() {
        assert_eq!(decode_env_value(JSON).unwrap(), json_sample());
        // Leading whitespace is ignored, as for base64.
        assert_eq!(
            decode_env_value(&format!("\n {JSON}")).unwrap(),
            json_sample()
        );
    }

    #[test]
    fn a_hosted_services_routes_carry_what_telemetry_redacts_of_each() {
        use pb::endpoint::Recording;
        use pb::redaction_rules::Rules;
        let cfg = decode_file(
            br#"{"deployment": {"hosted_services": [{"name": "auth", "routes": [{
                "path": "/auth.Auth/Login", "methods": ["POST"], "endpoint": {
                "name": "auth.Auth.Login", "recording": {"redaction": {"request": [
                    {"rules": {"protobuf": {"paths": [{"elements": [
                        {"field_number": 2, "value_type": "unspecified"},
                        {"field_number": 1, "field_type": "string"}
                    ]}]}}},
                    {"rules": {"json": {"paths": [{"entries": [{"kind": {"object_field": {"field_name": "byName"}}}, {"kind": {"map_value": {}}}, {"kind": {"object_field": {"field_name": "password"}}}]}, {"entries": [{"kind": {"object_field": {"field_name": "by_name"}}}, {"kind": {"map_value": {}}}, {"kind": {"object_field": {"field_name": "password"}}}]}]}}}
                ]}}}
            }, {"path": "/auth.Auth/Reset", "methods": ["POST"], "endpoint": {
                "name": "auth.Auth.Reset", "recording": {"sensitive": {}}}
            }, {"path": "/hooks", "endpoint": {"name": "Hooks"}}, {"path": "/other"}]}]}}"#,
        )
        .unwrap();
        let routes = &cfg.deployment.unwrap().hosted_services[0].routes;
        let recording = |i: usize| routes[i].endpoint.as_ref().unwrap().recording.as_ref();
        let Some(Recording::Redaction(login)) = recording(0) else {
            panic!("{routes:?}");
        };
        let [protobuf, json] = login.request.as_slice() else {
            panic!("{routes:?}");
        };
        let Some(Rules::Protobuf(protobuf)) = &protobuf.rules else {
            panic!("{protobuf:?}");
        };
        let [by_name, password] = protobuf.paths[0].elements.as_slice() else {
            panic!("{protobuf:?}");
        };
        assert_eq!(by_name.value_type, Some(pb::FieldType::Unspecified.into()));
        assert_eq!(password.field_type, i32::from(pb::FieldType::String));
        assert_eq!(password.value_type, None);
        let Some(Rules::Json(json)) = &json.rules else {
            panic!("{json:?}");
        };
        assert_eq!(
            json.paths,
            [
                crate::scrub::Path {
                    entries: vec![
                        crate::scrub::field("byName"),
                        crate::scrub::map_value(),
                        crate::scrub::field("password")
                    ]
                },
                crate::scrub::Path {
                    entries: vec![
                        crate::scrub::field("by_name"),
                        crate::scrub::map_value(),
                        crate::scrub::field("password")
                    ]
                }
            ]
        );
        assert!(login.response.is_empty());
        assert!(matches!(recording(1), Some(Recording::Sensitive(_))));
        assert_eq!(recording(2), None);
        assert_eq!(routes[3].endpoint, None);
    }

    #[test]
    fn an_omit_rule_loads_and_duplicates_are_rejected() {
        let mut value = serde_json::json!({"deployment": {"hosted_services": [{
            "name": "auth", "routes": [{"path": "/login", "endpoint": {"name": "Login", "recording": {"redaction": {
                "request": [{"rules": {"omit": {}}}]
            }}}}]
        }]}});
        decode_file(&serde_json::to_vec(&value).unwrap()).unwrap();
        value["deployment"]["hosted_services"][0]["routes"][0]["endpoint"]["recording"]["redaction"]
            ["response"] = serde_json::json!([
            {"rules": {"omit": {}}}, {"rules": {"omit": {}}}
        ]);
        let err = decode_file(&serde_json::to_vec(&value).unwrap()).unwrap_err();
        assert!(matches!(err, DecodeError::Routes(_)), "{err}");
        assert!(
            err.to_string()
                .contains("response redaction lists omit twice"),
            "{err}"
        );
    }

    #[test]
    fn a_route_listing_a_format_twice_does_not_load() {
        let twice = br#"{"deployment": {"hosted_services": [{"name": "auth", "routes": [{
            "path": "/login", "endpoint": {"name": "Login", "recording": {"redaction": {
            "response": [{"rules": {"json": {}}}, {"rules": {"json": {}}}]}}}
        }]}]}}"#;
        let err = decode_file(twice).unwrap_err();
        assert!(matches!(err, DecodeError::Routes(_)), "{err}");
        assert_eq!(
            err.to_string(),
            r#"route "/login" of service "auth": response redaction lists json twice"#
        );
        let none = br#"{"deployment": {"hosted_services": [{"name": "auth", "routes": [{
            "path": "/login", "endpoint": {"name": "Login", "recording": {"redaction": {
            "request": [{}]}}}
        }]}]}}"#;
        assert!(matches!(decode_file(none), Err(DecodeError::Routes(_))));
    }

    #[test]
    fn a_route_with_an_invalid_scrub_path_does_not_load() {
        let filter = br#"{"deployment": {"hosted_services": [{"name": "auth", "routes": [{
            "path": "/login", "endpoint": {"name": "Login", "recording": {"redaction": {
            "request": [{"rules": {"json": {"paths": [{"entries": [{}]}]}}}]}}}
        }]}]}}"#;
        let err = decode_file(filter).unwrap_err();
        assert!(matches!(err, DecodeError::Routes(_)), "{err}");
        assert_eq!(
            err.to_string(),
            r#"route "/login" of service "auth": request redaction: scrub path entry 0: no kind"#
        );
    }

    #[test]
    fn json_names_where_gateways_in_other_containers_are() {
        let cfg = decode_env_value(
            r#"{"deployment": {"service_discovery": {"gateways": {"admin": {
                "base_url": "http://localhost:8071",
                "auth_methods": [{"auth_method": {"noop": {}}}],
                "origins": ["https://admin.example.com"]
            }}}}}"#,
        )
        .unwrap();
        let discovery = cfg.deployment.unwrap().service_discovery.unwrap();
        let admin = &discovery.gateways["admin"];
        assert_eq!(admin.base_url, "http://localhost:8071");
        assert_eq!(admin.origins, ["https://admin.example.com"]);
        assert_eq!(admin.auth_methods.len(), 1);
    }

    #[test]
    fn a_json_file_decodes() {
        assert_eq!(decode_file(JSON.as_bytes()).unwrap(), json_sample());
        // Leading whitespace is ignored, as in a value.
        for ws in ["\n", " ", "\r\n\t "] {
            assert_eq!(
                decode_file(format!("{ws}{JSON}").as_bytes()).unwrap(),
                json_sample(),
                "{ws:?}"
            );
        }
    }

    #[test]
    fn a_proto_file_that_looks_like_indented_json_decodes() {
        // Field 1, the environment, is 123 bytes long: `\n{`.
        let cfg = RuntimeConfig {
            environment: Some(pb::Environment {
                app_id: "a".repeat(121),
                ..Default::default()
            }),
            ..Default::default()
        };
        let raw = cfg.encode_to_vec();
        assert_eq!(&raw[..2], b"\n{");
        assert_eq!(decode_file(&raw).unwrap(), cfg);
    }

    #[test]
    fn an_invalid_json_file_is_a_json_error() {
        for file in ["{\"environment\": 1}", "\n{\"environment\": 1}"] {
            assert!(
                matches!(decode_file(file.as_bytes()), Err(DecodeError::Json(_))),
                "{file:?}"
            );
        }
    }

    #[test]
    fn json_with_an_unknown_field_is_refused() {
        let err = decode_env_value(r#"{"environment": {"app_idd": "app"}}"#).unwrap_err();
        assert!(err.to_string().contains("unknown field `app_idd`"), "{err}");
    }

    #[test]
    fn json_names_an_enum_by_a_variant_it_has() {
        let err = decode_env_value(r#"{"environment": {"env_type": "staging"}}"#).unwrap_err();
        assert!(
            err.to_string()
                .contains("expected a variant of environment::Type: its name in snake_case"),
            "{err}"
        );
    }

    #[test]
    fn json_writes_bytes_in_base64() {
        let err = decode_env_value(
            r#"{"infra": {"resources": {"app_secrets": [{"data": {"source": {"embedded": "not base64!"}}}]}}}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("standard base64"), "{err}");
    }
}
