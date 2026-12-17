//! Route tables: each service's declared routes, derived from the endpoints
//! its specs declare, and each gateway's, from the app's expose rules
//! ([`crate::queries::gateway_routes`], recorded in the metadata's
//! `Gateway.routes`).
//!
//! The local run builds both from the metadata of the current parse; a
//! deploy from what each deployed image's metadata records, since
//! independently built service versions need not match any one parse. Both
//! read them here, so a local run and a deployed gateway cannot disagree
//! about what 404s.
//!
//! Metadata records what a gateway exposes, but not the endpoints a service
//! declares: [`from_meta`] re-extracts them from the API specs it holds, so
//! the runtime config is the only place an endpoint's sensitivity and
//! Redaction are stored.
//!
//! A table holds templates. The gateway's router derives the other paths a
//! service accepts for each one, such as a trailing slash or a catch-all's
//! empty remainder, so a table records only what the endpoints declare.

use std::collections::BTreeMap;

use encore_lib::runtimepb::endpoint::Recording;
use encore_lib::runtimepb::gateway::Route;
use encore_lib::runtimepb::hosted_service::Route as ServiceRoute;
use encore_lib::runtimepb::redaction_rules::Rules;
use encore_lib::runtimepb::{
    self, Endpoint, FieldPath, FieldPathElement, FormRules, JsonRules, ProtobufRules,
    RedactionRules, Sensitive,
};
use encore_lib::{apipb, metapb};

use crate::expose::Template;
use crate::ir::{
    EndpointEncoding, ExtractedEndpoint, JsonFieldPath, JsonStep, OpenApiRedaction, ProtoFieldPath,
    Redaction, ServiceApi,
};

/// The routes of every endpoint `api`'s service declares, exposed on a
/// gateway or not: what the gateway reaching the service names the route of a
/// call between services by.
pub fn declared_routes(api: &ServiceApi) -> Vec<ServiceRoute> {
    declared(
        &api.service,
        api.specs.iter().flat_map(|spec| &spec.endpoints),
    )
}

/// The routes of `endpoints`, which `service` declares.
fn declared<'a>(
    service: &str,
    endpoints: impl IntoIterator<Item = &'a ExtractedEndpoint>,
) -> Vec<ServiceRoute> {
    endpoints
        .into_iter()
        .flat_map(|ep| {
            let endpoint = Endpoint {
                name: ep.name.clone(),
                recording: recording(ep),
                handler: ep.handler.clone().unwrap_or_default(),
                body_limit: ep.body_limit,
                tags: ep.kv_tags.clone(),
                exposed_on: ep.exposed_on.clone(),
                raw: ep.raw,
                stream: ep.stream,
            };
            endpoint_routes(service, ep)
                .into_iter()
                .map(move |r| ServiceRoute {
                    path: r.path,
                    methods: r.methods,
                    endpoint: Some(endpoint.clone()),
                })
        })
        .collect()
}

/// How `ep`'s requests are recorded. A Sensitive Endpoint's: as one. A
/// gRPC method's, an OpenAPI operation's and a framework endpoint's: redacted
/// of their Sensitive Values, a direction with none recorded as sent. A gRPC
/// method's bodies are redacted in either of its formats, its Sensitive
/// Values found by field number in binary, by JSON key or field name in proto
/// JSON; an OpenAPI operation's and a framework endpoint's in JSON, by
/// property name, with their parameters. Any other endpoint's, none: a
/// passthrough's, which no document describes, and a GraphQL endpoint's,
/// whose Sensitive Values are not yet derived.
// TODO: the Sensitive Values of GraphQL endpoints.
fn recording(ep: &ExtractedEndpoint) -> Option<Recording> {
    if ep.sensitive {
        return Some(Recording::Sensitive(Sensitive {}));
    }
    let entry = |rules: Rules| RedactionRules { rules: Some(rules) };
    let redaction = match (&ep.encoding, &ep.redaction) {
        (EndpointEncoding::RawHttp { .. }, Some(Redaction::OpenApi(r))) => http_redaction(r),
        (EndpointEncoding::Grpc { .. }, Some(Redaction::Protobuf { request, response })) => {
            let rules = |paths: &[ProtoFieldPath]| match paths {
                [] => Vec::new(),
                paths => vec![
                    entry(Rules::Protobuf(ProtobufRules {
                        paths: paths.iter().map(field_path).collect(),
                    })),
                    entry(Rules::Json(JsonRules {
                        paths: paths.iter().flat_map(json_paths).collect(),
                    })),
                ],
            };
            runtimepb::Redaction {
                request: rules(request),
                response: rules(response),
                ..Default::default()
            }
        }
        (EndpointEncoding::RawHttp { .. } | EndpointEncoding::Grpc { .. }, _) => {
            runtimepb::Redaction::default()
        }
        _ => return None,
    };
    Some(Recording::Redaction(redaction))
}

