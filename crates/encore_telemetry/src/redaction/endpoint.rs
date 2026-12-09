//! Service endpoint lookup and recording policy.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use encore_runtimecfg::route_match::RouteMatcher;

/// One route of an endpoint a service declares: a path template and the
/// methods it answers, the service being whichever declares it. The runtime
/// config's own type for a hosted service's routes.
pub use encore_runtimecfg::pb::hosted_service::Route as ServiceRoute;

/// What is sensitive in a body read as one format, as the runtime config
/// carries it.
pub use encore_runtimecfg::pb::{FieldPath, FormRules, JsonRules, ProtobufRules, RedactionRules};
pub use encore_runtimecfg::scrub::{self, Path};

/// What telemetry may record of a request matching an endpoint, as the route
/// of it its service declares says: nothing of its bodies for an endpoint not
/// known, or one whose recording is unset.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EndpointCapture {
    /// Whether the endpoint is a Sensitive Endpoint: none of its bodies,
    /// headers, query string, or path parameter values are recorded.
    pub sensitive: bool,
    /// How its request's body is recorded; none: not at all.
    pub request: Option<Arc<Rules>>,
    /// How its response's body is recorded; none: not at all.
    pub response: Option<Arc<Rules>>,
    /// Its parameters holding Sensitive Values, recorded redacted.
    pub params: SensitiveParams,
}

/// The parameters of an endpoint holding Sensitive Values, as its route
/// lists them: each recorded redacted whole.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SensitiveParams {
    /// Header names, lowercase.
    pub request_headers: Vec<String>,
    pub response_headers: Vec<String>,
    /// Query parameter names; each matches its deep-object form too.
    pub query: Vec<String>,
    /// Path parameter names, as the route template names them.
    pub path_params: Vec<String>,
    /// Cookie names.
    pub cookies: Vec<String>,
}

impl EndpointCapture {
    /// What `route` says.
    fn of(route: &ServiceRoute) -> Self {
        use encore_runtimecfg::pb::endpoint::Recording;
        match route.endpoint.as_ref().and_then(|e| e.recording.as_ref()) {
            None => EndpointCapture::default(),
            Some(Recording::Sensitive(_)) => EndpointCapture {
                sensitive: true,
                ..Default::default()
            },
            Some(Recording::Redaction(redaction)) => {
                let rules = |listed: &[RedactionRules]| Rules::listed(listed).map(Arc::new);
                let lowercase =
                    |names: &[String]| names.iter().map(|n| n.to_ascii_lowercase()).collect();
                EndpointCapture {
                    sensitive: false,
                    request: rules(&redaction.request),
                    response: rules(&redaction.response),
                    params: SensitiveParams {
                        request_headers: lowercase(&redaction.request_headers),
                        response_headers: lowercase(&redaction.response_headers),
                        query: redaction.query.clone(),
                        path_params: redaction.path_params.clone(),
                        cookies: redaction.cookies.clone(),
                    },
                }
            }
        }
    }
}

pub use encore_runtimecfg::redact::{ProtoPath, Rules};

/// The routes of every endpoint each service declares, exposed on a gateway
/// or not, by service: what a request handed to a service is matched to its
/// route and endpoint by. Clones share their tables, which [`Self::set`] replaces.
#[derive(Clone, Default)]
pub struct EndpointRoutes(Arc<RwLock<HashMap<String, ServiceTable>>>);

/// One service's table, and what telemetry may record of each of its
/// routes, by [`RouteId`].
#[derive(Default)]
struct ServiceTable {
    matcher: RouteMatcher,
    endpoints: Vec<Endpoint>,
}

