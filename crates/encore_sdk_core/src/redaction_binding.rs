//! Shared wire adapter for host SDKs. Payload bytes enter separately from the
//! JSON operation; only redacted payload bytes are serialized in the result.

use base64::{Engine, engine::general_purpose::STANDARD};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use serde::{Deserialize, Serialize};

use crate::redaction::{GrpcInput, GrpcResponseInput, HttpInput, Payload, Redactor};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Request {
    Http {
        method: String,
        target: String,
        #[serde(flatten)]
        operation: HttpOperation,
    },
    Grpc {
        service: String,
        method: String,
        client_streaming: bool,
        server_streaming: bool,
        #[serde(flatten)]
        operation: MessageOperation,
    },
    Topic {
        name: String,
        #[serde(flatten)]
        operation: TopicOperation,
    },
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum TopicOperation {
    Publish,
    Delivery { subscription: String },
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum HttpOperation {
    RequestUrl,
    Exchange {
        response: bool,
        headers: Headers,
        capture: bool,
    },
}

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
enum MessageOperation {
    Exchange {
        response: bool,
        metadata: Headers,
        #[serde(default)]
        trailers: Headers,
        capture: bool,
    },
}

#[doc(hidden)]
pub type Headers = Vec<(String, String)>;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResultValue {
    RequestUrl {
        route: Option<String>,
        path: Option<String>,
        query: Option<String>,
    },
    Http {
        headers: Headers,
        body: Option<Box<Self>>,
    },
    Grpc {
        metadata: Headers,
        message: Option<Box<Self>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        trailers: Option<Headers>,
    },
    Omit,
    Recorded {
        body: String,
        truncated: bool,
    },
    Withheld {
        reason: &'static str,
    },
}

#[doc(hidden)]
pub fn parse_headers<'a>(
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<HeaderMap, &'static str> {
    let mut result = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| "invalid header name")?;
        let value =
            HeaderValue::from_bytes(value.as_bytes()).map_err(|_| "invalid header value")?;
        result.append(name, value);
    }
    Ok(result)
}

#[doc(hidden)]
pub fn text_headers(headers: HeaderMap) -> Result<Headers, &'static str> {
    headers
        .iter()
        .map(|(name, value)| {
            let value =
                std::str::from_utf8(value.as_bytes()).map_err(|_| "non-UTF-8 header value")?;
            Ok((name.as_str().to_owned(), value.to_owned()))
        })
        .collect()
}

fn decode_headers(headers: &Headers) -> Result<HeaderMap, &'static str> {
    parse_headers(
        headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    )
}

impl From<Payload> for ResultValue {
    fn from(value: Payload) -> Self {
        match value {
            Payload::Nothing => Self::Omit,
            Payload::Content { body, truncated } => Self::Recorded {
                body: STANDARD.encode(body),
                truncated,
            },
            Payload::Withheld(reason) => Self::Withheld {
                reason: reason.as_str(),
            },
        }
    }
}

/// Resolve an HTTP request identically for the general redaction API and
/// the Go server span adapter.
pub(crate) fn http_redactor<'a>(
    redactor: &'a Redactor,
    method: &[u8],
    target: &[u8],
) -> Result<crate::redaction::HttpRedactor<'a>, &'static str> {
    let method = Method::from_bytes(method).map_err(|_| "invalid HTTP method")?;
    if !target.starts_with(b"/") || target.contains(&b'#') {
        return Err("invalid HTTP request target");
    }
    let target =
        http::uri::PathAndQuery::try_from(target).map_err(|_| "invalid HTTP request target")?;
    Ok(redactor.http(&method, &target))
}

