//! The OpenAPI document `encore gen openapi` writes (ADR 0024, `docs/adr/0024-a-published-openapi-document.md`): the HTTP APIs
//! of some of an app's services in one document, either as the services serve
//! them or as one gateway exposes them.
//!
//! Each service's part is a document of its own first: its framework
//! endpoints' ([`crate::apispec::framework::published`]) and each OpenAPI
//! spec it declares, narrowed to what the gateway exposes, at its paths, as a
//! Gateway Client's are ([`crate::clients`]). Merging them prefixes what one
//! service names, which another may name too: its operations' ids and its
//! components (`users.GetUser`, `#/components/schemas/users.User`). Each
//! operation is tagged with its service. A framework operation answers errors
//! with Encore's (`APIError`).
//!
//! Two services' operations at one path and method can't be merged: routes are
//! unique within a service, not across them. They are an error, which naming
//! a gateway (whose routes are unique) or fewer services avoids. Neither can
//! two paths OpenAPI takes for one, differing only in their parameters' names.
//!
//! GraphQL and gRPC APIs and HTTP passthroughs have no OpenAPI document: they
//! are left out, each with a note.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::apispec::framework;
use crate::ir::{ApiEntry, SpecContent};
use crate::queries::AppMetadata;

/// What to describe.
#[derive(Debug, Clone)]
pub struct Request<'a> {
    /// The document's title: the app's name.
    pub title: &'a str,
    /// The services whose APIs it describes.
    pub services: &'a BTreeSet<String>,
    /// The gateway it describes them through: then only what it exposes, at
    /// its paths. `None` describes the services' own.
    pub gateway: Option<&'a str>,
}

/// The document, and what was left out of it.
#[derive(Debug, Clone)]
pub struct ApiDocument {
    pub document: Document,
    /// What of the services' APIs the document leaves out, and why: one
    /// sentence each.
    pub notes: Vec<String>,
}

/// An OpenAPI 3.1 document, its fields in the order people read them.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Document {
    pub openapi: &'static str,
    pub info: Value,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<Value>,
    pub paths: Map<String, Value>,
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub components: Map<String, Value>,
}

/// Why there is no document.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("the app has no gateway named {name:?}{}", known_list(known))]
    UnknownGateway { name: String, known: Vec<String> },
    #[error("{0}")]
    Empty(String),
    #[error(
        "{first} and {second} both have {what}; name a gateway with --gateway, or select fewer \
         services with --services"
    )]
    Collision {
        what: String,
        first: String,
        second: String,
    },
}

fn known_list(known: &[String]) -> String {
    match known.is_empty() {
        true => " (it has none)".to_string(),
        false => format!(" (it has: {})", known.join(", ")),
    }
}

/// The error response of a framework endpoint, which every one of them
/// shares: Encore's error, as `errs.Error` and `APIError` write it.
const API_ERROR: &str = "APIError";

