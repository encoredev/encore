//! The headers of the endpoints exposed on a gateway: what its CORS policy
//! allows and exposes besides its own lists, when `auto_allow_headers` and
//! `auto_expose_headers` say to, as Encore v1 always did.
//!
//! An endpoint's headers come from its API spec: an OpenAPI operation's
//! header parameters and its responses' headers, and the header fields of an
//! endpoint written with Encore's API framework. GraphQL endpoints name none.
//! A gRPC endpoint is called from a browser with gRPC-Web, which the gateway
//! bridges (gateway ADR 0011), so it takes and returns gRPC-Web's headers.
//! Only endpoints exposed on the gateway count: one exposed elsewhere is
//! never called from a browser through it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::Value;

use crate::ir::{ServiceApi, SpecContent};

/// The headers a gRPC-Web client sends besides its content type: its marker
/// and user agent, its deadline, and its compression.
pub const GRPC_WEB_REQUEST_HEADERS: [&str; 5] = [
    "x-grpc-web",
    "x-user-agent",
    "grpc-timeout",
    "grpc-encoding",
    "grpc-accept-encoding",
];

/// The headers a gRPC-Web client reads: the status, which a call that fails
/// at once gets in its headers rather than in the body's trailers.
pub const GRPC_WEB_RESPONSE_HEADERS: [&str; 3] =
    ["grpc-status", "grpc-message", "grpc-status-details-bin"];

/// The OpenAPI operations that declare headers, keyed by operationId.
/// Shared by the parser's snapshots, independent of gateway exposure.
pub type OpenApiHeaders = Arc<BTreeMap<String, EndpointHeaders>>;

/// The headers the endpoints exposed on a gateway take and return, in lower
/// case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndpointHeaders {
    /// Request headers: what a browser must be allowed to send.
    pub request: BTreeSet<String>,
    /// Response headers: what a page must be allowed to read.
    pub response: BTreeSet<String>,
}

/// The headers of the endpoints `apis` declare that are exposed on
/// `gateway`.
pub fn endpoint_headers(apis: &[ServiceApi], gateway: &str) -> EndpointHeaders {
    let mut headers = EndpointHeaders::default();
    for spec in apis.iter().flat_map(|api| &api.specs) {
        let mut exposed = spec
            .endpoints
            .iter()
            .filter(|ep| ep.exposed_on.iter().any(|g| g == gateway))
            .map(|ep| ep.name.as_str());
        match &spec.content {
            Some(SpecContent::Encore(api)) => {
                let names = exposed.collect::<BTreeSet<_>>();
                if !names.is_empty() {
                    encore_headers(api, &names, &mut headers);
                }
            }
            Some(SpecContent::OpenApi { .. }) => {
                let Some(by_operation) = &spec.openapi_headers else {
                    continue;
                };
                for op in exposed.filter_map(|name| by_operation.get(name)) {
                    headers.request.extend(op.request.iter().cloned());
                    headers.response.extend(op.response.iter().cloned());
                }
            }
            Some(SpecContent::Grpc { .. }) => {
                if exposed.next().is_none() {
                    continue;
                }
                headers
                    .request
                    .extend(GRPC_WEB_REQUEST_HEADERS.map(str::to_string));
                headers
                    .response
                    .extend(GRPC_WEB_RESPONSE_HEADERS.map(str::to_string));
            }
            Some(SpecContent::GraphQl { .. }) | None => {}
        }
    }
    headers
}

/// The header fields of the framework endpoints named `exposed`.
fn encore_headers(
    api: &encore_apimodel::ServiceApi,
    exposed: &BTreeSet<&str>,
    headers: &mut EndpointHeaders,
) {
    for ep in api
        .endpoints
        .iter()
        .filter(|ep| exposed.contains(ep.name.as_str()))
    {
        for param in ep.request.iter().flat_map(|req| &req.header) {
            headers.request.insert(param.name.to_ascii_lowercase());
        }
        for param in ep.response.iter().flat_map(|resp| &resp.header) {
            headers.response.insert(param.name.to_ascii_lowercase());
        }
    }
}

/// Collect headers while the document is parsed. Gateway exposure can
/// change independently, so it is applied only in `endpoint_headers`.
pub(crate) fn operation_headers(
    doc: &Value,
    item: &serde_json::Map<String, Value>,
    op: &serde_json::Map<String, Value>,
) -> EndpointHeaders {
    let mut headers = EndpointHeaders::default();
    let shared = item.get("parameters").and_then(Value::as_array);
    let own = op.get("parameters").and_then(Value::as_array);
    for param in shared.into_iter().chain(own).flatten() {
        let param = resolve(doc, param);
        if param.get("in").and_then(Value::as_str) == Some("header")
            && let Some(name) = param.get("name").and_then(Value::as_str)
        {
            headers.request.insert(name.to_ascii_lowercase());
        }
    }
    let responses = op.get("responses").and_then(Value::as_object);
    let responses = responses
        .into_iter()
        .flatten()
        .filter(|(status, _)| !status.starts_with("x-"));
    for (_, response) in responses {
        let response = resolve(doc, response);
        if let Some(names) = response.get("headers").and_then(Value::as_object) {
            headers
                .response
                .extend(names.keys().map(|name| name.to_ascii_lowercase()));
        }
    }
    headers
}

