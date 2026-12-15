use super::*;
use encore_runtimecfg::pb::{
    endpoint::Recording, hosted_service::Route, redaction_rules::Rules as Format,
};
use http::HeaderName;

fn route(path: &str, method: &str, policy: Recording) -> Route {
    Route {
        path: path.into(),
        methods: vec![method.into()],
        endpoint: Some(pb::Endpoint {
            name: path.into(),
            recording: Some(policy),
            ..Default::default()
        }),
    }
}

fn redactor(routes: Vec<Route>, topics: Vec<pb::PubSubTopic>) -> Redactor {
    Redactor::from_runtime_config(&pb::RuntimeConfig {
        deployment: Some(pb::Deployment {
            hosted_services: vec![pb::HostedService {
                name: "app".into(),
                routes,
                ..Default::default()
            }],
            ..Default::default()
        }),
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                pubsub_clusters: vec![pb::PubSubCluster {
                    topics,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn json_rule() -> pb::RedactionRules {
    use pb::scrub_path::{ObjectField, ScrubEntry, scrub_entry::Kind};
    pb::RedactionRules {
        rules: Some(Format::Json(pb::JsonRules {
            paths: vec![pb::ScrubPath {
                entries: vec![ScrubEntry {
                    kind: Some(Kind::ObjectField(ObjectField {
                        field_name: "token".into(),
                    })),
                }],
            }],
        })),
    }
}

#[test]
fn query_redaction_changes_only_the_matching_values() {
    let names = vec!["token".into(), "pin code".into(), "card".into()];
    for (input, want) in [
        (
            "/pay?%74oken=a=b&&keep=a+b%26c&pin+code=&token=again&",
            "/pay?%74oken=REDACTED&&keep=a+b%26c&pin+code=REDACTED&token=REDACTED&",
        ),
        (
            "/pay?card[number]=1&card%5Bnumber%5D=2&card%255bnumber%255d=3&cards=4",
            "/pay?card[number]=REDACTED&card%5Bnumber%5D=REDACTED&card%255bnumber%255d=REDACTED&cards=4",
        ),
        (
            "/café?=a&token&%73ig=one&sig=two&keep=%zz&pin%20code=three",
            "/café?=a&token&%73ig=REDACTED&sig=REDACTED&keep=%zz&pin%20code=REDACTED",
        ),
    ] {
        assert_eq!(redact_query_with(input, &names), want);
    }
    let unchanged = "/pay?keep=token%3Dsecret&note=hello+world&flag";
    assert!(matches!(
        redact_query_with(unchanged, &names),
        std::borrow::Cow::Borrowed(s) if s == unchanged
    ));
}

#[test]
fn http_preserves_the_path_when_only_query_values_are_sensitive() {
    let r = redactor(
        vec![route(
            "/items/{id}",
            "GET",
            Recording::Redaction(pb::Redaction {
                query: vec!["token".into()],
                ..Default::default()
            }),
        )],
        vec![],
    );
    for (suffix, expected) in [
        ("", None),
        ("?", Some("")),
        ("?sort=a+b%26c", Some("sort=a+b%26c")),
        (
            "?%74oken=secret&sig=value",
            Some("%74oken=REDACTED&sig=REDACTED"),
        ),
    ] {
        let original = format!("/items/42{suffix}");
        let target = original.parse().unwrap();
        let url = r.http(&Method::GET, &target).request_url();
        assert_eq!(url.path.as_deref(), Some("/items/42"));
        assert_eq!(url.query.as_deref(), expected);
        assert_eq!(target.as_str(), original);
    }
}

#[test]
fn http_checks_the_length_of_a_query_only_target_with_its_root_path() {
    let r = redactor(
        vec![route(
            "/",
            "GET",
            Recording::Redaction(pb::Redaction::default()),
        )],
        vec![],
    );
    // The longest PathAndQuery accepted by http is one byte below u16::MAX.
    let target = format!("?{}", "a".repeat(u16::MAX as usize - 2))
        .parse()
        .unwrap();
    let url = r.http(&Method::GET, &target).request_url();
    assert_eq!(url.route.as_deref(), Some("/"));
    assert_eq!(url.path, None);
    assert_eq!(url.query, None);
}

#[test]
fn http_keeps_only_safe_copies() {
    let r = redactor(
        vec![route(
            "/items/{id}",
            "POST",
            Recording::Redaction(pb::Redaction {
                path_params: vec!["id".into()],
                query: vec!["secret".into()],
                request_headers: vec!["X-Request-Token".into()],
                response_headers: vec!["X-Response-Token".into()],
                request: vec![json_rule()],
                response: vec![json_rule()],
                ..Default::default()
            }),
        )],
        vec![],
    );
    let original = "/items/private?secret=hidden&keep=ok".parse().unwrap();
    let http = r.http(&Method::POST, &original);
    assert_eq!(
        http.request_url(),
        RequestUrl {
            route: Some("/items/{id}".into()),
            path: Some("/items/REDACTED".into()),
            query: Some("secret=REDACTED&keep=ok".into()),
        }
    );
    assert_eq!(original.path(), "/items/private");
    let headers = HeaderMap::from_iter([
        (
            header::HeaderName::from_static("x-request-token"),
            HeaderValue::from_static("request"),
        ),
        (
            header::HeaderName::from_static("x-response-token"),
            HeaderValue::from_static("response"),
        ),
        (header::COOKIE, HeaderValue::from_static("session=secret")),
    ]);
    let input = || HttpInput {
        headers: &headers,
        body: Some(br#"{"token":"secret","label":"ok"}"#),
    };
    let request = http.request(input());
    let response = http.response(input());
    assert_eq!(request.headers["x-request-token"], REDACTED);
    assert_eq!(request.headers["x-response-token"], "response");
    assert_eq!(request.headers[header::COOKIE], REDACTED);
    assert_eq!(response.headers["x-response-token"], REDACTED);
    assert_eq!(headers["x-request-token"], "request");
    for body in [request.body, response.body] {
        assert_eq!(
            body,
            Some(Payload::Content {
                body: br#"{"token":"[REDACTED]","label":"ok"}"#.to_vec(),
                truncated: false,
            })
        );
    }
    assert_eq!(
        http.request(HttpInput {
            headers: &headers,
            body: None
        })
        .body,
        None
    );
}

#[test]
fn whole_endpoint_and_unmatched_targets_never_record_values() {
    let r = redactor(
        vec![route(
            "/private/{id}",
            "GET",
            Recording::Sensitive(pb::Sensitive {}),
        )],
        vec![],
    );
    let request = r.http(&Method::GET, &"/private/secret?x=hidden".parse().unwrap());
    let url = request.request_url();
    assert_eq!(url.route.as_deref(), Some("/private/{id}"));
    assert_eq!(url.path.as_deref(), Some("/private/{id}"));
    assert_eq!(url.query, None);
    let headers = HeaderMap::from_iter([(header::USER_AGENT, HeaderValue::from_static("custom"))]);
    let input = || HttpInput {
        headers: &headers,
        body: Some(b"private"),
    };
    let safe = request.request(input());
    assert!(safe.headers.is_empty());
    assert_eq!(safe.body, Some(Payload::Nothing));
    assert!(request.response(input()).headers.is_empty());
    let unknown = r.http(&Method::POST, &"/private/no-policy".parse().unwrap());
    assert!(unknown.request_url().path.is_none());
    assert!(unknown.request(input()).headers.is_empty());
}

#[test]
fn local_credential_recording_still_masks_declared_cookies() {
    let mut r = redactor(
        vec![route(
            "/items",
            "GET",
            Recording::Redaction(pb::Redaction {
                cookies: vec!["private".into()],
                ..Default::default()
            }),
        )],
        vec![],
    );
    r.record_credentials = true;
    r.headers = vec!["x-configured".into()];
    let target = "/items".parse().unwrap();
    let headers = HeaderMap::from_iter([
        (
            header::COOKIE,
            HeaderValue::from_static("private=secret; public=ok"),
        ),
        (
            header::SET_COOKIE,
            HeaderValue::from_static("private=secret; Max-Age=60"),
        ),
        (
            HeaderName::from_static("x-encore-meta-ctx-token"),
            HeaderValue::from_static("secret"),
        ),
        (
            HeaderName::from_static("x-configured"),
            HeaderValue::from_static("secret"),
        ),
    ]);
    let http = r.http(&Method::GET, &target);
    assert_eq!(
        http.request(HttpInput {
            headers: &headers,
            body: None
        })
        .headers[header::COOKIE],
        "private=[REDACTED]; public=ok"
    );
    assert_eq!(
        http.response(HttpInput {
            headers: &headers,
            body: None
        })
        .headers[header::SET_COOKIE],
        "private=[REDACTED]; Max-Age=60"
    );
    r.record_credentials = false;
    let http = r.http(&Method::GET, &target);
    let safe = http
        .request(HttpInput {
            headers: &headers,
            body: None,
        })
        .headers;
    assert_eq!(safe["x-encore-meta-ctx-token"], REDACTED);
    assert_eq!(safe["x-configured"], REDACTED);
}

#[test]
fn http_requires_an_unambiguous_hosted_service() {
    let service = pb::HostedService {
        name: "app".into(),
        routes: vec![route(
            "/items",
            "GET",
            Recording::Redaction(pb::Redaction::default()),
        )],
        ..Default::default()
    };
    for services in [
        vec![],
        vec![
            service.clone(),
            pb::HostedService {
                name: "other".into(),
                ..Default::default()
            },
        ],
    ] {
        let r = Redactor::from_runtime_config(&pb::RuntimeConfig {
            deployment: Some(pb::Deployment {
                hosted_services: services,
                ..Default::default()
            }),
            ..Default::default()
        });
        let target = "/items?secret=raw".parse().unwrap();
        let http = r.http(&Method::GET, &target);
        assert!(http.request_url().path.is_none());
        assert_eq!(
            http.request(HttpInput {
                headers: &HeaderMap::new(),
                body: Some(b"private")
            })
            .body,
            Some(Payload::Nothing)
        );
    }
}

#[test]
fn grpc_does_not_inherit_a_generic_http_route() {
    let r = redactor(
        vec![route(
            "/{*rest}",
            "POST",
            Recording::Redaction(pb::Redaction::default()),
        )],
        vec![],
    );
    assert_eq!(
        r.grpc_method("probe.Probe", "Unknown", false, false)
            .request(GrpcInput {
                metadata: &HeaderMap::new(),
                message: Some(b"\x0a\x03raw")
            })
            .message,
        Some(Payload::Nothing),
    );
}

#[test]
fn descriptor_grpc_uses_deployed_rules_and_streaming_kind() {
    let message = prost_types::DescriptorProto {
        name: Some("Message".into()),
        ..Default::default()
    };
    let method = |name: &str, streaming| prost_types::MethodDescriptorProto {
        name: Some(name.into()),
        input_type: Some(".probe.Message".into()),
        output_type: Some(".probe.Message".into()),
        server_streaming: Some(streaming),
        ..Default::default()
    };
    let pool =
        prost_reflect::DescriptorPool::from_file_descriptor_set(prost_types::FileDescriptorSet {
            file: vec![prost_types::FileDescriptorProto {
                name: Some("probe.proto".into()),
                package: Some("probe".into()),
                syntax: Some("proto3".into()),
                message_type: vec![message],
                service: vec![prost_types::ServiceDescriptorProto {
                    name: Some("Probe".into()),
                    method: vec![method("Check", false), method("Stream", true)],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        })
        .unwrap();
    let svc = pool.get_service_by_name("probe.Probe").unwrap();
    let rules = pb::RedactionRules {
        rules: Some(Format::Protobuf(pb::ProtobufRules {
            paths: vec![pb::FieldPath {
                elements: vec![pb::FieldPathElement {
                    field_number: 1,
                    field_type: pb::FieldType::String as i32,
                    value_type: None,
                }],
            }],
        })),
    };
    let redact = Recording::Redaction(pb::Redaction {
        request: vec![rules.clone()],
        response: vec![rules],
        ..Default::default()
    });
    let r = redactor(
        vec![
            route("/probe.Probe/Check", "POST", redact.clone()),
            route("/probe.Probe/Stream", "POST", redact),
        ],
        vec![],
    );
    let check = svc.methods().find(|m| m.name() == "Check").unwrap();
    let stream = svc.methods().find(|m| m.name() == "Stream").unwrap();
    let bytes = b"\x0a\x03raw\x12\x02ok";
    let expected = Payload::Content {
        body: b"\x0a\x0a[REDACTED]\x12\x02ok".to_vec(),
        truncated: false,
    };
    let headers = HeaderMap::new();
    let incoming = || GrpcInput {
        metadata: &headers,
        message: Some(bytes),
    };
    let outgoing = || GrpcResponseInput {
        metadata: &headers,
        message: Some(bytes),
        trailers: None,
    };
    assert_eq!(
        r.grpc(&check).request(incoming()).message,
        Some(expected.clone())
    );
    assert_eq!(
        r.grpc(&check).response(outgoing()).message,
        Some(expected.clone())
    );
    assert_eq!(r.grpc(&stream).request(incoming()).message, Some(expected));
    assert_eq!(
        r.grpc(&stream).response(outgoing()).message,
        Some(Payload::Withheld(WithholdReason::Streaming))
    );
    assert_eq!(
        r.grpc(&check)
            .request(GrpcInput {
                metadata: &headers,
                message: Some(b"\x0a\xff")
            })
            .message,
        Some(Payload::Withheld(WithholdReason::Malformed))
    );
}

#[test]
fn topic_records_only_redacted_payloads() {
    let r = redactor(
        vec![],
        vec![pb::PubSubTopic {
            encore_name: "submitted".into(),
            payload_redaction: Some(json_rule()),
            ..Default::default()
        }],
    );
    let original = br#"{"token":"secret","label":"ok"}"#;
    assert_eq!(
        r.topic("submitted").publish(original),
        Payload::Content {
            body: br#"{"token":"[REDACTED]","label":"ok"}"#.to_vec(),
            truncated: false,
        }
    );
    assert_eq!(r.topic("unknown").publish(original), Payload::Nothing);
    for malformed in [b"{".as_slice(), b"", b"42"] {
        assert_eq!(
            r.topic("submitted").publish(malformed),
            Payload::Withheld(WithholdReason::Malformed)
        );
    }
    assert_eq!(r.topic("unknown").publish(b""), Payload::Nothing);
}

#[test]
fn topic_redaction_bounds_input_and_validates_past_the_output_limit() {
    let r = redactor(
        vec![],
        vec![pb::PubSubTopic {
            encore_name: "submitted".into(),
            payload_redaction: Some(json_rule()),
            ..Default::default()
        }],
    );
    let topic = r.topic("submitted");
    let input = format!(r#"{{"token":"secret","label":"{}é"}}"#, "a".repeat(8192));
    let capture = topic.publish_redactor();
    let prefix = br#"{"token":"[REDACTED]","label":""#;
    let mut expected = prefix.to_vec();
    expected.extend(std::iter::repeat_n(b'a', 8192));
    assert_eq!(
        capture.record(input.as_bytes(), expected.len() + 1),
        Payload::Content {
            body: expected,
            truncated: true
        }
    );
    assert_eq!(
        capture.record(&input.as_bytes()[..input.len() - 1], prefix.len()),
        Payload::Withheld(WithholdReason::Malformed)
    );

    let oversized = format!(r#"{{"token":"{}"}}"#, "a".repeat(1024 * 1024));
    assert_eq!(
        topic.publish(oversized.as_bytes()),
        Payload::Withheld(WithholdReason::TooLarge)
    );
    assert_eq!(
        r.topic("unknown").publish(oversized.as_bytes()),
        Payload::Nothing
    );
}