/// The document of `request`'s services, from the app's metadata.
pub fn document(meta: &AppMetadata, request: &Request<'_>) -> Result<ApiDocument, Error> {
    if let Some(gateway) = request.gateway
        && !meta.gateways.iter().any(|g| g.name == gateway)
    {
        let mut known: Vec<String> = meta.gateways.iter().map(|g| g.name.clone()).collect();
        known.sort();
        return Err(Error::UnknownGateway {
            name: gateway.to_string(),
            known,
        });
    }
    let mut merged = Merged::default();
    let mut notes = Vec::new();
    let mut apis: Vec<&crate::ir::ServiceApi> = meta
        .service_apis
        .iter()
        .filter(|api| request.services.contains(&api.service))
        .collect();
    apis.sort_by(|a, b| a.service.cmp(&b.service));
    for api in apis {
        let service = &api.service;
        let entries = meta
            .services
            .iter()
            .find(|s| &s.name == service)
            .map(|s| (s.api.as_slice(), s.doc.as_deref()));
        let (entries, doc) = entries.unwrap_or((&[], None));
        for (i, spec) in api.specs.iter().enumerate() {
            let entry = entries.get(i);
            // Where the gateway takes each endpoint of the spec, by name;
            // `None` for one it exposes where that can't be told.
            let exposed: BTreeMap<&str, Option<&str>> = match request.gateway {
                Some(gateway) => spec
                    .endpoints
                    .iter()
                    .filter_map(|ep| {
                        let at = ep.exposed.iter().find(|e| e.gateway == gateway)?;
                        Some((ep.name.as_str(), at.path.as_deref()))
                    })
                    .collect(),
                None => BTreeMap::new(),
            };
            if let Some(gateway) = request.gateway {
                for (name, at) in &exposed {
                    if at.is_none() {
                        notes.push(format!(
                            "{service}.{name} is left out: where {gateway} takes it can't be \
                             told from its routes"
                        ));
                    }
                }
            }
            // Whether the spec has anything to describe.
            let relevant = request.gateway.is_none() || !exposed.is_empty();
            let part = match &spec.content {
                Some(SpecContent::Encore(api)) => {
                    framework::published(api, |ep| match request.gateway {
                        None => Some(ep.path.template()),
                        Some(_) => exposed
                            .get(ep.name.as_str())
                            .copied()
                            .flatten()
                            .map(str::to_string),
                    })
                    .map(|doc| (doc, true))
                }
                Some(SpecContent::OpenApi { json, .. }) => {
                    let json = match request.gateway {
                        None => Some(json.clone()),
                        Some(_) => {
                            let at: BTreeMap<&str, &str> = exposed
                                .iter()
                                .filter_map(|(name, at)| Some((*name, (*at)?)))
                                .collect();
                            crate::clients::exposed_openapi(json, &at)
                        }
                    };
                    json.and_then(|json| serde_json::from_str(&json).ok())
                        .map(|doc| (doc, false))
                }
                Some(SpecContent::GraphQl { .. }) | Some(SpecContent::Grpc { .. }) | None => {
                    let left_out = match entry {
                        Some(ApiEntry::GraphQl(e)) => Some(("GraphQL API", &e.name)),
                        Some(ApiEntry::Grpc(e)) => Some(("gRPC API", &e.name)),
                        Some(ApiEntry::Http(e)) => Some(("HTTP passthrough", &e.name)),
                        _ => None,
                    };
                    if let Some((kind, name)) = left_out
                        && relevant
                        && (spec.content.is_some() || matches!(entry, Some(ApiEntry::Http(_))))
                    {
                        notes.push(format!(
                            "{service}: its {kind} {name:?} is left out: it has no OpenAPI document"
                        ));
                    }
                    None
                }
            };
            if let Some((part, framework)) = part {
                merged.add(service, doc, part, framework, &mut notes)?;
            }
        }
    }
    if merged.paths.is_empty() {
        let what = match request.gateway {
            Some(gateway) => format!("the selected services expose no HTTP endpoints on {gateway}"),
            None => "the selected services have no HTTP endpoints to describe".to_string(),
        };
        return Err(Error::Empty(what));
    }
    Ok(ApiDocument {
        document: merged.finish(request.title),
        notes,
    })
}

/// The document being merged from the services' parts.
#[derive(Default)]
struct Merged {
    /// Each path's item, by its template.
    paths: BTreeMap<String, Map<String, Value>>,
    /// The service each operation is of, by path template and method.
    owners: BTreeMap<(String, String), String>,
    /// Each path template, by its form without parameters' names
    /// (`/users/{}`), which OpenAPI takes for one path.
    shapes: BTreeMap<String, (String, String)>,
    /// The components, by section, then name.
    components: BTreeMap<String, Map<String, Value>>,
    /// The services, in order, each with its doc.
    services: Vec<(String, Option<String>)>,
    /// The other tags operations have.
    tags: BTreeSet<String>,
    /// What the specs say of their tags (their `tags` entries), by name.
    tag_docs: BTreeMap<String, Value>,
    /// Whether a framework operation refers to [`API_ERROR`].
    api_error: bool,
}

