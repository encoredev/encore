//! OpenAPI 3.x frontend: parses a document (YAML or JSON), validates the
//! rules Encore imposes on declared specs, extracts the operation inventory,
//! and normalizes the document to canonical JSON text.
//!
//! Encore's rules on top of "valid OpenAPI 3.x":
//! - the document must be self-contained — no `$ref` to another file or URL
//!   (bundle first); internal `#/...` refs pass through untouched;
//! - every operation must have an `operationId` that is a valid identifier
//!   (it becomes the endpoint's name, a map key in app metadata);
//! - path templates use whole-segment parameters only (`/users/{id}`, not
//!   `/files/{name}.json`).
//!
//! Operation-level problems don't discard the document: diagnostics are
//! emitted and the offending operations are left out of the extracted
//! inventory, so tooling keeps working while the user fixes the spec.
//!
//! Sensitivity is read from `x-encore`: `sensitive` on an operation, path
//! item, or the document root marks a Sensitive Endpoint (nearest wins); on
//! a Schema, Parameter, or Header object it marks a
//! Sensitive Value, whose Scrub Paths [`redaction`] derives. Nothing is
//! inferred from `format: password` or `writeOnly`. Where an operation is
//! exposed is no document's to say: a service's routes on gateways are its
//! `api.expose` rules (parser ADR 0020).

mod redaction;

use std::collections::BTreeMap;

use encore_api_annotations as annotations;
use serde_json::Value;

use crate::ir::{
    Diagnostic, EndpointEncoding, ExtractedEndpoint, HttpPath, PathSegment, Redaction,
};

use super::{file_error, is_identifier, sensitive_mark_error};

/// The parse result: the canonical JSON text and the extracted operations
/// (with `spec_index` left 0 — the caller knows the entry's position).
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct Output {
    pub json: String,
    pub endpoints: Vec<ExtractedEndpoint>,
    /// Request and response headers by OpenAPI operation, for gateway CORS.
    pub openapi_headers: crate::cors_headers::OpenApiHeaders,
}