/// `r` as a route's redaction: each media type a direction takes, where it
/// holds a Sensitive Value in any, and the parameters holding one.
fn http_redaction(r: &OpenApiRedaction) -> runtimepb::Redaction {
    let entry = |rules: Rules| RedactionRules { rules: Some(rules) };
    let rules = |paths: &[JsonFieldPath],
                 json: bool,
                 form: &Option<Vec<String>>,
                 whole: bool,
                 omit: bool| {
        if omit {
            return vec![entry(Rules::Omit(runtimepb::Omit {}))];
        }
        let marked = whole || !paths.is_empty() || form.as_ref().is_some_and(|f| !f.is_empty());
        let mut entries = Vec::new();
        if marked && json {
            entries.push(entry(Rules::Json(JsonRules {
                paths: paths.iter().map(openapi_json_path).collect(),
            })));
        }
        if let Some(fields) = form.as_ref().filter(|_| marked) {
            entries.push(entry(Rules::Form(FormRules {
                fields: fields.clone(),
                whole,
            })));
        }
        entries
    };
    runtimepb::Redaction {
        request: rules(
            &r.request_body,
            r.request_json,
            &r.request_form,
            r.request_form_whole,
            r.omit_request_body,
        ),
        response: rules(
            &r.response_body,
            r.response_json,
            &r.response_form,
            r.response_form_whole,
            r.omit_response_body,
        ),
        request_headers: r.request_headers.clone(),
        response_headers: r.response_headers.clone(),
        query: r.query.clone(),
        path_params: r.path_params.clone(),
        cookies: r.cookies.clone(),
    }
}

/// Typed JSON path; array traversal is implicit.
fn openapi_json_path(p: &JsonFieldPath) -> runtimepb::ScrubPath {
    use encore_runtimecfg::scrub;
    runtimepb::ScrubPath {
        entries: p
            .steps
            .iter()
            .filter_map(|step| match step {
                JsonStep::Key(name) => Some(scrub::field(name)),
                JsonStep::AnyKey => Some(scrub::map_value()),
                JsonStep::MapKey => Some(scrub::map_key()),
                JsonStep::AnyIndex => None,
            })
            .collect(),
    }
}

/// `p` as protobuf rules' path: by field number.
fn field_path(p: &ProtoFieldPath) -> FieldPath {
    FieldPath {
        elements: p
            .fields
            .iter()
            .map(|f| FieldPathElement {
                field_number: f.number,
                field_type: f.field_type,
                value_type: f.value_type,
            })
            .collect(),
    }
}

/// Separate paths for every combination of protobuf and JSON field names.
fn json_paths(p: &ProtoFieldPath) -> Vec<runtimepb::ScrubPath> {
    use encore_runtimecfg::scrub;
    let mut paths = vec![scrub::fields(&[])];
    for (i, f) in p.fields.iter().enumerate() {
        let mut next = Vec::new();
        let names = match f.name == f.json_name {
            true => vec![f.json_name.as_str()],
            false => vec![f.json_name.as_str(), f.name.as_str()],
        };
        // Bound alias combinations by redacting their common ancestors.
        if paths.len() * names.len() > 1024 {
            return paths;
        }
        for path in paths {
            for name in &names {
                let mut path = path.clone();
                path.entries.push(scrub::field(*name));
                if f.value_type.is_some() && i + 1 < p.fields.len() {
                    path.entries.push(scrub::map_value());
                }
                next.push(path);
            }
        }
        paths = next;
    }
    paths
}

/// The routes of `ep`, served by `service`.
fn endpoint_routes(service: &str, ep: &ExtractedEndpoint) -> Vec<Route> {
    let claimed = ep.encoding.route();
    let methods: Vec<String> = claimed.methods.iter().map(|m| m.to_string()).collect();
    claimed
        .router_paths()
        .into_iter()
        .map(|path| Route {
            path,
            methods: methods.clone(),
            service: service.to_string(),
            service_path: String::new(),
        })
        .collect()
}

/// The routes metadata describes: what a runtime config carries.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetaRoutes {
    /// Each service's declared routes, by service name: those of every
    /// endpoint its API specs declare, exposed on a gateway or not, as
    /// [`declared_routes`] has them.
    pub services: BTreeMap<String, Vec<ServiceRoute>>,
    /// Each gateway's route table, by gateway name: its `Gateway.routes`, in
    /// order.
    pub gateways: BTreeMap<String, Vec<Route>>,
    /// The API specs that could not be read, each with why. Their endpoints
    /// are missing from `services`.
    pub unread: Vec<String>,
}

impl MetaRoutes {
    /// These routes, Sensitive Values recorded as sent ([`recorded_as_sent`]).
    pub fn recorded_as_sent(mut self) -> Self {
        for routes in self.services.values_mut() {
            recorded_as_sent(routes);
        }
        self
    }
}

/// Makes `routes` record Sensitive Values as sent, as a local run does unless
/// it redacts: a Sensitive Endpoint's and a redacted endpoint's requests are
/// recorded with nothing redacted; an endpoint with no recording keeps none.
pub fn recorded_as_sent(routes: &mut [ServiceRoute]) {
    for endpoint in routes.iter_mut().filter_map(|r| r.endpoint.as_mut()) {
        if endpoint.recording.is_some() {
            endpoint.recording = Some(Recording::Redaction(runtimepb::Redaction::default()));
        }
    }
}

