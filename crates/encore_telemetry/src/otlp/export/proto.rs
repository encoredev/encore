//! Destinations from a runtime config's `TelemetryDestination`s.

use std::sync::Arc;

use encore_runtimecfg::pb;
use encore_runtimecfg::secretdata;

use super::RequestAuth;
use super::{
    Destination, DestinationConfigError, OtlpGrpcDestination, OtlpHttpDestination, Signal,
};

/// Why a runtime config's telemetry destination is unusable.
#[derive(Debug, thiserror::Error)]
pub enum DestinationError {
    #[error("destination {rid:?}: legacy provider does not export OTLP")]
    UnsupportedProvider { rid: String },
    #[error("destination {rid:?}: {source}")]
    Header {
        rid: String,
        source: secretdata::HeaderError,
    },
    #[error("destination {rid:?}: no kind")]
    NoKind { rid: String },
    #[error("destination {rid:?}: {source}")]
    Config {
        rid: String,
        source: DestinationConfigError,
    },
}

impl DestinationError {
    /// The unusable destination's rid.
    pub fn rid(&self) -> &str {
        match self {
            DestinationError::UnsupportedProvider { rid }
            | DestinationError::NoKind { rid }
            | DestinationError::Config { rid, .. }
            | DestinationError::Header { rid, .. } => rid,
        }
    }
}

/// `destination` as an OTLP destination of `signal`, its header values
/// resolved here. An OTLP/HTTP endpoint without a path gets `signal`'s.
/// Whether an unusable one is skipped or fatal is the caller's to decide.
pub fn destination_from_proto(
    destination: &impl encore_runtimecfg::observability::OtlpConfig,
    signal: Signal,
) -> Result<Arc<dyn Destination>, DestinationError> {
    build_destination(destination, signal, false)
}

/// Builds a destination without HTTP redirects or environment proxy routing.
pub fn direct_destination_from_proto(
    destination: &impl encore_runtimecfg::observability::OtlpConfig,
    signal: Signal,
) -> Result<Arc<dyn Destination>, DestinationError> {
    build_destination(destination, signal, true)
}

fn build_destination(
    destination: &impl encore_runtimecfg::observability::OtlpConfig,
    signal: Signal,
    pin_endpoint: bool,
) -> Result<Arc<dyn Destination>, DestinationError> {
    use pb::telemetry_destination::Kind;
    if destination.is_unsupported_provider() {
        return Err(DestinationError::UnsupportedProvider {
            rid: destination.otlp_destination().rid,
        });
    }
    let destination = destination.otlp_destination();
    let rid = || destination.rid.clone();
    let err = |error| match error {
        ProtoError::Config(source) => DestinationError::Config { rid: rid(), source },
        ProtoError::Header(source) => DestinationError::Header { rid: rid(), source },
    };
    Ok(match &destination.kind {
        Some(Kind::OtlpGrpc(g)) => Arc::new(OtlpGrpcDestination::from_proto(g).map_err(err)?),
        Some(Kind::OtlpHttp(h)) => Arc::new(
            OtlpHttpDestination::from_proto_with_routing(h, signal, pin_endpoint).map_err(err)?,
        ),
        None => return Err(DestinationError::NoKind { rid: rid() }),
    })
}

/// Validates a concrete destination without constructing a client or worker.
/// Header references resolve during this check, as during construction; no
/// workload credentials are acquired. Errors may identify configuration fields.
#[allow(deprecated)]
pub fn validate_destination_from_proto(
    destination: &pb::TelemetryDestination,
) -> Result<(), DestinationError> {
    use pb::telemetry_destination::Kind;
    let rid = || destination.rid.clone();
    let config_err = |source| DestinationError::Config { rid: rid(), source };
    let headers_err = |error| match error {
        ProtoError::Config(source) => config_err(source),
        ProtoError::Header(source) => DestinationError::Header { rid: rid(), source },
    };
    match &destination.kind {
        Some(Kind::OtlpGrpc(g)) => super::grpc::validate_config(
            &g.endpoint,
            resolve_headers(&g.headers, &g.public_headers).map_err(headers_err)?,
            resolve_auth(g.auth.as_ref()).map_err(config_err)?,
        )
        .map_err(config_err),
        Some(Kind::OtlpHttp(h)) => super::http::validate_config(
            &h.endpoint,
            resolve_headers(&h.headers, &h.public_headers).map_err(headers_err)?,
            resolve_auth(h.auth.as_ref()).map_err(config_err)?,
        )
        .map_err(config_err),
        None => Err(DestinationError::NoKind { rid: rid() }),
    }
}