/// Apply the effective service's redaction policy without exporting telemetry.
pub fn apply(redactor: &Redactor, spec: &[u8], payload: &[u8]) -> Result<Vec<u8>, &'static str> {
    let spec = serde_json::from_slice(spec).map_err(|_| "invalid redaction operation")?;
    let result = match spec {
        Request::Http {
            method,
            target,
            operation,
        } => {
            let http = http_redactor(redactor, method.as_bytes(), target.as_bytes())?;
            match operation {
                HttpOperation::RequestUrl => {
                    let url = http.request_url();
                    ResultValue::RequestUrl {
                        route: url.route,
                        path: url.path,
                        query: url.query,
                    }
                }
                HttpOperation::Exchange {
                    response,
                    headers,
                    capture,
                } => {
                    let headers = decode_headers(&headers)?;
                    let input = HttpInput {
                        headers: &headers,
                        body: capture.then_some(payload),
                    };
                    let safe = if response {
                        http.response(input)
                    } else {
                        http.request(input)
                    };
                    ResultValue::Http {
                        headers: text_headers(safe.headers)?,
                        body: safe.body.map(|v| Box::new(v.into())),
                    }
                }
            }
        }
        Request::Grpc {
            service,
            method,
            client_streaming,
            server_streaming,
            operation,
        } => {
            fn ident(value: &str) -> bool {
                let mut bytes = value.bytes();
                bytes
                    .next()
                    .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                    && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }
            if !service.split('.').all(ident) || !ident(&method) {
                return Err("invalid gRPC method descriptor");
            }
            let rpc = redactor.grpc_method(&service, &method, client_streaming, server_streaming);
            match operation {
                MessageOperation::Exchange {
                    response,
                    metadata,
                    trailers,
                    capture,
                } => {
                    let metadata = decode_headers(&metadata)?;
                    let message = capture.then_some(payload);
                    if response {
                        let trailers = decode_headers(&trailers)?;
                        let safe = rpc.response(GrpcResponseInput {
                            metadata: &metadata,
                            message,
                            trailers: Some(&trailers),
                        });
                        ResultValue::Grpc {
                            metadata: text_headers(safe.metadata)?,
                            message: safe.message.map(|v| Box::new(v.into())),
                            trailers: Some(text_headers(safe.trailers)?),
                        }
                    } else {
                        let safe = rpc.request(GrpcInput {
                            metadata: &metadata,
                            message,
                        });
                        ResultValue::Grpc {
                            metadata: text_headers(safe.metadata)?,
                            message: safe.message.map(|v| Box::new(v.into())),
                            trailers: None,
                        }
                    }
                }
            }
        }
        Request::Topic { name, operation } => {
            let topic = redactor.topic(&name);
            match operation {
                TopicOperation::Publish => topic.publish(payload),
                TopicOperation::Delivery { subscription } => topic.delivery(&subscription, payload),
            }
            .into()
        }
    };
    serde_json::to_vec(&result).map_err(|_| "failed to serialize redaction result")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encore::runtime::v1 as pb;
    use serde_json::{Value, json};

    #[test]
    fn invalid_selectors_fail_without_echoing_input() {
        let redactor = Redactor::from_runtime_config(&pb::RuntimeConfig::default());
        assert_eq!(
            apply(&redactor, br#"{"kind":"http","method":"POST","target":"http://private/path","operation":"request_url"}"#, b""),
            Err("invalid HTTP request target"),
        );
        assert_eq!(
            apply(&redactor, br#"{"kind":"grpc","service":"invalid/service","method":"Get","client_streaming":false,"server_streaming":false,"operation":"exchange","metadata":[],"capture":true,"response":false}"#, b"private"),
            Err("invalid gRPC method descriptor"),
        );
    }

    #[test]
    fn topic_policies_do_not_cross_operations_or_subscriptions() {
        let rule = json!({"rules":{"json":{"paths":[{"entries":[{"kind":{"object_field":{"field_name":"token"}}}]}]}}});
        let config: pb::RuntimeConfig = serde_json::from_value(json!({
            "infra":{"resources":{"pubsub_clusters":[{
                "topics":[
                    {"encore_name":"publish-only","payload_redaction":rule},
                    {"encore_name":"delivery-only"}
                ],
                "subscriptions":[
                    {"topic_encore_name":"publish-only","subscription_encore_name":"unset"},
                    {"topic_encore_name":"publish-only","subscription_encore_name":"omit","payload_redaction":{"rules":{"omit":{}}}},
                    {"topic_encore_name":"delivery-only","subscription_encore_name":"record","payload_redaction":rule},
                    {"topic_encore_name":"delivery-only","subscription_encore_name":"other"}
                ]
            }]}}
        })).unwrap();
        let redactor = Redactor::from_runtime_config(&config);
        let call = |spec: Value| -> Value {
            let data = apply(
                &redactor,
                &serde_json::to_vec(&spec).unwrap(),
                br#"{"token":"private"}"#,
            )
            .unwrap();
            serde_json::from_slice(&data).unwrap()
        };
        assert_eq!(
            call(json!({"kind":"topic","name":"delivery-only","operation":"publish"})),
            json!({"kind":"omit"})
        );
        for (name, subscription) in [
            ("publish-only", "unset"),
            ("publish-only", "omit"),
            ("publish-only", "unknown"),
            ("delivery-only", "other"),
        ] {
            assert_eq!(
                call(
                    json!({"kind":"topic","name":name,"operation":"delivery","subscription":subscription})
                ),
                json!({"kind":"omit"})
            );
        }
        let recorded = json!({"kind":"recorded","body":STANDARD.encode(br#"{"token":"[REDACTED]"}"#),"truncated":false});
        assert_eq!(
            call(json!({"kind":"topic","name":"publish-only","operation":"publish"})),
            recorded
        );
        assert_eq!(
            call(
                json!({"kind":"topic","name":"delivery-only","operation":"delivery","subscription":"record"})
            ),
            recorded
        );
    }

    #[test]
    fn bridge_preserves_bytes_and_applies_each_protocol_policy() {
        let config: pb::RuntimeConfig = serde_json::from_value(json!({
            "deployment": {"hosted_services": [{"name": "app", "routes": [
                {"path": "/items/{id}", "methods": ["POST"], "endpoint": {"name": "items", "recording": {"redaction": {
                    "path_params": ["id"], "request_headers": ["x-token"],
                    "request": [{"rules": {"json": {"paths": [{"entries": [{"kind": {"object_field": {"field_name": "token"}}}]}]}}}]
                }}}},
                {"path": "/probe.Check/Run", "methods": ["POST"], "endpoint": {"name": "run", "recording": {"redaction": {
                    "response_headers": ["x-token"],
                    "request": [{"rules": {"protobuf": {"paths": [{"elements": [{"field_number": 1, "field_type": "string"}]}]}}}],
                    "response": [{"rules": {"protobuf": {"paths": [{"elements": [{"field_number": 1, "field_type": "string"}]}]}}}]
                }}}}
            ]}]},
            "infra": {"resources": {"pubsub_clusters": [{"topics": [{"encore_name": "submitted", "payload_redaction": {"rules": {"json": {"paths": [{"entries": [{"kind": {"object_field": {"field_name": "token"}}}]}]}}}}]}]}}
        })).unwrap();
        let redactor = Redactor::from_runtime_config(&config);
        let call = |spec: Value, original| -> Value {
            serde_json::from_slice(
                &apply(&redactor, &serde_json::to_vec(&spec).unwrap(), original).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            call(
                json!({"kind":"http","method":"POST","target":"/items/raw","operation":"request_url"}),
                b""
            ),
            json!({"kind":"request_url","route":"/items/{id}","path":"/items/REDACTED","query":null}),
        );
        let original = br#"{"token":"private","label":"ok"}"#;
        let expected = json!({"kind":"recorded","body":STANDARD.encode(br#"{"token":"[REDACTED]","label":"ok"}"#),"truncated":false});
        assert_eq!(
            call(
                json!({"kind":"http","method":"POST","target":"/items/raw","operation":"exchange","headers":[],"capture":true,"response":false}),
                original
            ),
            json!({"kind":"http","headers":[],"body":expected})
        );
        assert_eq!(
            call(
                json!({"kind":"topic","name":"submitted","operation":"publish"}),
                original
            ),
            expected
        );
        assert_eq!(
            call(
                json!({"kind":"http","method":"POST","target":"/items/raw","operation":"exchange","headers":[["x-text","café"]],"capture":false,"response":false}),
                b""
            ),
            json!({"kind":"http","headers":[["x-text","café"]],"body":null})
        );
        let mut grpc = json!({"kind":"grpc","service":"probe.Check","method":"Run","client_streaming":false,"server_streaming":true,"operation":"exchange","metadata":[],"capture":true,"response":false});
        let original = b"\x0a\x03raw\x12\x02ok";
        assert_eq!(
            call(grpc.clone(), original),
            json!({"kind":"grpc","metadata":[],"message":{"kind":"recorded","body":STANDARD.encode(b"\x0a\x0a[REDACTED]\x12\x02ok"),"truncated":false}})
        );
        grpc["response"] = json!(true);
        assert_eq!(
            call(grpc.clone(), original),
            json!({"kind":"grpc","metadata":[],"message":{"kind":"withheld","reason":"streaming"},"trailers":[]})
        );
        grpc["capture"] = json!(false);
        grpc["trailers"] = json!([["x-token", "private"]]);
        assert_eq!(
            call(grpc, b""),
            json!({"kind":"grpc","metadata":[],"message":null,"trailers":[["x-token","[REDACTED]"]]}),
        );
    }
}