/// The routes `data` describes, the endpoints re-extracted from its services'
/// `api_specs` and the documents `type_set` holds: what extraction yields from
/// the sources.
pub fn from_meta(data: &metapb::Data, type_set: Option<&apipb::TypeSet>) -> MetaRoutes {
    let mut out = MetaRoutes::default();
    let Some(resources) = &data.resources else {
        return out;
    };
    let type_defs = type_set.map_or(&[][..], |ts| &ts.type_defs);
    out.gateways = resources
        .gateways
        .iter()
        .map(|(name, gateway)| {
            let table = gateway
                .routes
                .iter()
                .map(|r| Route {
                    path: r.path.clone(),
                    methods: r.methods.clone(),
                    service: r.service.clone(),
                    service_path: r.service_path.clone(),
                })
                .collect();
            (name.clone(), table)
        })
        .collect();
    for (name, service) in &resources.services {
        let base_tags = effective_service_tags(resources, service);
        let gw_routes: Vec<_> = out
            .gateways
            .iter()
            .flat_map(|(gw, routes)| {
                routes.iter().filter(|r| r.service == *name).map(move |r| {
                    let dst = if r.service_path.is_empty() {
                        &r.path
                    } else {
                        &r.service_path
                    };
                    (gw.as_str(), r, Template::new(dst))
                })
            })
            .collect();
        let mut routes = Vec::new();
        for (i, spec) in service.api_specs.iter().enumerate() {
            let result = match &spec.spec {
                Some(apipb::api_spec::Spec::Encore(api)) => {
                    encore_routes(api, type_defs, &base_tags, &gw_routes)
                }
                _ => spec_endpoints(spec, type_set).map(|endpoints| {
                    let mut rs = declared(name, &endpoints);
                    for r in &mut rs {
                        if let Some(ep) = &mut r.endpoint {
                            ep.exposed_on = exposed_gateways(&r.path, &r.methods, &gw_routes);
                            if !base_tags.is_empty() {
                                let mut merged = base_tags.clone();
                                merged.extend(ep.tags.clone());
                                ep.tags = merged;
                            }
                        }
                    }
                    rs
                }),
            };
            match result {
                Ok(declared) => routes.extend(declared),
                Err(why) => out
                    .unread
                    .push(format!("service {name:?}, API spec {i}: {why}")),
            }
        }
        out.services.insert(name.clone(), routes);
    }
    out
}

/// Computes `domain ancestry -> service.def.tags` effective tags from metadata.
fn effective_service_tags(
    resources: &metapb::Resources,
    service: &metapb::Service,
) -> BTreeMap<String, String> {
    let Some(def) = service.def.as_ref() else {
        return BTreeMap::new();
    };
    let mut chain = Vec::new();
    let mut cur = def.domain.as_str();
    let mut seen = std::collections::HashSet::new();
    while !cur.is_empty() && seen.insert(cur) {
        if let Some(d) = resources.domains.get(cur) {
            chain.push(d);
            cur = d.parent.as_str();
        } else {
            break;
        }
    }
    let mut out = BTreeMap::new();
    for d in chain.into_iter().rev() {
        out.extend(d.tags.clone());
    }
    out.extend(def.tags.clone());
    out
}