impl EndpointRoutes {
    /// The tables of `services`, each a service's name and the routes it
    /// declares.
    pub fn new<'a>(services: impl IntoIterator<Item = (&'a str, &'a [ServiceRoute])>) -> Self {
        let endpoints = EndpointRoutes::default();
        endpoints.set(services);
        endpoints
    }

    /// Replaces the tables with those of `services`, each a service's name
    /// and the routes it declares. A service named twice has both lists.
    /// Conflicts keep the first route, as in a gateway's table; the parser
    /// diagnoses them.
    pub fn set<'a>(&self, services: impl IntoIterator<Item = (&'a str, &'a [ServiceRoute])>) {
        let mut by_service: HashMap<&str, Vec<&ServiceRoute>> = HashMap::new();
        for (service, routes) in services {
            by_service.entry(service).or_default().extend(routes);
        }
        let tables = by_service
            .into_iter()
            .map(|(service, routes)| {
                let matcher = RouteMatcher::build(
                    routes
                        .iter()
                        .map(|r| (r.path.as_str(), r.methods.as_slice(), endpoint_name(r))),
                )
                .0;
                let endpoints = routes
                    .iter()
                    .map(|r| Endpoint {
                        route: r.path.clone(),
                        name: Some(endpoint_name(r).to_owned()).filter(|name| !name.is_empty()),
                        capture: Arc::new(EndpointCapture::of(r)),
                    })
                    .collect();
                (service.to_string(), ServiceTable { matcher, endpoints })
            })
            .collect();
        *self.0.write().expect("endpoint routes lock poisoned") = tables;
    }

    /// Whether `service` is configured, even if it declares no routes.
    pub fn has_service(&self, service: &str) -> bool {
        self.0
            .read()
            .expect("endpoint routes lock poisoned")
            .contains_key(service)
    }

    /// The template of the route `service` serves `method` at `path` by, if
    /// it declares one.
    pub fn route(&self, service: &str, method: &str, path: &str) -> Option<String> {
        self.endpoint(service, method, path).map(|e| e.route)
    }

    /// The route `service` serves `method` at `path` by, and its endpoint, if
    /// it declares one.
    pub fn endpoint(&self, service: &str, method: &str, path: &str) -> Option<Endpoint> {
        let tables = self.0.read().expect("endpoint routes lock poisoned");
        let table = tables.get(service)?;
        let id = table.matcher.matched(method, path).ok()?;
        Some(table.endpoints[id.0].clone())
    }
}

/// An endpoint a request matches.
#[derive(Debug, Clone, PartialEq)]
pub struct Endpoint {
    /// The template of the route it matched.
    pub route: String,
    /// Its declared name, when the runtime config gives it.
    pub name: Option<String>,
    /// What telemetry may record of the request.
    pub capture: Arc<EndpointCapture>,
}

impl std::fmt::Debug for EndpointRoutes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tables = self.0.read().expect("endpoint routes lock poisoned");
        let mut services: Vec<_> = tables.keys().collect();
        services.sort();
        f.debug_tuple("EndpointRoutes").field(&services).finish()
    }
}