/// The HTTP methods an OpenAPI path item may define operations for.
pub(crate) const METHODS: &[&str] = &[
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

/// Parses `text` (YAML unless `path` ends in `.json`) as an OpenAPI 3.x
/// document. Document-level failures yield `None`; operation-level problems
/// yield diagnostics plus a partial inventory.
pub fn parse(file_id: u32, path: &str, text: &str) -> (Option<Output>, Vec<Diagnostic>) {
    let mut diags = Vec::new();

    let doc: Value = if path.ends_with(".json") {
        match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => {
                diags.push(file_error(file_id, format!("invalid JSON: {e}")));
                return (None, diags);
            }
        }
    } else {
        match serde_yaml_ng::from_str(text) {
            Ok(v) => v,
            Err(e) => {
                diags.push(file_error(file_id, format!("invalid YAML: {e}")));
                return (None, diags);
            }
        }
    };

    // Version gate. A `swagger` key means a 2.0 document — give the targeted
    // "convert it" message rather than "missing openapi field".
    match doc.get("openapi").and_then(Value::as_str) {
        Some(v) if v.starts_with("3.") => {}
        _ => {
            let msg = if doc.get("swagger").is_some() {
                "Swagger 2.0 documents are not supported; convert the document to OpenAPI 3.x"
                    .to_string()
            } else {
                "not an OpenAPI 3.x document (expected an \"openapi\" field like \"3.0.3\" or \"3.1.0\")".to_string()
            };
            diags.push(file_error(file_id, msg));
            return (None, diags);
        }
    }

    // Self-containment: any $ref that leaves the document is an error.
    check_external_refs(file_id, &doc, &mut diags);

    // The Sensitive Endpoint mark, resolved nearest-wins: an operation's
    // beats its path item's, which beats the document root's. A malformed
    // mark is a diagnostic; the level reads as unmarked.
    let level_sensitive =
        |obj: &serde_json::Map<String, Value>, loc: &str, diags: &mut Vec<Diagnostic>| {
            annotations::openapi::sensitive(obj).unwrap_or_else(|e| {
                diags.push(sensitive_mark_error(file_id, format!("{loc}: {e}")));
                None
            })
        };
    let root_sensitive = doc
        .as_object()
        .and_then(|obj| level_sensitive(obj, "document root", &mut diags));
    let mut walker = redaction::Walker::new(&doc, file_id);

    let mut endpoints = Vec::new();
    let mut headers = BTreeMap::<String, crate::cors_headers::EndpointHeaders>::new();
    if let Some(paths) = doc.get("paths").and_then(Value::as_object) {
        for (template, item) in paths {
            if !template.starts_with('/') {
                // Extension keys (x-*) and the like; not a path.
                continue;
            }
            let Some(item) = item.as_object() else {
                continue;
            };
            let http_path = match parse_path_template(template) {
                Ok(p) => p,
                Err(msg) => {
                    diags.push(file_error(file_id, format!("path {template:?}: {msg}")));
                    continue;
                }
            };
            let item_sensitive =
                level_sensitive(item, &format!("path {template:?}"), &mut diags).or(root_sensitive);
            let item_ptr = format!("#/paths/{}", redaction::escape(template));
            for method in METHODS {
                let Some(op) = item.get(*method).and_then(Value::as_object) else {
                    continue;
                };
                let loc = format!("{} {}", method.to_uppercase(), template);
                let name = match op.get("operationId").and_then(Value::as_str) {
                    Some(id) if is_identifier(id) => id.to_string(),
                    Some(id) => {
                        diags.push(file_error(
                            file_id,
                            format!(
                                "{loc}: operationId {id:?} must be a valid identifier ([A-Za-z_][A-Za-z0-9_]*) — it becomes the endpoint's name"
                            ),
                        ));
                        continue;
                    }
                    None => {
                        diags.push(file_error(
                            file_id,
                            format!("{loc}: missing operationId (Encore requires one; it becomes the endpoint's name)"),
                        ));
                        continue;
                    }
                };
                let doc_text = op
                    .get("summary")
                    .and_then(Value::as_str)
                    .or_else(|| op.get("description").and_then(Value::as_str))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let tags = op
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|tags| {
                        tags.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let sensitive = level_sensitive(op, &loc, &mut diags)
                    .or(item_sensitive)
                    .unwrap_or(false);
                // Derived for a Sensitive Endpoint too, so its marks are
                // checked, though the endpoint-level mark covers them.
                let redaction =
                    walker.operation(item, &item_ptr, op, &format!("{item_ptr}/{method}"));
                let mut op_headers = crate::cors_headers::operation_headers(&doc, item, op);
                if !op_headers.request.is_empty() || !op_headers.response.is_empty() {
                    let entry = headers.entry(name.clone()).or_default();
                    entry.request.append(&mut op_headers.request);
                    entry.response.append(&mut op_headers.response);
                }
                endpoints.push(ExtractedEndpoint {
                    name,
                    doc: doc_text,
                    tags,
                    kv_tags: Default::default(),
                    raw: false,
                    stream: false,
                    spec_index: 0,
                    exposed_on: Vec::new(),
                    exposed: Vec::new(),
                    encoding: EndpointEncoding::RawHttp {
                        methods: vec![method.to_uppercase()],
                        path: http_path.clone(),
                    },
                    sensitive,
                    redaction: if sensitive {
                        None
                    } else {
                        redaction.non_empty().map(Redaction::OpenApi)
                    },
                    handler: None,
                    body_limit: None,
                });
            }
        }
    }
    walker.components();
    diags.append(&mut walker.diags);

    let output = Output {
        json: canonical_json(&doc),
        openapi_headers: headers.into(),
        endpoints,
    };
    (Some(output), diags)
}

/// Parses an OpenAPI path template into segments. Parameters must span whole
/// segments — that is all OpenAPI's runtime expression grammar guarantees
/// tooling can match, and all `api.v1.Path` models.
fn parse_path_template(template: &str) -> Result<HttpPath, String> {
    let mut segments = Vec::new();
    for seg in template.split('/').skip(1) {
        if seg.is_empty() {
            // Trailing slash (or "//"): treat as a trailing empty literal.
            continue;
        }
        if let Some(name) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            if !is_identifier(name) {
                return Err(format!("parameter name {name:?} is not a valid identifier"));
            }
            segments.push(PathSegment::Param(name.to_string()));
        } else if seg.contains('{') || seg.contains('}') {
            return Err(format!(
                "segment {seg:?} mixes literals and parameters; parameters must span a whole segment (like \"/users/{{id}}\")"
            ));
        } else {
            segments.push(PathSegment::Literal(seg.to_string()));
        }
    }
    Ok(HttpPath { segments })
}