/// Returns sorted, unique gateway names exposing `(path, methods)`.
fn exposed_gateways(
    path: &str,
    methods: &[String],
    gw_routes: &[(&str, &Route, Template)],
) -> Vec<String> {
    let mut out = Vec::new();
    if gw_routes.is_empty() {
        return out;
    }
    let path = Template::new(path);
    for (gw, r, dst) in gw_routes {
        if dst.overlaps(&path) && crate::expose::methods_meet(&r.methods, methods) {
            out.push(gw.to_string());
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Native endpoint routes already carried by metadata, its typed endpoints
/// redacted of the Sensitive Values their schemas mark
/// ([`crate::encore_api_redaction`]), the named types those of `type_defs`. A
/// raw endpoint, which no schema describes, has no recording.
fn encore_routes(
    api: &apipb::EncoreApi,
    type_defs: &[encore_lib::schemapb::TypeDef],
    base_tags: &BTreeMap<String, String>,
    gw_routes: &[(&str, &Route, Template)],
) -> Result<Vec<ServiceRoute>, String> {
    use apipb::endpoint::Encoding;
    let template = |path: Option<&apipb::Path>| -> Result<String, String> {
        let path = path.ok_or("native endpoint has no path")?;
        let mut out = String::new();
        for segment in &path.segments {
            out.push('/');
            match apipb::path_segment::SegmentType::try_from(segment.r#type) {
                Ok(apipb::path_segment::SegmentType::Literal) => out.push_str(&segment.value),
                Ok(apipb::path_segment::SegmentType::Param) => {
                    out.push_str(&format!("{{{}}}", segment.value))
                }
                Ok(
                    apipb::path_segment::SegmentType::Wildcard
                    | apipb::path_segment::SegmentType::Fallback,
                ) => out.push_str(&format!("{{*{}}}", segment.value)),
                Err(_) => return Err("native endpoint has an unknown path segment".into()),
            }
        }
        Ok(if out.is_empty() { "/".into() } else { out })
    };
    let mut routes = Vec::new();
    for endpoint in &api.endpoints {
        let (paths, mut methods) = match endpoint.encoding.as_ref() {
            Some(Encoding::RawHttp(http)) => (
                vec![template(http.path.as_ref())?],
                http.http_methods.clone(),
            ),
            Some(Encoding::TypedHttp(http)) => (
                vec![template(http.path.as_ref())?],
                http.request
                    .iter()
                    .flat_map(|r| r.methods.iter().cloned())
                    .collect(),
            ),
            Some(Encoding::Grpc(grpc)) => (vec![grpc.path.clone()], vec!["POST".into()]),
            Some(Encoding::Graphql(graphql)) => (
                vec![template(graphql.path.as_ref())?],
                crate::ir::GRAPHQL_METHODS
                    .iter()
                    .map(|m| m.to_string())
                    .collect(),
            ),
            Some(Encoding::HttpPassthrough(http)) => {
                let prefix = http.prefix.trim_end_matches('/');
                let mut paths = vec![format!("{prefix}/{{*rest}}")];
                if !prefix.is_empty() {
                    paths.insert(0, prefix.to_string());
                }
                (paths, http.methods.clone())
            }
            None => {
                return Err(format!(
                    "native endpoint {:?} has no encoding",
                    endpoint.name
                ));
            }
        };
        methods.sort();
        methods.dedup();
        let raw = matches!(endpoint.encoding.as_ref(), Some(Encoding::RawHttp(_)));
        let stream = matches!(
            endpoint.encoding.as_ref(),
            Some(Encoding::TypedHttp(http))
                if http.request.iter().any(|r| matches!(
                    r.request.as_ref().and_then(|b| b.body.as_ref()),
                    Some(apipb::http_body::Body::Stream(_))
                )) || matches!(
                    http.response
                        .as_ref()
                        .and_then(|r| r.response.as_ref())
                        .and_then(|b| b.body.as_ref()),
                    Some(apipb::http_body::Body::Stream(_))
                )
        );
        let mut tags = base_tags.clone();
        if let Some(def) = endpoint.def.as_ref() {
            tags.extend(def.kv_tags.clone());
        }
        let ep_base = Endpoint {
            name: endpoint.name.clone(),
            recording: match endpoint.def.as_ref().is_some_and(|def| def.sensitive) {
                true => Some(Recording::Sensitive(Sensitive {})),
                false => crate::encore_api_redaction::redaction(endpoint, type_defs)
                    .map(|r| Recording::Redaction(http_redaction(&r))),
            },
            handler: endpoint
                .def
                .as_ref()
                .map(|def| def.handler.clone())
                .unwrap_or_default(),
            // A stream has no body.
            body_limit: match endpoint.encoding.as_ref() {
                Some(Encoding::TypedHttp(_) | Encoding::RawHttp(_)) if !stream => {
                    endpoint.def.as_ref().and_then(|d| d.body_limit)
                }
                _ => None,
            },
            tags,
            exposed_on: Vec::new(),
            raw,
            stream,
        };
        routes.extend(paths.into_iter().map(|path| {
            let mut ep = ep_base.clone();
            ep.exposed_on = exposed_gateways(&path, &methods, gw_routes);
            ServiceRoute {
                path,
                methods: methods.clone(),
                endpoint: Some(ep),
            }
        }));
    }
    Ok(routes)
}

/// The endpoints `spec` declares, extracted as from its sources: exposure
/// aside, which metadata records per gateway, and docs.
fn spec_endpoints(
    spec: &apipb::ApiSpec,
    type_set: Option<&apipb::TypeSet>,
) -> Result<Vec<ExtractedEndpoint>, String> {
    use apipb::api_spec::Spec;
    let declared = |name: &str, encoding: EndpointEncoding, sensitive: bool| ExtractedEndpoint {
        name: name.to_string(),
        doc: None,
        tags: Vec::new(),
        kv_tags: Default::default(),
        raw: false,
        stream: false,
        spec_index: 0,
        exposed_on: Vec::new(),
        exposed: Vec::new(),
        encoding,
        sensitive,
        redaction: None,
        handler: None,
        body_limit: None,
    };
    let Some(spec) = &spec.spec else {
        // An entry whose spec failed to parse declares none.
        return Ok(Vec::new());
    };
    match spec {
        Spec::Openapi(api) => {
            let doc = type_set
                .and_then(|ts| ts.openapi.get(api.index as usize))
                .ok_or_else(|| format!("no OpenAPI document at index {}", api.index))?;
            // Canonical JSON.
            match crate::apispec::openapi::parse(0, "openapi.json", &doc.spec) {
                (Some(out), _) => Ok(out.endpoints),
                (None, diags) => Err(diags
                    .into_iter()
                    .map(|d| d.message)
                    .collect::<Vec<_>>()
                    .join("; ")),
            }
        }
        Spec::Graphql(api) => Ok(vec![declared(
            &api.name,
            EndpointEncoding::GraphQl {
                path: crate::queries::mount_path(&api.path),
            },
            api.sensitive,
        )]),
        Spec::Grpc(api) => {
            let files = type_set
                .and_then(|ts| ts.protos.get(api.index as usize))
                .and_then(|protos| protos.files.as_ref())
                .ok_or_else(|| format!("no descriptor set at index {}", api.index))?;
            crate::apispec::grpc::stored_endpoints(&files.0, &api.services)
        }
        Spec::Http(api) => Ok(vec![declared(
            &api.name,
            EndpointEncoding::Http {
                prefix: api.prefix.clone(),
                methods: api.methods.clone(),
            },
            api.sensitive,
        )]),
        // Native routes are read directly by `from_meta`.
        Spec::Encore(_) => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{
        EndpointEncoding, ExtractedEndpoint, GRAPHQL_METHODS, HttpPath, PathSegment, SpecOutput,
    };

    fn path(segments: &[PathSegment]) -> HttpPath {
        HttpPath {
            segments: segments.to_vec(),
        }
    }

    fn endpoint(name: &str, exposed_on: &[&str], encoding: EndpointEncoding) -> ExtractedEndpoint {
        ExtractedEndpoint {
            name: name.to_string(),
            doc: None,
            tags: Vec::new(),
            kv_tags: Default::default(),
            raw: false,
            stream: false,
            spec_index: 0,
            exposed_on: exposed_on.iter().map(|g| g.to_string()).collect(),
            exposed: Vec::new(),
            encoding,
            sensitive: false,
            redaction: None,
            handler: None,
            body_limit: None,
        }
    }

    fn service(name: &str, endpoints: Vec<ExtractedEndpoint>) -> ServiceApi {
        ServiceApi {
            service: name.to_string(),
            specs: vec![SpecOutput {
                openapi_headers: None,
                content: None,
                endpoints,
            }],
        }
    }

    fn route(path: &str, methods: &[&str], service: &str) -> Route {
        Route {
            path: path.to_string(),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            service: service.to_string(),
            service_path: String::new(),
        }
    }

    #[test]
    fn encore_metadata_keeps_sensitive_endpoint_routes() {
        let spec = apipb::ApiSpec {
            spec: Some(apipb::api_spec::Spec::Encore(apipb::EncoreApi {
                endpoints: vec![apipb::Endpoint {
                    name: "Secret".into(),
                    def: Some(apipb::EndpointDef {
                        sensitive: true,
                        ..Default::default()
                    }),
                    encoding: Some(apipb::endpoint::Encoding::RawHttp(apipb::RawHttpEncoding {
                        http_methods: vec!["POST".into()],
                        path: Some(apipb::Path {
                            segments: vec![
                                apipb::PathSegment {
                                    r#type: 0,
                                    value: "secret".into(),
                                    ..Default::default()
                                },
                                apipb::PathSegment {
                                    r#type: 1,
                                    value: "id".into(),
                                    ..Default::default()
                                },
                            ],
                        }),
                    })),
                }],
            })),
        };
        let meta = metapb::Data {
            resources: Some(metapb::Resources {
                services: [(
                    "users".into(),
                    metapb::Service {
                        api_specs: vec![spec],
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let routes = from_meta(&meta, None);
        assert!(routes.unread.is_empty());
        let declared = &routes.services["users"];
        assert_eq!(declared.len(), 1);
        assert_eq!(declared[0].path, "/secret/{id}");
        assert_eq!(declared[0].methods, ["POST"]);
        let ep = declared[0].endpoint.as_ref().unwrap();
        assert_eq!(ep.name, "Secret");
        assert!(matches!(ep.recording, Some(Recording::Sensitive(_))));
    }

    #[test]
    fn each_encoding_expands_to_its_routes() {
        let api = service(
            "users",
            vec![
                endpoint(
                    "get",
                    &["api"],
                    EndpointEncoding::RawHttp {
                        methods: vec!["GET".into()],
                        path: path(&[
                            PathSegment::Literal("users".into()),
                            PathSegment::Param("id".into()),
                        ]),
                    },
                ),
                endpoint(
                    "grpc",
                    &["api"],
                    EndpointEncoding::Grpc {
                        path: "/users.Users/Get".into(),
                        request_type: "users.GetRequest".into(),
                        response_type: "users.User".into(),
                        stream_in: false,
                        stream_out: false,
                    },
                ),
                endpoint(
                    "graphql",
                    &["api"],
                    EndpointEncoding::GraphQl {
                        path: path(&[PathSegment::Literal("graphql".into())]),
                    },
                ),
                endpoint(
                    "raw",
                    &["api"],
                    EndpointEncoding::Http {
                        prefix: "/llm/".into(),
                        methods: vec!["POST".into()],
                    },
                ),
            ],
        );

        // Templates only: the trailing-slash and empty-remainder variants are
        // the router's to derive.
        let routes: Vec<Route> = declared_routes(&api)
            .into_iter()
            .map(|r| Route {
                path: r.path,
                methods: r.methods,
                service: "users".into(),
                ..Default::default()
            })
            .collect();
        assert_eq!(
            routes,
            [
                route("/users/{id}", &["GET"], "users"),
                route("/users.Users/Get", &["POST"], "users"),
                route("/graphql", GRAPHQL_METHODS, "users"),
                // The mount point, and the catch-all below it.
                route("/llm", &["POST"], "users"),
                route("/llm/{*rest}", &["POST"], "users"),
            ]
        );
    }

    #[test]
    fn declared_routes_hold_every_endpoint_exposed_or_not() {
        let get = |segment: &str| EndpointEncoding::RawHttp {
            methods: vec!["GET".into()],
            path: path(&[PathSegment::Literal(segment.into())]),
        };
        let api = service(
            "users",
            vec![
                endpoint("public", &["api"], get("users")),
                endpoint("internal", &[], get("internal")),
            ],
        );
        // An OpenAPI operation, nothing marked: nothing to redact.
        let endpoint = |name: &str, exposed_on: &[&str]| {
            Some(Endpoint {
                name: name.into(),
                recording: Some(Recording::Redaction(runtimepb::Redaction::default())),
                handler: String::new(),
                body_limit: None,
                tags: BTreeMap::new(),
                exposed_on: exposed_on.iter().map(|s| s.to_string()).collect(),
                raw: false,
                stream: false,
            })
        };
        assert_eq!(
            declared_routes(&api),
            [
                ServiceRoute {
                    path: "/users".into(),
                    methods: vec!["GET".into()],
                    endpoint: endpoint("public", &["api"]),
                },
                ServiceRoute {
                    path: "/internal".into(),
                    methods: vec!["GET".into()],
                    endpoint: endpoint("internal", &[]),
                },
            ]
        );
    }

    #[test]
    fn every_route_of_an_endpoint_carries_its_sensitivity_and_sensitive_values() {
        use crate::ir::ProtoField;
        use encore_lib::runtimepb::FieldType;
        let mut raw = endpoint(
            "raw",
            &["api"],
            EndpointEncoding::Http {
                prefix: "/llm".into(),
                methods: vec!["POST".into()],
            },
        );
        raw.sensitive = true;
        let mut login = endpoint(
            "auth.Auth.Login",
            &["api"],
            EndpointEncoding::Grpc {
                path: "/auth.Auth/Login".into(),
                request_type: "auth.Req".into(),
                response_type: "auth.Resp".into(),
                stream_in: false,
                stream_out: false,
            },
        );
        login.redaction = Some(Redaction::Protobuf {
            request: vec![ProtoFieldPath {
                fields: vec![ProtoField {
                    number: 1,
                    name: "password".into(),
                    json_name: "password".into(),
                    field_type: FieldType::String as i32,
                    value_type: None,
                    repeated: false,
                }],
            }],
            response: vec![],
        });
        let unmarked = endpoint(
            "auth.Auth.Ping",
            &["api"],
            EndpointEncoding::Grpc {
                path: "/auth.Auth/Ping".into(),
                request_type: "auth.Req".into(),
                response_type: "auth.Resp".into(),
                stream_in: false,
                stream_out: false,
            },
        );
        let passthrough = endpoint(
            "proxy",
            &["api"],
            EndpointEncoding::Http {
                prefix: "/proxy".into(),
                methods: vec!["GET".into()],
            },
        );
        let graphql = endpoint(
            "graph",
            &["api"],
            EndpointEncoding::GraphQl {
                path: path(&[PathSegment::Literal("graphql".into())]),
            },
        );
        let routes = declared_routes(&service(
            "users",
            vec![raw, login, unmarked, passthrough, graphql],
        ));
        let recording = |i: usize| {
            let endpoint = routes[i].endpoint.as_ref().unwrap();
            endpoint.recording.clone()
        };
        let redaction = |i: usize| match recording(i) {
            Some(Recording::Redaction(r)) => r,
            other => panic!("{other:?}"),
        };

        // The mount point and its catch-all alike.
        let entry = |rules: Rules| RedactionRules { rules: Some(rules) };
        assert_eq!(routes.len(), 7, "{routes:?}");
        for i in 0..2 {
            assert_eq!(recording(i), Some(Recording::Sensitive(Sensitive {})));
        }
        // Binary by number, proto JSON by key or name.
        assert_eq!(
            redaction(2).request,
            [
                entry(Rules::Protobuf(ProtobufRules {
                    paths: vec![FieldPath {
                        elements: vec![FieldPathElement {
                            field_number: 1,
                            field_type: FieldType::String.into(),
                            value_type: None,
                        }],
                    }],
                })),
                entry(Rules::Json(JsonRules {
                    paths: vec![encore_runtimecfg::scrub::fields(&["password"])],
                })),
            ]
        );
        // Nothing marked: nothing to redact, recorded as sent.
        assert!(redaction(2).response.is_empty());
        assert_eq!(redaction(3), runtimepb::Redaction::default());
        // A passthrough and a GraphQL endpoint: named, no recording.
        for route in &routes[4..] {
            let endpoint = route.endpoint.as_ref().unwrap();
            assert_eq!(endpoint.recording, None, "{route:?}");
        }
    }

    #[test]
    fn recorded_as_sent_routes_record_as_sent_what_they_record() {
        let entry = |rules: Rules| RedactionRules { rules: Some(rules) };
        let route = |path: &str, recording: Option<Recording>| ServiceRoute {
            path: path.into(),
            methods: Vec::new(),
            endpoint: Some(Endpoint {
                name: "E".into(),
                recording,
                handler: String::new(),
                body_limit: None,
                ..Default::default()
            }),
        };
        let redaction = runtimepb::Redaction {
            request: vec![
                entry(Rules::Protobuf(ProtobufRules::default())),
                entry(Rules::Json(JsonRules::default())),
            ],
            response: vec![entry(Rules::Omit(runtimepb::Omit {}))],
            request_headers: vec!["x-api-key".into()],
            response_headers: vec!["set-token".into()],
            query: vec!["otp".into()],
            path_params: vec!["id".into()],
            cookies: vec!["session".into()],
        };
        let mut routes = vec![
            route("/login", Some(Recording::Redaction(redaction))),
            route("/hooks/{*rest}", Some(Recording::Sensitive(Sensitive {}))),
            route("/proxy/{*rest}", None),
            ServiceRoute {
                path: "/unknown".into(),
                methods: Vec::new(),
                endpoint: None,
            },
        ];
        recorded_as_sent(&mut routes);
        let as_sent = Some(Recording::Redaction(runtimepb::Redaction::default()));
        assert_eq!(
            routes,
            [
                route("/login", as_sent.clone()),
                route("/hooks/{*rest}", as_sent),
                route("/proxy/{*rest}", None),
                ServiceRoute {
                    path: "/unknown".into(),
                    methods: Vec::new(),
                    endpoint: None,
                },
            ]
        );
    }

    #[test]
    fn an_openapi_operations_routes_carry_its_json_rules_and_parameters() {
        use crate::ir::{JsonFieldPath, JsonStep, OpenApiRedaction};
        let mut pay = endpoint(
            "pay",
            &["api"],
            EndpointEncoding::RawHttp {
                methods: vec!["POST".into()],
                path: path(&[PathSegment::Literal("pay".into())]),
            },
        );
        let key = |name: &str| JsonStep::Key(name.into());
        pay.redaction = Some(Redaction::OpenApi(OpenApiRedaction {
            request_body: vec![
                JsonFieldPath {
                    steps: vec![key("meta"), JsonStep::AnyKey, key("card")],
                },
                JsonFieldPath {
                    steps: vec![key("items"), JsonStep::AnyIndex, key("pin-code")],
                },
            ],
            request_headers: vec!["x-api-key".into()],
            query: vec!["otp".into()],
            path_params: vec!["account".into()],
            cookies: vec!["session".into()],
            request_json: true,
            response_json: true,
            ..Default::default()
        }));
        let [route] = declared_routes(&service("billing", vec![pay]))
            .try_into()
            .unwrap();
        let Some(Recording::Redaction(route)) = route.endpoint.unwrap().recording else {
            panic!("redacted");
        };
        // Maps consume an entry; arrays traverse implicitly.
        assert_eq!(
            route.request,
            [RedactionRules {
                rules: Some(Rules::Json(JsonRules {
                    paths: vec![
                        encore_runtimecfg::scrub::Path {
                            entries: vec![
                                encore_runtimecfg::scrub::field("meta"),
                                encore_runtimecfg::scrub::map_value(),
                                encore_runtimecfg::scrub::field("card")
                            ]
                        },
                        encore_runtimecfg::scrub::fields(&["items", "pin-code"])
                    ],
                })),
            }]
        );
        // Nothing marked in the response: recorded as sent.
        assert!(route.response.is_empty());
        assert_eq!(route.request_headers, ["x-api-key"]);
        assert!(route.response_headers.is_empty());
        assert_eq!(route.query, ["otp"]);
        assert_eq!(route.path_params, ["account"]);
        assert_eq!(route.cookies, ["session"]);
    }

    #[test]
    fn an_openapi_operations_forms_carry_their_fields_beside_its_json() {
        use crate::ir::{JsonFieldPath, JsonStep, OpenApiRedaction};
        let pay = |redaction: OpenApiRedaction| {
            let mut ep = endpoint(
                "pay",
                &["api"],
                EndpointEncoding::RawHttp {
                    methods: vec!["POST".into()],
                    path: path(&[PathSegment::Literal("pay".into())]),
                },
            );
            ep.redaction = redaction.non_empty().map(Redaction::OpenApi);
            let [route] = declared_routes(&service("billing", vec![ep]))
                .try_into()
                .unwrap();
            match route.endpoint.unwrap().recording {
                Some(Recording::Redaction(r)) => r,
                other => panic!("{other:?}"),
            }
        };
        let entry = |rules: Rules| RedactionRules { rules: Some(rules) };
        let form = |fields: &[&str]| {
            entry(Rules::Form(FormRules {
                fields: fields.iter().map(|f| f.to_string()).collect(),
                ..Default::default()
            }))
        };
        let json = |paths: &[&str]| {
            entry(Rules::Json(JsonRules {
                paths: paths
                    .iter()
                    .map(|p| encore_runtimecfg::scrub::fields(&[p]))
                    .collect(),
            }))
        };
        // A form marked, its JSON not: both, the JSON redacting nothing.
        let marked_form = pay(OpenApiRedaction {
            request_form: Some(vec!["card".into()]),
            request_json: true,
            response_form: Some(Vec::new()),
            ..Default::default()
        });
        assert_eq!(marked_form.request, [json(&[]), form(&["card"])]);
        // A direction marked nowhere: recorded as sent.
        assert!(marked_form.response.is_empty());
        // JSON marked, its form not: the form recorded, nothing redacted.
        let marked_json = pay(OpenApiRedaction {
            request_body: vec![JsonFieldPath {
                steps: vec![JsonStep::Key("card".into())],
            }],
            request_json: true,
            request_form: Some(Vec::new()),
            ..Default::default()
        });
        assert_eq!(marked_json.request, [json(&["card"]), form(&[])]);
        let whole = pay(OpenApiRedaction {
            request_form: Some(Vec::new()),
            request_form_whole: true,
            response_form: Some(Vec::new()),
            response_form_whole: true,
            ..Default::default()
        });
        let expected = entry(Rules::Form(FormRules {
            whole: true,
            ..Default::default()
        }));
        assert_eq!(whole.request.as_slice(), std::slice::from_ref(&expected));
        assert_eq!(whole.response, [expected]);
        let withheld = pay(OpenApiRedaction {
            request_json: true,
            request_form: Some(vec!["card".into()]),
            omit_request_body: true,
            omit_response_body: true,
            ..Default::default()
        });
        let expected = entry(Rules::Omit(runtimepb::Omit {}));
        assert_eq!(withheld.request.as_slice(), std::slice::from_ref(&expected));
        assert_eq!(withheld.response, [expected]);
        // Nothing marked: nothing to redact.
        assert_eq!(
            pay(OpenApiRedaction {
                request_json: true,
                request_form: Some(Vec::new()),
                ..Default::default()
            }),
            runtimepb::Redaction::default()
        );
    }

    #[test]
    fn proto_json_paths_cover_aliases_arrays_and_map_values() {
        use crate::ir::ProtoField;
        use encore_lib::runtimepb::FieldType;
        let field = |number, name: &str, json_name: &str, value_type, repeated| ProtoField {
            number,
            name: name.into(),
            json_name: json_name.into(),
            field_type: FieldType::Unspecified as i32,
            value_type,
            repeated,
        };
        let map = Some(FieldType::Unspecified as i32);
        let path = |fields: Vec<ProtoField>| json_paths(&ProtoFieldPath { fields });
        assert_eq!(
            path(vec![
                field(2, "by_name", "byName", map, false),
                field(1, "number", "number", None, false),
            ]),
            vec![
                encore_runtimecfg::scrub::Path {
                    entries: vec![
                        encore_runtimecfg::scrub::field("byName"),
                        encore_runtimecfg::scrub::map_value(),
                        encore_runtimecfg::scrub::field("number")
                    ]
                },
                encore_runtimecfg::scrub::Path {
                    entries: vec![
                        encore_runtimecfg::scrub::field("by_name"),
                        encore_runtimecfg::scrub::map_value(),
                        encore_runtimecfg::scrub::field("number")
                    ]
                }
            ]
        );
        assert_eq!(
            path(vec![
                field(1, "cards", "cards", None, true),
                field(3, "user_password", "userPassword", None, false),
            ]),
            vec![
                encore_runtimecfg::scrub::fields(&["cards", "userPassword"]),
                encore_runtimecfg::scrub::fields(&["cards", "user_password"])
            ]
        );
        // Terminal fields select the whole map or array.
        assert_eq!(
            path(vec![field(2, "by_name", "byName", map, false)]),
            vec![
                encore_runtimecfg::scrub::fields(&["byName"]),
                encore_runtimecfg::scrub::fields(&["by_name"])
            ]
        );
        assert_eq!(
            path(vec![field(4, "tags", "tags", None, true)]),
            vec![encore_runtimecfg::scrub::fields(&["tags"])]
        );
    }

    #[test]
    fn nested_proto_aliases_cover_mixed_names() {
        use crate::ir::ProtoField;
        use encore_runtimecfg::scrub::fields;
        let field = |name: &str, json_name: &str| ProtoField {
            number: 1,
            name: name.into(),
            json_name: json_name.into(),
            field_type: 0,
            value_type: None,
            repeated: false,
        };
        let paths = json_paths(&ProtoFieldPath {
            fields: vec![field("user_info", "userInfo"), field("api_key", "apiKey")],
        });
        assert_eq!(
            paths,
            vec![
                fields(&["userInfo", "apiKey"]),
                fields(&["userInfo", "api_key"]),
                fields(&["user_info", "apiKey"]),
                fields(&["user_info", "api_key"])
            ]
        );
    }

    #[test]
    fn proto_alias_expansion_is_bounded_by_redacting_ancestors() {
        use crate::ir::ProtoField;
        let path = ProtoFieldPath {
            fields: (0..11)
                .map(|_| ProtoField {
                    number: 1,
                    name: "api_key".into(),
                    json_name: "apiKey".into(),
                    field_type: 0,
                    value_type: None,
                    repeated: false,
                })
                .collect(),
        };
        let paths = json_paths(&path);
        assert_eq!(paths.len(), 1024);
        assert!(paths.iter().all(|p| p.entries.len() == 10));
    }
}