impl Merged {
    /// Adds `service`'s document `part`, a framework one's when `framework`.
    fn add(
        &mut self,
        service: &str,
        doc: Option<&str>,
        mut part: Value,
        framework: bool,
        notes: &mut Vec<String>,
    ) -> Result<(), Error> {
        push_down(&mut part, service, notes);
        let renames = self.rename_components(&mut part, service);
        rewrite_refs(&mut part, &renames);

        if !self.services.iter().any(|(s, _)| s == service) {
            self.services
                .push((service.to_string(), doc.map(str::to_string)));
        }
        for tag in part["tags"].as_array().into_iter().flatten() {
            if let Some(name) = tag["name"].as_str() {
                self.tag_docs.insert(name.to_string(), tag.clone());
            }
        }
        let schemes = renames.get("securitySchemes");
        let Some(Value::Object(paths)) = part.get_mut("paths").map(Value::take) else {
            return Ok(());
        };
        for (template, item) in paths {
            let Value::Object(item) = item else {
                continue;
            };
            let shape = shape(&template);
            match self.shapes.get(&shape) {
                Some((other, owner)) if *other != template => {
                    return Err(Error::Collision {
                        what: format!("a path OpenAPI takes for one ({other} and {template})"),
                        first: owner.clone(),
                        second: service.to_string(),
                    });
                }
                Some(_) => {}
                None => {
                    self.shapes
                        .insert(shape, (template.clone(), service.to_string()));
                }
            }
            for (method, mut op) in item {
                let key = (template.clone(), method.clone());
                if let Some(owner) = self.owners.get(&key) {
                    return Err(Error::Collision {
                        what: format!("{} {template}", method.to_ascii_uppercase()),
                        first: owner.clone(),
                        second: service.to_string(),
                    });
                }
                self.operation(service, &mut op, framework, schemes);
                self.owners.insert(key, service.to_string());
                self.paths
                    .entry(template.clone())
                    .or_default()
                    .insert(method, op);
            }
        }
        Ok(())
    }