fn endpoint_name(route: &ServiceRoute) -> &str {
    route
        .endpoint
        .as_ref()
        .map_or("", |endpoint| endpoint.name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_runtimecfg::pb::gateway::Route;

    fn route(path: &str, methods: &[&str], service: &str) -> Route {
        Route {
            path: path.to_string(),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            service: service.to_string(),
            service_path: String::new(),
        }
    }

    /// A route a service declares.
    fn service_route(path: &str, methods: &[&str]) -> ServiceRoute {
        ServiceRoute {
            path: path.to_string(),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            endpoint: None,
        }
    }

    /// The tables of `routes`, each declared by the service it names.
    fn tables(routes: &[Route]) -> EndpointRoutes {
        let services: Vec<(&str, Vec<ServiceRoute>)> = routes
            .iter()
            .map(|r| {
                let methods: Vec<&str> = r.methods.iter().map(String::as_str).collect();
                (r.service.as_str(), vec![service_route(&r.path, &methods)])
            })
            .collect();
        EndpointRoutes::new(services.iter().map(|(s, r)| (*s, r.as_slice())))
    }

    #[test]
    fn endpoint_routes_match_within_each_service_and_are_replaced_by_set() {
        let endpoints = tables(&[
            route("/users/{id}", &["GET"], "users"),
            route("/charge", &["POST"], "billing"),
        ]);
        let shared = endpoints.clone();
        assert_eq!(
            shared.route("users", "GET", "/users/42").as_deref(),
            Some("/users/{id}")
        );
        assert_eq!(
            shared.route("billing", "post", "/charge").as_deref(),
            Some("/charge")
        );
        // Another service's, a wrong method, an undeclared path.
        assert_eq!(shared.route("billing", "GET", "/users/42"), None);
        assert_eq!(shared.route("users", "DELETE", "/users/42"), None);
        assert_eq!(shared.route("users", "GET", "/elsewhere"), None);
        assert_eq!(shared.route("ghost", "GET", "/"), None);

        endpoints.set([("users", &[service_route("/users", &["GET"])][..])]);
        assert_eq!(shared.route("users", "GET", "/users/42"), None);
        assert_eq!(
            shared.route("users", "GET", "/users").as_deref(),
            Some("/users")
        );
    }

    #[test]
    fn a_passthrough_is_named_by_the_template_it_matches() {
        // As the parser records a passthrough at `/` and one at `/llm`.
        let endpoints = tables(&[
            route("/{*rest}", &[], "web"),
            route("/llm", &["POST"], "llm"),
            route("/llm/{*rest}", &["POST"], "llm"),
        ]);
        for (service, path, template) in [
            ("web", "/", "/{*rest}"),
            ("web", "/greetings", "/{*rest}"),
            ("web", "/a/b", "/{*rest}"),
            ("llm", "/llm", "/llm"),
            ("llm", "/llm/", "/llm/{*rest}"),
            ("llm", "/llm/v1/chat", "/llm/{*rest}"),
        ] {
            assert_eq!(
                endpoints.route(service, "POST", path).as_deref(),
                Some(template),
                "{service} {path}"
            );
        }
        assert_eq!(endpoints.route("llm", "POST", "/elsewhere"), None);
    }

    #[test]
    fn an_endpoint_carries_what_its_route_says_telemetry_may_record() {
        use encore_runtimecfg::pb::endpoint::Recording;
        use encore_runtimecfg::pb::redaction_rules::Rules as Listed;
        use encore_runtimecfg::pb::{Endpoint as Declared, Redaction, Sensitive};
        use encore_runtimecfg::pb::{FieldPathElement, FieldType};
        let protobuf = ProtobufRules {
            paths: vec![FieldPath {
                elements: vec![
                    FieldPathElement {
                        field_number: 3,
                        field_type: FieldType::Unspecified.into(),
                        value_type: Some(FieldType::Unspecified.into()),
                    },
                    FieldPathElement {
                        field_number: 1,
                        field_type: FieldType::String.into(),
                        value_type: None,
                    },
                ],
            }],
        };
        let json = JsonRules {
            paths: vec![encore_runtimecfg::scrub::fields(&["secret"])],
        };
        let entry = |rules: Listed| RedactionRules { rules: Some(rules) };
        let declared = |path: &str, recording: Option<Recording>| ServiceRoute {
            endpoint: Some(Declared {
                name: "E".into(),
                handler: String::new(),
                body_limit: None,
                recording,
                ..Default::default()
            }),
            ..service_route(path, &["GET"])
        };
        let redaction = |listed: Vec<RedactionRules>| {
            Some(Recording::Redaction(Redaction {
                request: listed.clone(),
                response: listed,
                ..Default::default()
            }))
        };
        let routes = [
            declared("/login", Some(Recording::Sensitive(Sensitive {}))),
            declared(
                "/users/{id}",
                redaction(vec![
                    entry(Listed::Protobuf(protobuf.clone())),
                    entry(Listed::Json(json.clone())),
                ]),
            ),
            declared("/orders", redaction(Vec::new())),
            declared("/graphql", None),
            ServiceRoute {
                endpoint: None,
                ..service_route("/unknown", &["GET"])
            },
        ];
        let endpoints = EndpointRoutes::new([("svc", &routes[..])]);
        let endpoint = |path: &str| endpoints.endpoint("svc", "GET", path).unwrap();
        let capture = |path: &str| endpoint(path).capture;

        let login = capture("/login");
        assert!(login.sensitive);
        assert!(login.request.is_none() && login.response.is_none());
        let users = capture("/users/1");
        assert!(!users.sensitive);
        // Validated paths; protobuf map values use field 2.
        let want = Rules::of(
            Some(vec![scrub::fields(&["secret"])]),
            Some(vec![ProtoPath {
                numbers: vec![3, 2, 1],
                leaves_out: false,
            }]),
        );
        assert_eq!(users.request.as_deref(), Some(&want));
        assert_eq!(users.response.as_deref(), Some(&want));
        // Nothing to redact: recorded as sent.
        assert!(capture("/orders").request.as_ref().unwrap().is_empty());
        // Unset recording: named, no bodies.
        let graphql = endpoint("/graphql");
        assert_eq!(graphql.name.as_deref(), Some("E"));
        assert_eq!(*graphql.capture, EndpointCapture::default());
        // Unknown: neither name nor bodies.
        let unknown = endpoint("/unknown");
        assert_eq!(unknown.name, None);
        assert_eq!(*unknown.capture, EndpointCapture::default());
    }

    #[test]
    fn invalid_scrub_paths_record_nothing() {
        let json = |q| RedactionRules {
            rules: Some(encore_runtimecfg::pb::redaction_rules::Rules::Json(
                JsonRules { paths: vec![q] },
            )),
        };
        assert!(Rules::listed(&[json(scrub::fields(&["a"]))]).is_some());
        assert_eq!(
            Rules::listed(&[json(scrub::Path {
                entries: vec![scrub::ScrubEntry { kind: None }]
            })]),
            None
        );
    }
}