/// Walks the document for `$ref` values that point outside it.
fn check_external_refs(file_id: u32, value: &Value, diags: &mut Vec<Diagnostic>) {
    match value {
        Value::Object(obj) => {
            if let Some(Value::String(target)) = obj.get("$ref")
                && !target.starts_with('#')
            {
                diags.push(file_error(
                        file_id,
                        format!(
                            "external $ref {target:?}: declared specs must be self-contained — bundle the document first (e.g. `redocly bundle`)"
                        ),
                    ));
            }
            for v in obj.values() {
                check_external_refs(file_id, v, diags);
            }
        }
        Value::Array(items) => {
            for v in items {
                check_external_refs(file_id, v, diags);
            }
        }
        _ => {}
    }
}

/// Serializes a JSON value canonically: object keys sorted, compact
/// separators. (The workspace enables serde_json's `preserve_order`, so plain
/// `to_string` would keep source order — sort explicitly.)
pub(super) fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(obj) => {
            let mut keys: Vec<&String> = obj.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                // serde_json's String serialization handles escaping.
                out.push_str(&serde_json::to_string(key).expect("string serializes"));
                out.push(':');
                write_canonical(&obj[key.as_str()], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        // Scalars serialize identically regardless of key ordering.
        v => out.push_str(&serde_json::to_string(v).expect("scalar serializes")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{JsonFieldPath, JsonStep, OpenApiRedaction};

    fn parse_ok(text: &str) -> Output {
        let (out, diags) = parse(0, "openapi.yaml", text);
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
        out.expect("expected output")
    }

    #[test]
    fn sensitive_schemas_under_arbitrary_media_types_keep_rules() {
        for media in [
            "text/plain",
            "application/octet-stream",
            "multipart/form-data",
        ] {
            let doc = serde_json::json!({
                "openapi": "3.1.0", "paths": {"/secret": {"post": {
                    "operationId": "secret",
                    "requestBody": {"content": {media: {"schema": {"x-encore": {"sensitive": true}}}}},
                    "responses": {"200": {"description": "ok", "content": {media: {"schema": {
                        "type": "object", "properties": {"secret": {"x-encore": {"sensitive": true}}}
                    }}}}}
                }}}
            });
            let out = parse_ok(&doc.to_string());
            let r = redaction_of(&out.endpoints[0]);
            assert!(r.omit_request_body && r.omit_response_body, "{media}");
        }
    }

    #[test]
    fn sensitive_multipart_headers_omit_the_request_body() {
        for media in [
            "multipart/form-data",
            "multipart/mixed",
            "Multipart/Form-Data; boundary=parts",
        ] {
            for header in [
                serde_json::json!({"x-encore": {"sensitive": true}, "schema": {"type": "string"}}),
                serde_json::json!({"schema": {"type": "object", "properties": {"token": {"x-encore": {"sensitive": true}}}}}),
                serde_json::json!({"$ref": "#/components/headers/A"}),
                serde_json::json!({"schema": {"$ref": "#/components/schemas/Secret"}}),
            ] {
                let doc = serde_json::json!({
                    "openapi": "3.1.0",
                    "paths": {"/upload": {"post": {
                        "operationId": "upload",
                        "requestBody": {"content": {
                            media: {"encoding": {"file": {"headers": {"X-Token": header}}}},
                            "application/json": {"schema": {"type": "object"}}
                        }},
                        "responses": {"200": {"description": "ok"}}
                    }}},
                    "components": {
                        "headers": {
                            "A": {"$ref": "#/components/headers/B"},
                            "B": {"schema": {"$ref": "#/components/schemas/Secret"}}
                        },
                        "schemas": {"Secret": {"type": "string", "x-encore": {"sensitive": true}}}
                    }
                });
                let out = parse_ok(&doc.to_string());
                let redaction = redaction_of(&out.endpoints[0]);
                assert!(redaction.omit_request_body, "{media}: {doc}");
                assert!(redaction.request_json);
                assert!(!redaction.omit_response_body);
                assert!(redaction.request_headers.is_empty());
            }
        }
    }

    #[test]
    fn unmarked_part_headers_and_nonmultipart_encodings_do_not_omit_bodies() {
        for (media, header) in [
            (
                "multipart/form-data",
                serde_json::json!({"schema": {"type": "string"}}),
            ),
            (
                "multipart/form-data",
                serde_json::json!({"x-encore": {"sensitive": false}}),
            ),
            (
                "application/json",
                serde_json::json!({"x-encore": {"sensitive": true}}),
            ),
            (
                "application/x-www-form-urlencoded",
                serde_json::json!({"x-encore": {"sensitive": true}}),
            ),
        ] {
            let doc = serde_json::json!({"openapi": "3.1.0", "paths": {"/upload": {"post": {
                "operationId": "upload",
                "requestBody": {"content": {media: {"encoding": {"file": {"headers": {"X-Token": header}}}}}},
                "responses": {"200": {"description": "ok"}}
            }}}});
            let out = parse_ok(&doc.to_string());
            assert!(out.endpoints[0].redaction.is_none(), "{doc}");
        }
    }

    #[test]
    fn unevaluated_properties_are_sensitive_in_json_and_forms() {
        let out = parse_ok(
            r#"
openapi: 3.1.0
paths:
  /data:
    post:
      operationId: data
      requestBody:
        content:
          application/json:
            schema: {type: object, unevaluatedProperties: {x-encore: {sensitive: true}}}
          application/x-www-form-urlencoded:
            schema: {type: object, unevaluatedProperties: {x-encore: {sensitive: true}}}
      responses: {}
"#,
        );
        let r = redaction_of(&out.endpoints[0]);
        assert_eq!(
            r.request_body,
            [JsonFieldPath {
                steps: vec![JsonStep::AnyKey]
            }]
        );
        assert!(r.request_form_whole);
    }

    #[test]
    fn component_reference_chains_keep_all_sensitive_locations() {
        let out = parse_ok(
            r##"
openapi: 3.1.0
paths:
  /data:
    post:
      operationId: data
      parameters: [{$ref: '#/components/parameters/A'}]
      requestBody: {$ref: '#/components/requestBodies/A'}
      responses: {'200': {$ref: '#/components/responses/A'}}
components:
  parameters:
    A: {$ref: '#/components/parameters/B'}
    B: {name: token, in: query, schema: {x-encore: {sensitive: true}}}
  requestBodies:
    A: {$ref: '#/components/requestBodies/B'}
    B: {content: {application/json: {schema: {x-encore: {sensitive: true}}}}}
  responses:
    A: {$ref: '#/components/responses/B'}
    B:
      headers: {X-Token: {$ref: '#/components/headers/A'}}
      content: {application/json: {schema: {x-encore: {sensitive: true}}}}
  headers:
    A: {$ref: '#/components/headers/B'}
    B: {schema: {x-encore: {sensitive: true}}}
"##,
        );
        let r = redaction_of(&out.endpoints[0]);
        assert_eq!(r.query, ["token"]);
        assert_eq!(r.request_body, [JsonFieldPath { steps: vec![] }]);
        assert_eq!(r.response_body, [JsonFieldPath { steps: vec![] }]);
        assert_eq!(r.response_headers, ["x-token"]);
    }

    #[test]
    fn cyclic_component_references_are_diagnosed() {
        let (_, diags) = parse(
            0,
            "openapi.yaml",
            r##"
openapi: 3.1.0
paths:
  /data:
    post:
      operationId: data
      requestBody: {$ref: '#/components/requestBodies/A'}
      responses: {}
components:
  requestBodies:
    A: {$ref: '#/components/requestBodies/B'}
    B: {$ref: '#/components/requestBodies/A'}
"##,
        );
        assert!(
            diags.iter().any(|d| d.message.contains("cyclic")),
            "{diags:?}"
        );
    }

    #[test]
    fn whole_and_dynamic_forms_keep_sensitive_rules() {
        for schema in [
            serde_json::json!({"type": "object", "x-encore": {"sensitive": true}}),
            serde_json::json!({"type": "object", "additionalProperties": {"type": "string", "x-encore": {"sensitive": true}}}),
            serde_json::json!({"type": "object", "propertyNames": {"x-encore": {"sensitive": true}}}),
            serde_json::json!({"type": "object", "patternProperties": {"^secret": {"x-encore": {"sensitive": true}}}}),
        ] {
            let doc = serde_json::json!({
                "openapi": "3.1.0",
                "paths": {"/pay": {"post": {
                    "operationId": "pay",
                    "requestBody": {"content": {"application/x-www-form-urlencoded": {"schema": schema}}},
                    "responses": {"200": {"description": "ok", "content": {
                        "application/x-www-form-urlencoded": {"schema": schema}
                    }}}
                }}}
            });
            let out = parse_ok(&doc.to_string());
            let redaction = redaction_of(&out.endpoints[0]);
            assert!(redaction.request_form_whole, "{schema}");
            assert!(redaction.response_form_whole, "{schema}");
        }
    }

    #[test]
    fn parses_operations() {
        let out = parse_ok(
            r#"
openapi: 3.0.3
info: { title: Users, version: "1.0" }
paths:
  /users/{id}:
    get:
      operationId: getUser
      summary: Fetch a user.
      tags: [users, public]
      responses: { "200": { description: ok } }
    delete:
      operationId: deleteUser
      responses: { "204": { description: gone } }
"#,
        );
        assert_eq!(out.endpoints.len(), 2);
        let get = &out.endpoints[0];
        assert_eq!(get.name, "getUser");
        assert_eq!(get.doc.as_deref(), Some("Fetch a user."));
        assert_eq!(get.tags, vec!["users", "public"]);
        match &get.encoding {
            EndpointEncoding::RawHttp { methods, path } => {
                assert_eq!(methods, &["GET"]);
                assert_eq!(path.to_template(), "/users/{id}");
            }
            other => panic!("unexpected encoding: {other:?}"),
        }
        assert_eq!(out.endpoints[1].name, "deleteUser");
    }

    #[test]
    fn canonical_json_sorts_keys() {
        let out = parse_ok("openapi: 3.1.0\nzebra: 1\nalpha: 2\n");
        assert_eq!(out.json, r#"{"alpha":2,"openapi":"3.1.0","zebra":1}"#);
    }

    #[test]
    fn json_documents_are_accepted() {
        let (out, diags) = parse(0, "openapi.json", r#"{"openapi": "3.0.0", "paths": {}}"#);
        assert!(diags.is_empty());
        assert!(out.is_some());
    }

    #[test]
    fn rejects_non_3x_documents() {
        let (out, diags) = parse(0, "openapi.yaml", "swagger: \"2.0\"\n");
        assert!(out.is_none());
        assert!(diags[0].message.contains("Swagger 2.0"));

        let (out, diags) = parse(0, "openapi.yaml", "info: {}\n");
        assert!(out.is_none());
        assert!(diags[0].message.contains("not an OpenAPI 3.x document"));

        let (out, diags) = parse(0, "openapi.yaml", ": not yaml: [\n");
        assert!(out.is_none());
        assert!(diags[0].message.contains("invalid YAML"));
    }

    #[test]
    fn requires_identifier_operation_ids() {
        let (out, diags) = parse(
            0,
            "openapi.yaml",
            r#"
openapi: 3.0.0
paths:
  /a:
    get: { responses: {} }
  /b:
    get: { operationId: "not/an/identifier", responses: {} }
  /c:
    get: { operationId: ok, responses: {} }
"#,
        );
        // The document still parses; the two broken operations are omitted.
        let out = out.unwrap();
        assert_eq!(out.endpoints.len(), 1);
        assert_eq!(out.endpoints[0].name, "ok");
        assert_eq!(diags.len(), 2);
        assert!(diags[0].message.contains("missing operationId"));
        assert!(diags[1].message.contains("must be a valid identifier"));
    }

    #[test]
    fn rejects_external_refs() {
        let (_out, diags) = parse(
            0,
            "openapi.yaml",
            r#"
openapi: 3.0.0
paths:
  /a:
    get:
      operationId: getA
      responses:
        "200":
          content:
            application/json:
              schema: { $ref: "./schemas/user.yaml#/User" }
"#,
        );
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("external $ref"));
        // Internal refs are fine.
        let (_, diags) = parse(
            0,
            "openapi.yaml",
            "openapi: 3.0.0\ncomponents: { schemas: { A: { $ref: \"#/components/schemas/B\" } } }\n",
        );
        assert!(diags.is_empty());
    }

    #[test]
    fn extracted_operations_are_exposed_nowhere() {
        let out = parse_ok(
            r#"
openapi: 3.0.3
paths:
  /users:
    get: { operationId: listUsers, responses: {} }
"#,
        );
        assert!(out.endpoints[0].exposed_on.is_empty());
        assert!(out.endpoints[0].exposed.is_empty());
    }

    #[test]
    fn a_malformed_mark_is_diagnosed() {
        let (out, diags) = parse(
            0,
            "openapi.yaml",
            r#"
openapi: 3.0.3
paths:
  /users:
    get:
      operationId: listUsers
      x-encore: { exposed: true }
      responses: {}
"#,
        );
        assert!(out.is_some());
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(diags[0].message.contains("GET /users"), "{diags:?}");
        assert!(
            diags[0].message.contains("unknown \"x-encore\" key"),
            "{diags:?}"
        );
    }

    fn field(name: &str) -> JsonStep {
        JsonStep::Key(name.to_string())
    }

    fn scrub(steps: &[JsonStep]) -> JsonFieldPath {
        JsonFieldPath {
            steps: steps.to_vec(),
        }
    }

    /// `ep`'s OpenAPI Redaction.
    fn redaction_of(ep: &ExtractedEndpoint) -> OpenApiRedaction {
        match ep.redaction.clone() {
            Some(Redaction::OpenApi(r)) => r,
            other => panic!("not an OpenAPI Redaction: {other:?}"),
        }
    }

    fn by_name(out: &Output) -> std::collections::HashMap<&str, &ExtractedEndpoint> {
        out.endpoints.iter().map(|e| (e.name.as_str(), e)).collect()
    }

    #[test]
    fn resolves_sensitive_endpoints_nearest_wins() {
        let out = parse_ok(
            r#"
openapi: 3.0.3
x-encore: { sensitive: true }
paths:
  /login:
    post: { operationId: login, responses: {} }
    get:
      operationId: loginPage
      x-encore: { sensitive: false }
      responses: {}
  /health:
    x-encore: { sensitive: false }
    get: { operationId: health, responses: {} }
    delete:
      operationId: purge
      x-encore: { sensitive: true }
      responses: {}
"#,
        );
        let eps = by_name(&out);
        assert!(eps["login"].sensitive);
        assert!(!eps["loginPage"].sensitive);
        assert!(!eps["health"].sensitive);
        assert!(eps["purge"].sensitive);
    }

    #[test]
    fn derives_scrub_paths_from_marked_values() {
        let out = parse_ok(
            r##"
openapi: 3.1.0
components:
  schemas:
    Secret: { type: string, x-encore: { sensitive: true } }
    Card:
      type: object
      properties:
        number: { $ref: "#/components/schemas/Secret" }
        holder: { type: string }
    Pet:
      oneOf:
        - { type: object, properties: { chip: { type: string, x-encore: { sensitive: true } } } }
        - { type: object, properties: { tag: { $ref: "#/components/schemas/Secret" } } }
  parameters:
    ApiKey: { name: X-Api-Key, in: header, x-encore: { sensitive: true }, schema: { type: string } }
  responses:
    Token:
      description: ok
      headers:
        Set-Token: { schema: { $ref: "#/components/schemas/Secret" } }
      content:
        application/problem+json:
          schema: { type: object, properties: { token: { $ref: "#/components/schemas/Secret" } } }
paths:
  /pay/{account}:
    parameters:
      - { $ref: "#/components/parameters/ApiKey" }
      - { name: account, in: path, required: true, x-encore: { sensitive: true }, schema: { type: string } }
    post:
      operationId: pay
      parameters:
        - { name: otp, in: query, schema: { $ref: "#/components/schemas/Secret" } }
        - { name: session, in: cookie, x-encore: { sensitive: true }, schema: { type: string } }
        - { name: filter, in: query, style: deepObject, schema: { type: object, properties: { ssn: { $ref: "#/components/schemas/Secret" } } } }
        - { name: page, in: query, schema: { type: integer } }
      requestBody:
        content:
          application/json:
            schema:
              allOf:
                - { $ref: "#/components/schemas/Card" }
                - type: object
                  properties:
                    cards: { type: array, items: { $ref: "#/components/schemas/Card" } }
                    meta: { type: object, additionalProperties: { $ref: "#/components/schemas/Secret" } }
                    labels: { type: object, propertyNames: { x-encore: { sensitive: true } } }
          text/plain:
            schema: { x-encore: { sensitive: true } }
          application/x-www-form-urlencoded:
            schema:
              type: object
              properties:
                card: { $ref: "#/components/schemas/Card" }
                amount: { type: integer }
                pin: { $ref: "#/components/schemas/Secret" }
      responses:
        "200": { $ref: "#/components/responses/Token" }
        default:
          description: error
          content:
            application/json; charset=utf-8:
              schema: { type: object, properties: { pet: { $ref: "#/components/schemas/Pet" } } }
"##,
        );
        let redaction = redaction_of(by_name(&out)["pay"]);
        assert_eq!(
            redaction.request_body,
            [
                // Each element of an array; non-JSON media types contribute
                // nothing.
                scrub(&[field("cards"), JsonStep::AnyIndex, field("number")]),
                // Sensitive member names.
                scrub(&[field("labels"), JsonStep::MapKey]),
                scrub(&[field("meta"), JsonStep::AnyKey]),
                scrub(&[field("number")]),
            ]
        );
        // Every status and JSON media type, every oneOf branch.
        assert_eq!(
            redaction.response_body,
            [
                scrub(&[field("pet"), field("chip")]),
                scrub(&[field("pet"), field("tag")]),
                scrub(&[field("token")]),
            ]
        );
        // A form's fields holding a Sensitive Value anywhere, whole.
        assert!(redaction.request_json && redaction.response_json);
        assert_eq!(
            redaction.request_form,
            Some(vec!["card".to_string(), "pin".to_string()])
        );
        assert_eq!(redaction.response_form, None);
        assert_eq!(redaction.request_headers, ["x-api-key"]);
        assert_eq!(redaction.response_headers, ["set-token"]);
        // A parameter holding a Sensitive Value anywhere is redacted whole.
        assert_eq!(redaction.query, ["filter", "otp"]);
        assert_eq!(redaction.path_params, ["account"]);
        assert_eq!(redaction.cookies, ["session"]);
    }

    #[test]
    fn unmarked_and_sensitive_endpoints_carry_no_redaction() {
        let out = parse_ok(
            r##"
openapi: 3.0.3
paths:
  /a:
    get:
      operationId: plain
      parameters: [{ name: q, in: query, schema: { type: string, format: password, writeOnly: true } }]
      responses: {}
    post:
      operationId: whole
      x-encore: { sensitive: true }
      parameters: [{ name: q, in: query, x-encore: { sensitive: true } }]
      responses: {}
"##,
        );
        let eps = by_name(&out);
        // No inference from `format: password` or `writeOnly`.
        assert!(eps["plain"].redaction.is_none());
        // The endpoint-level mark covers everything.
        assert!(eps["whole"].sensitive);
        assert!(eps["whole"].redaction.is_none());
    }

    #[test]
    fn reusing_an_unmarked_schema_still_checks_ref_siblings() {
        let out = parse_ok(
            r##"
openapi: 3.1.0
components:
  schemas:
    Node:
      properties:
        next: { $ref: "#/components/schemas/Node" }
paths:
  /tree:
    post:
      operationId: tree
      requestBody:
        content:
          application/json:
            schema: { $ref: "#/components/schemas/Node" }
      responses:
        "200":
          content:
            application/json:
              schema:
                $ref: "#/components/schemas/Node"
                properties:
                  token: { type: string, x-encore: { sensitive: true } }
"##,
        );
        let redaction = redaction_of(by_name(&out)["tree"]);
        assert!(redaction.request_body.is_empty());
        assert_eq!(redaction.response_body, [scrub(&[field("token")])]);
    }

    #[test]
    fn recursion_redacts_the_reentering_value_whole() {
        let out = parse_ok(
            r##"
openapi: 3.0.3
components:
  schemas:
    Node:
      type: object
      properties:
        secret: { type: string, x-encore: { sensitive: true } }
        name: { type: string }
        children: { type: array, items: { $ref: "#/components/schemas/Node" } }
    Plain:
      type: object
      properties:
        next: { $ref: "#/components/schemas/Plain" }
        note: { $ref: "#/components/schemas/Node" }
paths:
  /tree:
    get:
      operationId: tree
      responses:
        "200":
          content:
            application/json:
              schema: { $ref: "#/components/schemas/Plain" }
"##,
        );
        let redaction = redaction_of(by_name(&out)["tree"]);
        assert_eq!(
            redaction.response_body,
            [
                // Plain -> next re-enters Plain, which holds Node's secret.
                scrub(&[field("next")]),
                // Node -> children re-enters Node: each element redacted
                // whole.
                scrub(&[field("note"), field("children"), JsonStep::AnyIndex]),
                scrub(&[field("note"), field("secret")]),
            ]
        );
    }

    #[test]
    fn malformed_sensitive_marks_are_diagnosed_once() {
        let (out, diags) = parse(
            0,
            "openapi.yaml",
            r##"
openapi: 3.0.3
x-encore: { sensitive: "yes" }
components:
  schemas:
    Bad: { type: string, x-encore: { sensitive: 1 } }
    Unused: { type: string, x-encore: { expose: true } }
paths:
  /a:
    get:
      operationId: a
      parameters: [{ name: q, in: query, schema: { $ref: "#/components/schemas/Bad" } }]
      responses:
        "200":
          content:
            application/json: { schema: { $ref: "#/components/schemas/Bad" } }
"##,
        );
        let out = out.unwrap();
        let messages: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(diags.len(), 3, "{messages:?}");
        assert!(
            diags
                .iter()
                .all(|d| d.code == crate::ir::ErrorCode::InvalidSensitiveMark)
        );
        assert!(messages[0].starts_with("document root:"), "{messages:?}");
        assert!(
            messages.contains(
                &"#/components/schemas/Bad: \"x-encore\".sensitive must be true or false"
            ),
            "{messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.starts_with("#/components/schemas/Unused: unknown")),
            "{messages:?}"
        );
        // A malformed mark reads as unmarked.
        assert!(!out.endpoints[0].sensitive);
        assert!(out.endpoints[0].redaction.is_none());
    }

    #[test]
    fn rejects_partial_segment_templates() {
        let (out, diags) = parse(
            0,
            "openapi.yaml",
            r#"
openapi: 3.0.0
paths:
  "/files/{name}.json":
    get: { operationId: getFile, responses: {} }
"#,
        );
        let out = out.unwrap();
        assert!(out.endpoints.is_empty());
        assert!(diags[0].message.contains("whole segment"));
    }
    #[test]
    fn applicators_preserve_sensitive_paths() {
        let marked = serde_json::json!({"properties": {"secret": {"type": "string", "x-encore": {"sensitive": true}}}});
        let schemas = [
            (
                "dependentSchemas",
                serde_json::json!({"dependentSchemas": {"trigger": marked}}),
            ),
            (
                "then",
                serde_json::json!({"if": {"properties": {"kind": {"const": "private"}}}, "then": marked}),
            ),
            (
                "contains",
                serde_json::json!({"type": "array", "contains": marked}),
            ),
            ("if", serde_json::json!({"if": marked})),
            ("else", serde_json::json!({"if": {}, "else": marked})),
            ("not", serde_json::json!({"not": marked})),
            (
                "unevaluatedItems",
                serde_json::json!({"type": "array", "unevaluatedItems": marked}),
            ),
            (
                "dependencies",
                serde_json::json!({"dependencies": {"trigger": marked}}),
            ),
        ];
        for (keyword, schema) in schemas {
            let doc = serde_json::json!({"openapi": "3.1.0", "paths": {"/data": {"post": {
                "operationId": "data", "requestBody": {"content": {"application/json": {"schema": schema}}}, "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": schema}}}}
            }}}});
            let out = parse_ok(&doc.to_string());
            let redaction = redaction_of(&out.endpoints[0]);
            let steps = match keyword {
                "contains" | "unevaluatedItems" => vec![JsonStep::AnyIndex, field("secret")],
                _ => vec![field("secret")],
            };
            assert_eq!(redaction.request_body, [scrub(&steps)], "{keyword}");
            assert_eq!(redaction.response_body, [scrub(&steps)], "{keyword}");
        }
    }
}