    /// Makes `op` one of `service`'s in the merged document.
    fn operation(
        &mut self,
        service: &str,
        op: &mut Value,
        framework: bool,
        schemes: Option<&BTreeMap<String, String>>,
    ) {
        let Value::Object(op) = op else {
            return;
        };
        if let Some(Value::String(id)) = op.get_mut("operationId") {
            *id = format!("{service}.{id}");
        }
        let mut tags = vec![json!(service)];
        if let Some(Value::Array(own)) = op.remove("tags") {
            for tag in own {
                if let Some(name) = tag.as_str() {
                    self.tags.insert(name.to_string());
                }
                if !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
        }
        op.insert("tags".into(), Value::Array(tags));
        if let (Some(schemes), Some(Value::Array(requirements))) = (schemes, op.get_mut("security"))
        {
            for requirement in requirements {
                if let Value::Object(requirement) = requirement {
                    *requirement = std::mem::take(requirement)
                        .into_iter()
                        .map(|(name, scopes)| (schemes.get(&name).cloned().unwrap_or(name), scopes))
                        .collect();
                }
            }
        }
        if framework && let Some(Value::Object(responses)) = op.get_mut("responses") {
            responses.insert(
                "default".into(),
                json!({ "$ref": format!("#/components/responses/{API_ERROR}") }),
            );
            self.api_error = true;
        }
        reorder(op);
    }

    /// Moves `part`'s components into the merged document's, each named for
    /// `service` (`users.User`), or `users.User2` where that is taken, and
    /// their references to each other with them. The new names, by section,
    /// then old name, for the references in the rest of `part`.
    fn rename_components(
        &mut self,
        part: &mut Value,
        service: &str,
    ) -> BTreeMap<String, BTreeMap<String, String>> {
        let mut renames: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let Some(Value::Object(sections)) = part.get_mut("components").map(Value::take) else {
            return renames;
        };
        let sections: Vec<(String, Map<String, Value>)> = sections
            .into_iter()
            .filter_map(|(section, entries)| match entries {
                Value::Object(entries) => Some((section, entries)),
                _ => None,
            })
            .collect();
        for (section, entries) in &sections {
            let merged = self.components.get(section);
            let names = renames.entry(section.clone()).or_default();
            let mut taken: BTreeSet<String> = BTreeSet::new();
            for name in entries.keys() {
                let base = format!("{service}.{name}");
                let mut new = base.clone();
                let mut n = 2;
                while merged.is_some_and(|m| m.contains_key(&new)) || taken.contains(&new) {
                    new = format!("{base}{n}");
                    n += 1;
                }
                taken.insert(new.clone());
                names.insert(name.clone(), new);
            }
        }
        for (section, entries) in sections {
            let merged = self.components.entry(section.clone()).or_default();
            for (name, mut value) in entries {
                rewrite_refs(&mut value, &renames);
                merged.insert(renames[&section][&name].clone(), value);
            }
        }
        renames
    }

    fn finish(mut self, title: &str) -> Document {
        if self.api_error {
            self.components
                .entry("responses".into())
                .or_default()
                .insert(API_ERROR.into(), api_error());
        }
        let mut tags: Vec<Value> = Vec::new();
        for (name, doc) in &self.services {
            let mut tag = json!({ "name": name });
            if let Some(doc) = doc {
                tag["description"] = json!(doc);
            }
            tags.push(tag);
        }
        for name in self.tags {
            if self.services.iter().any(|(s, _)| *s == name) {
                continue;
            }
            let tag = self.tag_docs.remove(&name);
            tags.push(tag.unwrap_or_else(|| json!({ "name": name })));
        }
        Document {
            openapi: "3.1.0",
            info: json!({
                "title": title,
                "description": "Generated by Encore",
                "version": "1",
            }),
            tags,
            paths: self
                .paths
                .into_iter()
                .map(|(path, item)| (path, Value::Object(item)))
                .collect(),
            components: self
                .components
                .into_iter()
                .filter(|(_, entries)| !entries.is_empty())
                .map(|(section, entries)| (section, Value::Object(entries)))
                .collect(),
        }
    }
}

/// The fields of an operation, in the order people read them; the rest
/// follow in their own order. A map that keeps no order (serde_json without
/// `preserve_order`) sorts them all instead.
const OPERATION_ORDER: &[&str] = &[
    "operationId",
    "summary",
    "description",
    "tags",
    "security",
    "parameters",
    "requestBody",
    "responses",
];

/// Puts `op`'s fields in [`OPERATION_ORDER`].
fn reorder(op: &mut Map<String, Value>) {
    let mut rest = std::mem::take(op);
    for key in OPERATION_ORDER {
        if let Some(value) = rest.remove(*key) {
            op.insert(key.to_string(), value);
        }
    }
    let mut rest: Vec<(String, Value)> = rest.into_iter().collect();
    rest.sort_by(|a, b| a.0.cmp(&b.0));
    op.extend(rest);
}

/// `template` without its parameters' names: `/users/{id}` is `/users/{}`.
fn shape(template: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut in_param = false;
    for c in template.chars() {
        match c {
            '{' => {
                in_param = true;
                out.push_str("{}");
            }
            '}' => in_param = false,
            _ if in_param => {}
            _ => out.push(c),
        }
    }
    out
}

/// Pushes what an OpenAPI spec says of all its operations, or all of one
/// path's, down to each operation, so that its path items can be merged with
/// another service's: the document's `security`, and a path item's
/// `parameters`. What applies to a whole document or path item besides is
/// dropped: its servers, which are the service's or the gateway's, and a path
/// item's summary and description. A path item that is a `$ref` is left out,
/// with a note.
fn push_down(part: &mut Value, service: &str, notes: &mut Vec<String>) {
    let security = part.get("security").cloned();
    // The spec's parameter components, which a path item's or an
    // operation's parameters may refer to.
    let components = part["components"]["parameters"].clone();
    let Some(Value::Object(paths)) = part.get_mut("paths") else {
        return;
    };
    paths.retain(|template, item| {
        let is_ref = item.get("$ref").is_some();
        if is_ref {
            notes.push(format!(
                "{service}: its path {template} is left out: a path item that is a $ref isn't \
                 followed"
            ));
        }
        !is_ref
    });
    for item in paths.values_mut() {
        let Value::Object(item) = item else {
            continue;
        };
        let shared = match item.remove("parameters") {
            Some(Value::Array(params)) => params,
            _ => Vec::new(),
        };
        // What isn't an operation goes; so does an operation that isn't an
        // object, which no tool could read.
        item.retain(|key, op| {
            crate::apispec::openapi::METHODS.contains(&key.as_str()) && op.is_object()
        });
        for op in item.values_mut() {
            let Value::Object(op) = op else {
                continue;
            };
            if let Some(security) = &security
                && !op.contains_key("security")
            {
                op.insert("security".into(), security.clone());
            }
            if shared.is_empty() {
                continue;
            }
            // An operation's own parameter wins over its path item's of the
            // same name and place.
            let own = match op.remove("parameters") {
                Some(Value::Array(own)) => own,
                _ => Vec::new(),
            };
            let key = |p: &Value| parameter_key(p, &components);
            let mut params: Vec<Value> = shared
                .iter()
                .filter(|p| !own.iter().any(|o| key(o) == key(p)))
                .cloned()
                .collect();
            params.extend(own);
            op.insert("parameters".into(), Value::Array(params));
        }
    }
}

/// What makes a parameter unique in an operation: its name and its place
/// (`in`), read from the component `components` holds for a reference.
fn parameter_key(param: &Value, components: &Value) -> (Value, Value) {
    let mut param = param;
    // A component may itself be a reference to another, to any depth; one
    // seen twice is a cycle, which names nothing.
    let mut seen = BTreeSet::new();
    while let Some(token) = param["$ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("#/components/parameters/"))
    {
        let name = token.replace("~1", "/").replace("~0", "~");
        if !seen.insert(name.clone()) {
            return (Value::Null, Value::Null);
        }
        param = &components[name];
    }
    (param["name"].clone(), param["in"].clone())
}

/// Points each reference in `value` to a component at its new name, from
/// `renames` (by section, then old name): `$ref`s, and the schema names and
/// references of a discriminator's `mapping`.
fn rewrite_refs(value: &mut Value, renames: &BTreeMap<String, BTreeMap<String, String>>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(target)) = map.get_mut("$ref") {
                rewrite_ref(target, renames);
            }
            if let Some(Value::Object(mapping)) = map
                .get_mut("discriminator")
                .and_then(|d| d.get_mut("mapping"))
            {
                for target in mapping.values_mut() {
                    if let Value::String(target) = target {
                        match renames.get("schemas").and_then(|s| s.get(target.as_str())) {
                            Some(new) => *target = new.clone(),
                            None => rewrite_ref(target, renames),
                        }
                    }
                }
            }
            for (key, child) in map.iter_mut() {
                if key != "$ref" {
                    rewrite_refs(child, renames);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| rewrite_refs(v, renames)),
        _ => {}
    }
}

/// `target`, a reference, to a component at its new name.
fn rewrite_ref(target: &mut String, renames: &BTreeMap<String, BTreeMap<String, String>>) {
    let Some(rest) = target.strip_prefix("#/components/") else {
        return;
    };
    let Some((section, rest)) = rest.split_once('/') else {
        return;
    };
    // The component's name is the pointer's next token; what follows it, if
    // anything, points into the component (`User/properties/id`).
    let (token, inner) = match rest.split_once('/') {
        Some((token, inner)) => (token, Some(inner)),
        None => (rest, None),
    };
    // A JSON pointer token: `~1` is `/` and `~0` is `~`.
    let name = token.replace("~1", "/").replace("~0", "~");
    if let Some(new) = renames.get(section).and_then(|s| s.get(&name)) {
        let new = new.replace('~', "~0").replace('/', "~1");
        *target = match inner {
            Some(inner) => format!("#/components/{section}/{new}/{inner}"),
            None => format!("#/components/{section}/{new}"),
        };
    }
}

/// The response of a framework endpoint's error.
fn api_error() -> Value {
    json!({
        "description": "Error response",
        "content": {
            "application/json": {
                "schema": {
                    "type": "object",
                    "title": "APIError",
                    "required": ["code", "message"],
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "Error code",
                            "enum": [
                                "canceled", "unknown", "invalid_argument", "deadline_exceeded",
                                "not_found", "already_exists", "permission_denied",
                                "resource_exhausted", "failed_precondition", "aborted",
                                "out_of_range", "unimplemented", "internal", "unavailable",
                                "data_loss", "unauthenticated",
                            ],
                        },
                        "message": { "type": "string", "description": "Error message" },
                        "details": { "description": "Error details" },
                    },
                },
            },
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An operation's parameter overrides its path item's of the same name
    /// and place, whether either is written out or a reference, even one to
    /// another reference.
    #[test]
    fn an_operations_parameter_overrides_its_path_items() {
        let mut part = json!({
            "paths": { "/invoices": {
                "parameters": [
                    { "$ref": "#/components/parameters/Tenant" },
                    { "name": "limit", "in": "query" },
                ],
                "get": { "parameters": [{ "name": "X-Tenant", "in": "header", "required": false }] },
            } },
            "components": { "parameters": {
                "Tenant": { "$ref": "#/components/parameters/TenantHeader" },
                "TenantHeader": { "name": "X-Tenant", "in": "header", "required": true },
            } },
        });
        push_down(&mut part, "billing", &mut Vec::new());
        assert_eq!(
            part["paths"]["/invoices"]["get"]["parameters"],
            json!([
                { "name": "limit", "in": "query" },
                { "name": "X-Tenant", "in": "header", "required": false },
            ])
        );
    }

    #[test]
    fn a_reference_into_a_component_follows_its_new_name() {
        let renames = BTreeMap::from([(
            "schemas".to_string(),
            BTreeMap::from([
                ("User".to_string(), "billing.User".to_string()),
                ("a/b".to_string(), "billing.a/b".to_string()),
            ]),
        )]);
        for (from, to) in [
            (
                "#/components/schemas/User",
                "#/components/schemas/billing.User",
            ),
            (
                "#/components/schemas/User/properties/id",
                "#/components/schemas/billing.User/properties/id",
            ),
            (
                "#/components/schemas/a~1b",
                "#/components/schemas/billing.a~1b",
            ),
            (
                "#/components/schemas/Other/properties/id",
                "#/components/schemas/Other/properties/id",
            ),
        ] {
            let mut target = from.to_string();
            rewrite_ref(&mut target, &renames);
            assert_eq!(target, to);
        }
    }

    #[test]
    fn a_parameter_reference_is_followed_to_any_depth_but_not_round_a_cycle() {
        let mut components = serde_json::Map::new();
        for i in 0..20 {
            components.insert(
                format!("P{i}"),
                json!({ "$ref": format!("#/components/parameters/P{}", i + 1) }),
            );
        }
        components.insert("P20".into(), json!({ "name": "X-Tenant", "in": "header" }));
        components.insert(
            "Loop".into(),
            json!({ "$ref": "#/components/parameters/Loop" }),
        );
        let components = Value::Object(components);
        assert_eq!(
            parameter_key(
                &json!({ "$ref": "#/components/parameters/P0" }),
                &components
            ),
            (json!("X-Tenant"), json!("header"))
        );
        assert_eq!(
            parameter_key(
                &json!({ "$ref": "#/components/parameters/Loop" }),
                &components
            ),
            (Value::Null, Value::Null)
        );
    }

    #[test]
    fn an_operation_that_isnt_an_object_is_left_out() {
        let mut part = json!({
            "paths": { "/invoices": {
                "get": "not an operation",
                "post": { "operationId": "create" },
            } },
        });
        push_down(&mut part, "billing", &mut Vec::new());
        assert_eq!(
            part["paths"]["/invoices"],
            json!({ "post": { "operationId": "create" } })
        );
    }

    #[test]
    fn a_paths_shape_has_no_parameter_names() {
        assert_eq!(shape("/users/{id}/posts/{post}"), "/users/{}/posts/{}");
        assert_eq!(shape("/"), "/");
    }

    /// Two specs of one service naming the same component keep both.
    #[test]
    fn a_name_taken_gets_a_number() {
        let mut merged = Merged::default();
        let part = || {
            json!({
                "paths": {},
                "components": { "schemas": {
                    "User": { "properties": { "friend": { "$ref": "#/components/schemas/User" } } },
                    "a/b": { "type": "string" },
                } },
            })
        };
        let mut first = part();
        merged.rename_components(&mut first, "users");
        let mut second = part();
        let renames = merged.rename_components(&mut second, "users");
        assert_eq!(renames["schemas"]["User"], "users.User2");
        let schemas = &merged.components["schemas"];
        assert_eq!(
            schemas["users.User2"]["properties"]["friend"]["$ref"],
            "#/components/schemas/users.User2"
        );

        // A name escaped in a reference is renamed too.
        let mut r = "#/components/schemas/a~1b".to_string();
        rewrite_ref(&mut r, &renames);
        assert_eq!(r, "#/components/schemas/users.a~1b2");
    }
}