#[allow(deprecated)]
pub(super) fn resolve_auth(
    auth: Option<&pb::RequestAuth>,
) -> Result<Option<RequestAuth>, DestinationConfigError> {
    use pb::request_auth::Method;
    let Some(auth) = auth else { return Ok(None) };
    let invalid = || DestinationConfigError::Auth("empty or invalid request auth");
    Ok(Some(match auth.method.as_ref().ok_or_else(invalid)? {
        Method::Header(h) => {
            if !h.headers.is_empty() {
                if !h.name.is_empty() || h.value.is_some() {
                    return Err(invalid());
                }
                RequestAuth::Headers(
                    secretdata::resolve_headers(&h.headers).map_err(|_| invalid())?,
                )
            } else {
                let value = secretdata::resolve(h.value.as_ref().ok_or_else(invalid)?)
                    .map_err(|_| invalid())?;
                RequestAuth::Header {
                    name: h.name.clone(),
                    value: String::from_utf8(value).map_err(|_| invalid())?,
                }
            }
        }
        Method::AwsSigv4(a) => RequestAuth::AwsSigV4 {
            region: a.region.clone(),
            service: a.service.clone(),
        },
        Method::GoogleAccessToken(_) => RequestAuth::GoogleAccessToken,
    }))
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ProtoError {
    #[error(transparent)]
    Config(#[from] DestinationConfigError),
    #[error(transparent)]
    Header(#[from] secretdata::HeaderError),
}

/// Resolves legacy secrets and checks cross-map collisions before construction.
pub(super) fn resolve_headers(
    legacy: &std::collections::HashMap<String, pb::SecretData>,
    public: &std::collections::HashMap<String, String>,
) -> Result<Vec<(String, String)>, ProtoError> {
    let public_map = super::auth::public_headers(public)?;
    let mut headers = secretdata::resolve_headers(legacy)?;
    if headers
        .iter()
        .any(|(name, _)| public_map.contains_key(name))
    {
        return Err(DestinationConfigError::Auth("legacy and public headers collide").into());
    }
    headers.extend(public.iter().map(|(k, v)| (k.clone(), v.clone())));
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use pb::telemetry_destination::Kind;
    use pb::{OtlpGrpc, OtlpHttp};

    use super::*;

    fn destination(rid: &str, kind: Option<Kind>) -> pb::TelemetryDestination {
        pb::TelemetryDestination {
            rid: rid.into(),
            kind,
        }
    }

    fn build(d: pb::TelemetryDestination) -> Result<String, DestinationError> {
        let validated = validate_destination_from_proto(&d);
        let built = destination_from_proto(&d, Signal::Logs);
        assert_eq!(validated.is_ok(), built.is_ok());
        built.map(|d| d.name().to_owned())
    }

    #[test]
    fn validation_needs_no_client_runtime_or_workload_credentials() {
        let config = destination(
            "google",
            Some(Kind::OtlpHttp(OtlpHttp {
                endpoint: "https://telemetry.googleapis.com".into(),
                auth: Some(pb::RequestAuth {
                    method: Some(pb::request_auth::Method::GoogleAccessToken(
                        pb::GoogleAccessTokenAuth {},
                    )),
                }),
                ..Default::default()
            })),
        );
        validate_destination_from_proto(&config).unwrap();
    }

    #[test]
    fn old_json_secret_errors_are_redacted() {
        for value in [
            serde_json::json!("private-secret"),
            serde_json::json!({"source": {"private-secret": "private-secret"}}),
        ] {
            let json = serde_json::json!({"headers": {"x-key": value}});
            let http = serde_json::from_value::<OtlpHttp>(json.clone()).unwrap_err();
            let grpc = serde_json::from_value::<OtlpGrpc>(json).unwrap_err();
            for error in [http, grpc] {
                assert!(!format!("{error:?}: {error}").contains("private-secret"));
            }
        }
    }

    #[test]
    #[allow(deprecated)]
    fn legacy_resolution_error_keeps_public_header_variant() {
        let d = destination(
            "legacy",
            Some(Kind::OtlpHttp(OtlpHttp {
                endpoint: "http://collector".into(),
                headers: [("x-key".into(), pb::SecretData::default())].into(),
                ..Default::default()
            })),
        );
        assert!(matches!(build(d), Err(DestinationError::Header { .. })));
    }

    #[test]
    fn strict_json_rejects_mixed_auth_even_with_empty_map() {
        for header in [
            serde_json::json!({"name": "authorization", "value": {"source": {"embedded": "c2VjcmV0"}}, "headers": {}}),
            serde_json::json!({"name": "", "headers": {"x-key": {"source": {"embedded": "c2VjcmV0"}}}}),
        ] {
            let json = serde_json::json!({"endpoint": "https://collector.example", "auth": {"method": {"header": header}}});
            assert!(
                !serde_json::from_value::<OtlpHttp>(json.clone())
                    .is_ok_and(|h| OtlpHttpDestination::from_proto(&h, Signal::Logs).is_ok())
            );
            assert!(
                !serde_json::from_value::<OtlpGrpc>(json)
                    .is_ok_and(|g| OtlpGrpcDestination::from_proto(&g).is_ok())
            );
        }
    }

    #[test]
    #[allow(deprecated)]
    fn legacy_secrets_fail_closed_and_cross_map_collisions_are_rejected() {
        let secret = |value: &[u8]| pb::SecretData {
            source: Some(pb::secret_data::Source::Embedded(value.to_vec())),
            ..Default::default()
        };
        for value in [
            pb::SecretData::default(),
            secret(b"\r\nprivate-secret"),
            secret(&[255]),
        ] {
            for grpc in [false, true] {
                let headers = [("x-key".into(), value.clone())].into();
                let kind = if grpc {
                    Kind::OtlpGrpc(OtlpGrpc {
                        endpoint: "http://collector".into(),
                        headers,
                        ..Default::default()
                    })
                } else {
                    Kind::OtlpHttp(OtlpHttp {
                        endpoint: "http://collector".into(),
                        headers,
                        ..Default::default()
                    })
                };
                let err = build(destination("legacy", Some(kind))).unwrap_err();
                assert!(!format!("{err:?}: {err}").contains("private-secret"));
            }
        }
        for grpc in [false, true] {
            let headers = [("X-KEY".into(), secret(b"private-secret"))].into();
            let public_headers = [("x-key".into(), "routing".into())].into();
            let kind = if grpc {
                Kind::OtlpGrpc(OtlpGrpc {
                    endpoint: "http://collector".into(),
                    headers,
                    public_headers,
                    ..Default::default()
                })
            } else {
                Kind::OtlpHttp(OtlpHttp {
                    endpoint: "http://collector".into(),
                    headers,
                    public_headers,
                    ..Default::default()
                })
            };
            assert!(build(destination("collision", Some(kind))).is_err());
        }
    }

    #[test]
    #[allow(deprecated)]
    fn legacy_header_auth_wire_keeps_env_reference_and_rejects_ambiguity() {
        use prost::Message;
        let old = include_bytes!("../../testdata/otlp-legacy-auth.pb");
        let http = OtlpHttp::decode(old.as_slice()).unwrap();
        let grpc = OtlpGrpc::decode(old.as_slice()).unwrap();
        assert_eq!(http.auth, grpc.auth);
        let Some(pb::request_auth::Method::Header(h)) =
            http.auth.as_ref().and_then(|a| a.method.as_ref())
        else {
            panic!("missing legacy auth")
        };
        assert_eq!(h.name, "authorization");
        assert_eq!(
            h.value.as_ref().unwrap().source,
            Some(pb::secret_data::Source::Env(
                "ENCORE_OTLP_LEGACY_KEY".into()
            ))
        );
        for header in [
            pb::HeaderAuth {
                name: "authorization".into(),
                ..Default::default()
            },
            pb::HeaderAuth {
                value: h.value.clone(),
                ..Default::default()
            },
            pb::HeaderAuth {
                headers: [("x-key".into(), pb::SecretData::default())].into(),
                ..h.clone()
            },
        ] {
            let auth = pb::RequestAuth {
                method: Some(pb::request_auth::Method::Header(header)),
            };
            assert!(resolve_auth(Some(&auth)).is_err());
        }
    }

    #[test]
    fn compatibility_old_wire_and_strict_json() {
        use prost::Message;
        // Original headers tag 2: x-key -> SecretData.embedded("token").
        let old = &b"\x12\x10\x0a\x05x-key\x12\x07\x0a\x05token"[..];
        for wire in [
            OtlpHttp::decode(old).unwrap().encode_to_vec(),
            OtlpGrpc::decode(old).unwrap().encode_to_vec(),
        ] {
            assert_eq!(wire, old, "legacy secret headers must survive decoding");
        }
        let old_json = serde_json::json!({
            "endpoint": "https://collector.example",
            "headers": {"x-key": {"source": {"embedded": "dG9rZW4="}}},
            "auth": {"method": {"header": {"name": "authorization", "value": {
                "source": {"embedded": "QmVhcmVyIHNlY3JldA=="}
            }}}}
        });
        let http: OtlpHttp = serde_json::from_value(old_json.clone()).unwrap();
        let grpc: OtlpGrpc = serde_json::from_value(old_json).unwrap();
        assert!(OtlpHttpDestination::from_proto(&http, Signal::Logs).is_ok());
        assert!(OtlpGrpcDestination::from_proto(&grpc).is_ok());
    }

    #[test]
    fn runtime_json_reads_public_and_secret_maps() {
        let json = serde_json::json!({
            "endpoint": "https://collector",
            "public_headers": {"x-team": "$env-is-literal"},
            "auth": {"method": {"header": {"headers": {
                "x-key": {"source": {"embedded": "dG9rZW4="}}
            }}}}
        });
        let http = serde_json::from_value::<OtlpHttp>(json.clone()).unwrap();
        let grpc = serde_json::from_value::<OtlpGrpc>(json).unwrap();
        assert_eq!(http.public_headers["x-team"], "$env-is-literal");
        assert_eq!(grpc.public_headers, http.public_headers);
        assert!(OtlpHttpDestination::from_proto(&http, Signal::Logs).is_ok());
        assert!(OtlpGrpcDestination::from_proto(&grpc).is_ok());
        for fields in [
            serde_json::json!({"headers": {"x-key": "not-secret-data"}}),
            serde_json::json!({"public_headers": {"x-key": {"env": "KEY"}}}),
            serde_json::json!({"unknown": {}}),
        ] {
            assert!(serde_json::from_value::<OtlpHttp>(fields.clone()).is_err());
            assert!(serde_json::from_value::<OtlpGrpc>(fields).is_err());
        }
    }

    #[test]
    fn accepts_public_and_secret_header_wire_contract() {
        use prost::Message;

        // RequestAuth.header (1), HeaderAuth.headers (3), SecretData.embedded (1).
        let auth =
            pb::RequestAuth::decode(&b"\x0a\x12\x1a\x10\x0a\x05x-key\x12\x07\x0a\x05token"[..])
                .unwrap();
        let Some(pb::request_auth::Method::Header(h)) = &auth.method else {
            panic!("missing auth map")
        };
        assert_eq!(h.headers.len(), 1);
        assert_eq!(
            h.headers["x-key"].source,
            Some(pb::secret_data::Source::Embedded(b"token".to_vec()))
        );
        let http = OtlpHttp::decode(&b"\x22\x0b\x0a\x06x-team\x12\x01t"[..]).unwrap();
        let grpc = OtlpGrpc::decode(&b"\x22\x0b\x0a\x06x-team\x12\x01t"[..]).unwrap();
        assert_eq!(http.public_headers.len(), 1);
        assert_eq!(http.public_headers["x-team"], "t");
        assert_eq!(grpc.public_headers, http.public_headers);
        for kind in [
            Kind::OtlpHttp(OtlpHttp {
                endpoint: "https://customer.example".into(),
                auth: Some(auth.clone()),
                ..http
            }),
            Kind::OtlpGrpc(OtlpGrpc {
                endpoint: "https://customer.example".into(),
                auth: Some(auth.clone()),
                ..grpc
            }),
        ] {
            assert!(build(destination("wire", Some(kind))).is_ok());
        }
    }

    #[test]
    fn builds_grpc_and_http() {
        let grpc = destination(
            "grpc",
            Some(Kind::OtlpGrpc(OtlpGrpc {
                auth: None,
                endpoint: "http://localhost:4317".into(),
                ..Default::default()
            })),
        );
        let http = destination(
            "http",
            Some(Kind::OtlpHttp(OtlpHttp {
                auth: None,
                endpoint: "http://localhost:4318".into(),
                ..Default::default()
            })),
        );
        assert_eq!(build(grpc).unwrap(), "otlp-grpc");
        assert_eq!(build(http).unwrap(), "otlp-http");
    }

    #[test]
    fn legacy_provider_is_reported_as_unsupported() {
        let provider = pb::TracingProvider {
            rid: "encore".into(),
            provider: Some(pb::tracing_provider::Provider::Encore(
                pb::tracing_provider::EncoreTracingProvider::default(),
            )),
            ..Default::default()
        };
        let err = destination_from_proto(&provider, Signal::Traces)
            .err()
            .unwrap();
        assert!(matches!(err, DestinationError::UnsupportedProvider { .. }));
        assert_eq!(err.rid(), "encore");
    }

    #[test]
    fn rejects_unusable_destinations() {
        let unset = pb::SecretData {
            source: Some(pb::secret_data::Source::Env(
                "ENCORE_OTLP_UNSET_HEADER".into(),
            )),
            ..Default::default()
        };
        let err = build(destination("none", None)).unwrap_err();
        assert!(matches!(&err, DestinationError::NoKind { .. }), "{err}");
        assert_eq!(err.rid(), "none");

        let bad = destination(
            "bad",
            Some(Kind::OtlpHttp(OtlpHttp {
                auth: None,
                endpoint: "not a url".into(),
                ..Default::default()
            })),
        );
        let err = build(bad).unwrap_err();
        assert!(matches!(&err, DestinationError::Config { .. }), "{err}");
        assert_eq!(err.rid(), "bad");

        let unset = destination(
            "unset",
            Some(Kind::OtlpGrpc(OtlpGrpc {
                auth: Some(pb::RequestAuth {
                    method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                        headers: [("authorization".into(), unset)].into(),
                        ..Default::default()
                    })),
                }),
                endpoint: "https://localhost:4317".into(),
                ..Default::default()
            })),
        );
        let err = build(unset).unwrap_err();
        assert!(matches!(&err, DestinationError::Config { .. }), "{err}");
        assert_eq!(err.rid(), "unset");
    }
    #[test]
    #[allow(deprecated)]
    fn auth_header_secrets_resolve_at_construction() {
        let variable = "ENCORE_TEST_OTLP_AUTH_HEADER_1030";
        let case = std::env::var("OTLP_AUTH_TEST_CASE").unwrap_or_default();
        if !matches!(
            case.as_str(),
            "header-present"
                | "header-absent"
                | "header-empty"
                | "header-spaces"
                | "header-injected"
        ) {
            for (case, env) in [
                (
                    "header-present",
                    vec![(variable, "Bearer environment-secret")],
                ),
                ("header-absent", vec![]),
                ("header-empty", vec![(variable, "")]),
                ("header-spaces", vec![(variable, "   ")]),
                (
                    "header-injected",
                    vec![(variable, "\r\nprivate-injected-secret")],
                ),
            ] {
                super::super::test_support::subprocess(
                    "otlp::export::proto::tests::auth_header_secrets_resolve_at_construction",
                    case,
                    &env,
                );
            }
            return;
        }
        let secret = pb::SecretData {
            source: Some(pb::secret_data::Source::Env(variable.into())),
            ..Default::default()
        };
        for grpc in [false, true] {
            for shape in [0, 1, 2] {
                let headers = if shape == 0 {
                    [("authorization".into(), secret.clone())].into()
                } else {
                    Default::default()
                };
                let auth = if shape == 0 {
                    None
                } else {
                    Some(pb::RequestAuth {
                        method: Some(pb::request_auth::Method::Header(if shape == 1 {
                            pb::HeaderAuth {
                                name: "authorization".into(),
                                value: Some(secret.clone()),
                                ..Default::default()
                            }
                        } else {
                            pb::HeaderAuth {
                                headers: [("authorization".into(), secret.clone())].into(),
                                ..Default::default()
                            }
                        })),
                    })
                };
                let kind = if grpc {
                    Kind::OtlpGrpc(OtlpGrpc {
                        endpoint: "https://collector.example".into(),
                        headers,
                        auth,
                        ..Default::default()
                    })
                } else {
                    Kind::OtlpHttp(OtlpHttp {
                        endpoint: "https://collector.example".into(),
                        headers,
                        auth,
                        ..Default::default()
                    })
                };
                let result = build(destination("env-secret", Some(kind)));
                if case == "header-present"
                    || shape == 0 && matches!(case.as_str(), "header-empty" | "header-spaces")
                {
                    assert!(result.is_ok());
                } else {
                    let error = result.unwrap_err();
                    let error = format!("{error:?}: {error}");
                    assert!(!error.contains(variable));
                    assert!(!error.contains("private-injected-secret"));
                }
            }
        }
    }

    #[test]
    fn empty_and_invalid_auth_are_not_treated_as_absent() {
        use pb::request_auth::Method;
        let header = |name: &str, value: Option<pb::SecretData>| pb::RequestAuth {
            method: Some(Method::Header(pb::HeaderAuth {
                headers: [(name.into(), value.unwrap_or_default())].into(),
                ..Default::default()
            })),
        };
        let secret = |value: &str| {
            Some(pb::SecretData {
                source: Some(pb::secret_data::Source::Embedded(value.as_bytes().to_vec())),
                ..Default::default()
            })
        };
        for auth in [
            pb::RequestAuth::default(),
            header("authorization", None),
            header("bad name", secret("secret")),
            header("authorization", secret("")),
            header("authorization", secret("\r\ninjected: secret")),
            pb::RequestAuth {
                method: Some(Method::AwsSigv4(pb::AwsSigV4Auth::default())),
            },
        ] {
            for grpc in [false, true] {
                let kind = if grpc {
                    Kind::OtlpGrpc(OtlpGrpc {
                        endpoint: "https://customer.example".into(),
                        auth: Some(auth.clone()),
                        ..Default::default()
                    })
                } else {
                    Kind::OtlpHttp(OtlpHttp {
                        endpoint: "https://customer.example".into(),
                        auth: Some(auth.clone()),
                        ..Default::default()
                    })
                };
                assert!(build(destination("invalid", Some(kind))).is_err());
            }
        }
    }

    #[test]
    fn header_bundles_fail_closed_without_disclosing_secrets() {
        let secret = |value: &[u8]| pb::SecretData {
            source: Some(pb::secret_data::Source::Embedded(value.to_vec())),
            ..Default::default()
        };
        let invalid_headers: [std::collections::HashMap<String, pb::SecretData>; 11] = [
            Default::default(),
            [("x-key".into(), pb::SecretData::default())].into(),
            [(
                "x-key".into(),
                pb::SecretData {
                    source: Some(pb::secret_data::Source::Env(
                        "ENCORE_OTLP_MISSING_BUNDLE_SECRET".into(),
                    )),
                    ..Default::default()
                },
            )]
            .into(),
            [("x-key".into(), secret(&[0xff]))].into(),
            [("x-key".into(), secret(b"\r\nprivate-secret"))].into(),
            [("x-key".into(), secret(b""))].into(),
            [("bad name".into(), secret(b"private-secret"))].into(),
            [("Host".into(), secret(b"private-secret"))].into(),
            [("grpc-timeout".into(), secret(b"private-secret"))].into(),
            [
                ("X-Key".into(), secret(b"private-secret")),
                ("x-key".into(), secret(b"other-secret")),
            ]
            .into(),
            [("X-Public".into(), secret(b"private-secret"))].into(),
        ];
        for mut headers in invalid_headers {
            if !headers.is_empty() {
                headers.insert("x-valid".into(), secret(b"valid-secret"));
            }
            for grpc in [false, true] {
                let auth = Some(pb::RequestAuth {
                    method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                        headers: headers.clone(),
                        ..Default::default()
                    })),
                });
                let headers = [("x-public".into(), "routing".into())].into();
                let kind = if grpc {
                    Kind::OtlpGrpc(OtlpGrpc {
                        endpoint: "https://customer.example".into(),
                        auth,
                        public_headers: headers,
                        ..Default::default()
                    })
                } else {
                    Kind::OtlpHttp(OtlpHttp {
                        endpoint: "https://customer.example".into(),
                        auth,
                        public_headers: headers,
                        ..Default::default()
                    })
                };
                let error = build(destination("invalid", Some(kind))).unwrap_err();
                assert_eq!(error.rid(), "invalid");
                let error = format!("{error:?}: {error}");
                for sensitive in [
                    "private-secret",
                    "other-secret",
                    "valid-secret",
                    "ENCORE_OTLP_MISSING_BUNDLE_SECRET",
                ] {
                    assert!(!error.contains(sensitive), "{error}");
                }
            }
        }
    }

    #[test]
    fn public_and_secret_headers_reject_reserved_names_on_both_transports() {
        for name in [
            "trailer",
            "Upgrade",
            "Keep-Alive",
            "proxy-connection",
            "Proxy-Authorization",
            "x-encore",
            "X-Encore-Test",
        ] {
            for grpc in [false, true] {
                for secret in [false, true] {
                    let headers = if secret {
                        Default::default()
                    } else {
                        [(name.into(), "routing".into())].into()
                    };
                    let auth = secret.then(|| pb::RequestAuth {
                        method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                            headers: [(
                                name.into(),
                                pb::SecretData {
                                    source: Some(pb::secret_data::Source::Embedded(
                                        b"private-token".to_vec(),
                                    )),
                                    ..Default::default()
                                },
                            )]
                            .into(),
                            ..Default::default()
                        })),
                    });
                    let kind = if grpc {
                        Kind::OtlpGrpc(OtlpGrpc {
                            endpoint: "https://customer.example".into(),
                            public_headers: headers,
                            auth,
                            ..Default::default()
                        })
                    } else {
                        Kind::OtlpHttp(OtlpHttp {
                            endpoint: "https://customer.example".into(),
                            public_headers: headers,
                            auth,
                            ..Default::default()
                        })
                    };
                    assert!(
                        build(destination("reserved", Some(kind))).is_err(),
                        "{name}: grpc={grpc}, secret={secret}"
                    );
                }
            }
        }
    }

    #[test]
    fn compatibility_docs_describe_additive_fields() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let path = "crates/encore_telemetry/src/docs/adr/0010-request-auth-for-otlp.md";
        let doc = std::fs::read_to_string(root.join(path)).unwrap();
        assert!(doc.contains("public_headers"));
        assert!(!doc.contains("Before startup, move every old literal secret"));
        assert!(!doc.contains("Rebuild all app and collector images"));
    }

    #[test]
    #[allow(deprecated)]
    fn infra_root_literal_headers_remain_secret_without_auth() {
        use encore_runtimecfg::infracfg::{InfraConfig, map_infra_to_runtime};
        use encore_runtimecfg::observability::OtlpConfig;
        for transport in ["otlp_http", "otlp_grpc"] {
            let infra: InfraConfig =
                serde_json::from_value(serde_json::json!({"logs": {"destinations": [{
                    "type": transport,
                    "endpoint": "http://collector.example:4317",
                    "headers": {"x-api-key": "old-literal-credential", "x-env": "$env-is-literal"}
                }]}}))
                .unwrap();
            let runtime = map_infra_to_runtime(infra).unwrap();
            let obs = runtime.deployment.unwrap().observability.unwrap();
            let destination = obs.logs[0].otlp_destination();
            let (endpoint, headers, auth) = match (&destination.kind, transport) {
                (Some(Kind::OtlpHttp(h)), "otlp_http") => (&h.endpoint, &h.headers, &h.auth),
                (Some(Kind::OtlpGrpc(g)), "otlp_grpc") => (&g.endpoint, &g.headers, &g.auth),
                _ => panic!("wrong transport"),
            };
            assert_eq!(endpoint, "http://collector.example:4317");
            assert_eq!(headers.len(), 2);
            assert_eq!(
                secretdata::resolve(&headers["x-api-key"]).unwrap(),
                b"old-literal-credential"
            );
            assert_eq!(
                secretdata::resolve(&headers["x-env"]).unwrap(),
                b"$env-is-literal"
            );
            assert!(auth.is_none());
            assert!(destination_from_proto(&destination, Signal::Logs).is_ok());
        }
    }

    #[test]
    fn infra_empty_header_auth_fails_at_exporter_construction() {
        use encore_runtimecfg::infracfg::{InfraConfig, map_infra_to_runtime};
        use encore_runtimecfg::observability::OtlpConfig;
        for transport in ["otlp_http", "otlp_grpc"] {
            let infra: InfraConfig =
                serde_json::from_value(serde_json::json!({"logs": {"destinations": [{
                    "type": transport,
                    "endpoint": "https://collector.example",
                    "auth": {"type": "header", "headers": {}}
                }]}}))
                .unwrap();
            let runtime = map_infra_to_runtime(infra).unwrap();
            let obs = runtime.deployment.unwrap().observability.unwrap();
            let destination = obs.logs[0].otlp_destination();
            let auth = match &destination.kind {
                Some(Kind::OtlpHttp(h)) => &h.auth,
                Some(Kind::OtlpGrpc(g)) => &g.auth,
                _ => panic!("missing destination"),
            };
            assert!(matches!(auth.as_ref().and_then(|a| a.method.as_ref()),
                Some(pb::request_auth::Method::Header(h)) if h.headers.is_empty()));
            assert!(matches!(
                build(destination),
                Err(DestinationError::Config {
                    source: DestinationConfigError::Auth(_),
                    ..
                })
            ));
        }
    }

    #[test]
    fn infra_header_rules_fail_closed_and_preserve_public_http() {
        use encore_runtimecfg::infracfg::{InfraConfig, map_infra_to_runtime};
        for transport in ["otlp_http", "otlp_grpc"] {
            for (headers, auth, usable) in [
                (
                    serde_json::json!({"x-team": "$env-is-literal"}),
                    serde_json::Value::Null,
                    true,
                ),
                (
                    serde_json::json!({}),
                    serde_json::json!({"type": "header", "headers": {"x-key": {"$env": "MISSING_INFRA_HEADER"}}}),
                    false,
                ),
                (
                    serde_json::json!({"X-KEY": "routing"}),
                    serde_json::json!({"type": "header", "headers": {"x-key": "private-token"}}),
                    false,
                ),
                (
                    serde_json::json!({"AUTHORIZATION": "routing"}),
                    serde_json::json!({"type": "header", "headers": {"authorization": "private-token"}}),
                    false,
                ),
            ] {
                let endpoint = if usable {
                    "http://collector.example"
                } else {
                    "https://collector.example"
                };
                let mut config = serde_json::json!({"type": transport, "endpoint": endpoint, "public_headers": headers});
                if !auth.is_null() {
                    config["auth"] = auth;
                }
                let infra: InfraConfig =
                    serde_json::from_value(serde_json::json!({"logs": {"destinations": [config]}}))
                        .unwrap();
                let result = map_infra_to_runtime(infra).map(|runtime| {
                    let obs = runtime.deployment.unwrap().observability.unwrap();
                    destination_from_proto(&obs.logs[0], Signal::Logs).is_ok()
                });
                assert_eq!(result.unwrap_or(false), usable, "{transport} {endpoint}");
            }
        }
    }

    #[test]
    fn workload_auth_is_lazy_and_applies_to_every_signal() {
        use pb::request_auth::Method;
        for signal in [Signal::Traces, Signal::Logs, Signal::Metrics] {
            for auth in [
                Method::GoogleAccessToken(pb::GoogleAccessTokenAuth {}),
                Method::AwsSigv4(pb::AwsSigV4Auth {
                    region: "us-east-1".into(),
                    service: "xray".into(),
                }),
            ] {
                let endpoint = match auth {
                    Method::GoogleAccessToken(_) => "https://telemetry.googleapis.com",
                    _ => "https://otlp.us-east-1.amazonaws.com",
                };
                let d = destination(
                    "dynamic",
                    Some(Kind::OtlpHttp(OtlpHttp {
                        endpoint: endpoint.into(),
                        auth: Some(pb::RequestAuth {
                            method: Some(auth.clone()),
                        }),
                        ..Default::default()
                    })),
                );
                assert!(destination_from_proto(&d, signal).is_ok());
                let d = destination(
                    "dynamic",
                    Some(Kind::OtlpGrpc(OtlpGrpc {
                        endpoint: endpoint.into(),
                        auth: Some(pb::RequestAuth {
                            method: Some(auth.clone()),
                        }),
                        ..Default::default()
                    })),
                );
                assert_eq!(
                    destination_from_proto(&d, signal).is_ok(),
                    matches!(auth, Method::GoogleAccessToken(_))
                );
            }
        }
    }
}