/// `value`, or what its `$ref` into `doc` names, followed through any
/// `$ref` there. A reference outside the document, to nothing, or back to
/// one already followed, is the value itself.
fn resolve<'a>(doc: &'a Value, mut value: &'a Value) -> &'a Value {
    let mut followed = BTreeSet::new();
    while let Some(pointer) = value
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix('#'))
    {
        if !followed.insert(pointer) {
            break;
        }
        match doc.pointer(pointer) {
            Some(next) => value = next,
            None => break,
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{EndpointEncoding, ExtractedEndpoint, HttpPath, PathSegment, SpecOutput};

    fn endpoint(name: &str, exposed_on: &[&str]) -> ExtractedEndpoint {
        ExtractedEndpoint {
            name: name.into(),
            doc: None,
            tags: Vec::new(),
            kv_tags: Default::default(),
            raw: false,
            stream: false,
            spec_index: 0,
            exposed_on: exposed_on.iter().map(|g| g.to_string()).collect(),
            exposed: Vec::new(),
            encoding: EndpointEncoding::RawHttp {
                methods: vec!["GET".into()],
                path: HttpPath {
                    segments: vec![PathSegment::Literal("x".into())],
                },
            },
            sensitive: false,
            redaction: None,
            handler: None,
            body_limit: None,
        }
    }

    #[test]
    fn only_the_endpoints_exposed_on_the_gateway_count() {
        let doc = serde_json::json!({
            "openapi": "3.0.0",
            "paths": {
                "x-drafts": {
                    "get": {
                        "operationId": "list",
                        "responses": { "200": { "headers": { "X-Draft": {} } } }
                    }
                },
                "/orders": {
                    "parameters": [{ "name": "X-Tenant", "in": "header" }],
                    "get": {
                        "operationId": "list",
                        "parameters": [
                            { "$ref": "#/components/parameters/Key" },
                            { "$ref": "#/components/parameters/Loop" },
                            { "name": "page", "in": "query" }
                        ],
                        "responses": {
                            "200": { "$ref": "#/components/responses/Listed" },
                            "x-internal": { "headers": { "X-Debug-Token": {} } }
                        }
                    },
                    "delete": {
                        "operationId": "purge",
                        "parameters": [{ "name": "X-Admin-Token", "in": "header" }],
                        "responses": { "204": { "headers": { "X-Purged": {} } } }
                    }
                }
            },
            "components": {
                // References to references, and one to itself.
                "parameters": {
                    "Key": { "$ref": "#/components/parameters/ApiKey" },
                    "ApiKey": { "name": "X-Api-Key", "in": "header" },
                    "Loop": { "$ref": "#/components/parameters/Loop" }
                },
                "responses": {
                    "Listed": { "$ref": "#/components/responses/Paged" },
                    "Paged": { "headers": { "X-Total-Count": {} } }
                }
            }
        });
        let (parsed, _) = crate::apispec::openapi::parse(0, "openapi.json", &doc.to_string());
        let parsed = parsed.unwrap();
        let api = ServiceApi {
            service: "orders".into(),
            specs: vec![SpecOutput {
                openapi_headers: Some(parsed.openapi_headers),
                content: Some(SpecContent::OpenApi {
                    json: parsed.json,
                    file: "openapi.json".into(),
                }),
                endpoints: vec![endpoint("list", &["api"]), endpoint("purge", &["admin"])],
            }],
        };

        let api_headers = endpoint_headers(std::slice::from_ref(&api), "api");
        assert_eq!(
            api_headers.request.into_iter().collect::<Vec<_>>(),
            ["x-api-key", "x-tenant"]
        );
        assert_eq!(
            api_headers.response.into_iter().collect::<Vec<_>>(),
            ["x-total-count"]
        );
        let admin = endpoint_headers(std::slice::from_ref(&api), "admin");
        assert_eq!(
            admin.request.into_iter().collect::<Vec<_>>(),
            ["x-admin-token", "x-tenant"]
        );
        assert_eq!(
            endpoint_headers(&[api], "other"),
            EndpointHeaders::default()
        );
    }

    /// A gRPC API exposed on a gateway is called from a browser with
    /// gRPC-Web, whose headers its CORS policy must allow and expose.
    #[test]
    fn a_grpc_api_takes_grpc_webs_headers() {
        let api = ServiceApi {
            service: "greeter".into(),
            specs: vec![SpecOutput {
                openapi_headers: None,
                content: Some(SpecContent::Grpc {
                    descriptor_set: Vec::new(),
                    root_dir: String::new(),
                    services: Vec::new(),
                }),
                endpoints: vec![endpoint("greet", &["api"])],
            }],
        };
        let headers = endpoint_headers(std::slice::from_ref(&api), "api");
        assert_eq!(
            headers.request.into_iter().collect::<Vec<_>>(),
            [
                "grpc-accept-encoding",
                "grpc-encoding",
                "grpc-timeout",
                "x-grpc-web",
                "x-user-agent"
            ]
        );
        assert_eq!(
            headers.response.into_iter().collect::<Vec<_>>(),
            ["grpc-message", "grpc-status", "grpc-status-details-bin"]
        );
        assert_eq!(
            endpoint_headers(&[api], "admin"),
            EndpointHeaders::default()
        );
    }
}
