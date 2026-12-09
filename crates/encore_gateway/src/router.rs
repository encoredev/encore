//! The gateway's route table: which service serves a given method and path.
//!
//! This is what makes the gateway a gateway rather than a CORS-applying pass-
//! through. An inbound request names only its own path — `GET /users/123` —
//! and the table says that belongs to the `users` service. Nothing about the
//! request has to encode a target, which is the point: a public URL is the
//! app's, not a routing instruction.
//!
//! The table is **per gateway**, built only from the endpoints exposed on it.
//! That is what makes gateway exposure real: an endpoint exposed only on
//! `admin` simply has no route on `api`, so it 404s there.
//!
//! Matching is [`matchit`], the same crate the production gateway and the
//! parser's route-conflict check use, so path templates behave identically in
//! all three. Paths arrive already in `matchit`'s `{param}` form (see
//! `HttpPath::to_template`).
//!
//! A path is matched with its segments percent-decoded, as the services
//! behind the gateway read them ([`request_path::decoded`]); a gateway
//! [`request_path::check`]s a public request's path first, refusing one
//! whose segments services could split differently (ADR 0009).
//!
//! A route may rewrite: its `service_path` says where on the service a
//! request is sent, filled from the parameters its path binds (parser ADR
//! 0020). The values are copied as they are in the path, not decoded, and
//! the query string is kept.
//!
//! A template is not the only path its route serves. The table registers the
//! paths a service's own router conventionally accepts, so the gateway
//! turns away nothing the service would: a catch-all also matches its empty
//! remainder (`/files/` for `/files/{*rest}`), and any other template also
//! matches with a trailing slash (`/users/1/` for `/users/{id}`).

use crate::request_path;
pub use encore_runtimecfg::pb::gateway::Route;
use encore_runtimecfg::route_match::{PathMatch, RouteMatcher};
pub use encore_runtimecfg::route_match::{RouteId, RouteMiss, normalize};
pub use encore_telemetry::redaction::endpoint::{
    Endpoint, EndpointCapture, EndpointRoutes, FieldPath, FormRules, JsonRules, Path, ProtoPath,
    ProtobufRules, RedactionRules, Rules, SensitiveParams, ServiceRoute, scrub,
};

/// What a request is routed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Matched<'a> {
    /// The service serving it.
    pub service: &'a str,
    /// The template of the route it matched, as the route spells it.
    pub route: &'a str,
}

/// What a request is routed to, with what [`Matched`] leaves out: the route's
/// id, the values of its path parameters, and where on the service it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Routed<'a> {
    /// The service serving it.
    pub service: &'a str,
    /// The template of the route it matched, as the route spells it.
    pub route: &'a str,
    /// The route it matched.
    pub id: RouteId,
    /// Each path parameter, under the name its route gives it, with its value
    /// as it is in the path: not percent-decoded. A catch-all matched by its
    /// empty remainder (`/files/` for `/files/{*path}`) is the empty string.
    pub params: Vec<(&'a str, String)>,
    /// The path the service is sent, when its route rewrites it: the route's
    /// `service_path` filled from [`params`](Self::params), the values as
    /// they arrived. `None` to send the request at its own path.
    pub service_path: Option<String>,
}

impl<'a> Routed<'a> {
    /// What the request is routed to, as [`Router::matched`] says it.
    pub fn matched(&self) -> Matched<'a> {
        Matched {
            service: self.service,
            route: self.route,
        }
    }
}

/// A gateway's route table.
#[derive(Default)]
pub struct Router {
    matcher: RouteMatcher,
    routes: Vec<Route>,
}

impl Router {
    pub fn build(routes: &[Route]) -> (Self, Vec<String>) {
        let (matcher, conflicts) = RouteMatcher::build(routes.iter().map(|route| {
            (
                route.path.as_str(),
                route.methods.as_slice(),
                route.service.as_str(),
            )
        }));
        (
            Self {
                matcher,
                routes: routes.to_vec(),
            },
            conflicts,
        )
    }

    pub fn route(&self, method: &str, path: &str) -> Result<&str, RouteMiss> {
        self.matched(method, path).map(|matched| matched.service)
    }

    /// What serves `method` at `path`, the path as it is sent on: matched
    /// with its segments decoded.
    pub fn matched(&self, method: &str, path: &str) -> Result<Matched<'_>, RouteMiss> {
        let id = self.matcher.matched(method, &request_path::decoded(path))?;
        let route = &self.routes[id.0];
        Ok(Matched {
            service: &route.service,
            route: &route.path,
        })
    }

    pub fn resolve(&self, method: &str, path: &str) -> Result<Routed<'_>, RouteMiss> {
        self.matcher
            .resolve(method, &request_path::decoded(path))
            .map(|matched| self.routed(matched, path))
    }

    /// With gateway CORS disabled, let a service answer preflight at its path.
    pub fn resolve_options_too(&self, method: &str, path: &str) -> Result<Routed<'_>, RouteMiss> {
        match self.resolve(method, path) {
            Err(RouteMiss::MethodNotAllowed) if method.eq_ignore_ascii_case("OPTIONS") => self
                .matcher
                .first_at(&request_path::decoded(path))
                .map(|matched| self.routed(matched, path)),
            resolved => resolved,
        }
    }

    /// What `path` is routed to, `matched` in its decoded form.
    fn routed<'a>(&'a self, matched: PathMatch<'a>, path: &str) -> Routed<'a> {
        let route = &self.routes[matched.id.0];
        let params = match path.contains('%') {
            true => sent_params(&route.path, path, matched.params),
            false => matched.params,
        };
        Routed {
            service: &route.service,
            route: &route.path,
            id: matched.id,
            service_path: service_path(route, &params),
            params,
        }
    }

    pub fn len(&self) -> usize {
        self.matcher.len()
    }

    pub fn is_empty(&self) -> bool {
        self.matcher.is_empty()
    }
}

/// `params`, matched in `path` decoded, with their values as they are in
/// `path`: decoding moves no segment, so each parameter's segments are where
/// `template` has it.
fn sent_params<'a>(
    template: &str,
    path: &str,
    params: Vec<(&'a str, String)>,
) -> Vec<(&'a str, String)> {
    let segs: Vec<&str> = path.split('/').collect();
    let mut params = params.into_iter();
    let mut sent = Vec::with_capacity(params.len());
    for (i, seg) in template.split('/').enumerate() {
        let value = if seg.starts_with("{*") && seg.ends_with('}') {
            segs.get(i..).map(|rest| rest.join("/"))
        } else if seg.starts_with('{') && !seg.starts_with("{{") && seg.ends_with('}') {
            segs.get(i).map(|seg| seg.to_string())
        } else {
            continue;
        };
        let Some((name, _)) = params.next() else {
            break;
        };
        sent.push((name, value.unwrap_or_default()));
    }
    sent
}

/// Fill a service-path rewrite with the original parameter values.
fn service_path(route: &Route, params: &[(&str, String)]) -> Option<String> {
    let template = route.service_path.as_str();
    if template.is_empty() || template == route.path {
        return None;
    }
    let mut out = String::with_capacity(template.len());
    for (i, seg) in template.split('/').enumerate() {
        if i > 0 {
            out.push('/');
        }
        match seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            Some(inner) => {
                let name = inner.strip_prefix('*').unwrap_or(inner);
                // The parser checks that a route's `service_path` uses
                // only the parameters its path binds.
                let value = params.iter().find(|(k, _)| *k == name).map(|(_, v)| v);
                out.push_str(value.map_or("", String::as_str));
            }
            None => out.push_str(seg),
        }
    }
    if out.is_empty() {
        out.push('/');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_runtimecfg::route_match::variant;

    fn route(path: &str, methods: &[&str], service: &str) -> Route {
        Route {
            path: path.to_string(),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            service: service.to_string(),
            service_path: String::new(),
        }
    }

    #[test]
    fn routes_by_method_and_path() {
        let (r, dups) = Router::build(&[
            route("/users/{id}", &["GET"], "users"),
            route("/orders", &["POST"], "orders"),
        ]);
        assert!(dups.is_empty());

        assert_eq!(r.route("GET", "/users/42"), Ok("users"));
        assert_eq!(r.route("POST", "/orders"), Ok("orders"));
    }

    #[test]
    fn an_unknown_path_is_a_404_and_a_wrong_method_a_405() {
        let (r, _) = Router::build(&[route("/users/{id}", &["GET"], "users")]);

        assert_eq!(r.route("GET", "/nope"), Err(RouteMiss::UnknownPath));
        assert_eq!(RouteMiss::UnknownPath.status(), 404);

        // The URL is right, the verb is not — worth telling apart.
        assert_eq!(
            r.route("DELETE", "/users/42"),
            Err(RouteMiss::MethodNotAllowed)
        );
        assert_eq!(RouteMiss::MethodNotAllowed.status(), 405);
    }

    /// With the gateway's CORS off, a preflight goes to the service serving
    /// its path, whatever methods the path's routes declare: the first of
    /// them, by its place in the table's routes. An unknown path is still
    /// one, and a route declaring OPTIONS still answers it.
    #[test]
    fn options_goes_to_the_first_route_at_its_path_when_asked() {
        let (r, _) = Router::build(&[
            route("/things/{id}", &["POST"], "writer"),
            route("/things/{id}", &["GET"], "reader"),
            route("/own", &["OPTIONS"], "own"),
            route("/own", &["GET"], "other"),
        ]);
        assert_eq!(
            r.resolve("OPTIONS", "/things/1").map(|r| r.service),
            Err(RouteMiss::MethodNotAllowed)
        );
        let routed = r.resolve_options_too("OPTIONS", "/things/1").unwrap();
        assert_eq!(
            (routed.service, routed.route, routed.id),
            ("writer", "/things/{id}", RouteId(0))
        );
        assert_eq!(routed.params, [("id", "1".to_string())]);
        // A trailing slash, as the service accepts it.
        assert_eq!(
            r.resolve_options_too("OPTIONS", "/things/1/")
                .map(|r| r.service),
            Ok("writer")
        );
        assert_eq!(
            r.resolve_options_too("OPTIONS", "/own").map(|r| r.service),
            Ok("own")
        );
        assert_eq!(
            r.resolve_options_too("OPTIONS", "/nope").map(|r| r.service),
            Err(RouteMiss::UnknownPath)
        );
        // Only OPTIONS.
        assert_eq!(
            r.resolve_options_too("DELETE", "/things/1")
                .map(|r| r.service),
            Err(RouteMiss::MethodNotAllowed)
        );
    }

    /// A route that rewrites sends the request to its `service_path`, filled
    /// from the parameters its own path binds, as they arrived; one whose
    /// `service_path` is empty, or its own path, sends it where it came.
    #[test]
    fn a_rewriting_route_fills_its_service_path_from_the_params() {
        let rewrite = |path: &str, service_path: &str| Route {
            service_path: service_path.to_string(),
            ..route(path, &[], "blog")
        };
        let (r, conflicts) = Router::build(&[
            rewrite("/api/blogpost/{id}/comments", "/blogpost/comment/{id}"),
            rewrite("/files/{*rest}", "/v1/storage/{*rest}"),
            rewrite("/orgs/{org}/users/{id}", "/users/{id}"),
            rewrite("/same/{id}", "/same/{id}"),
            route("/plain/{id}", &[], "blog"),
        ]);
        assert!(conflicts.is_empty(), "{conflicts:?}");
        let sent = |path: &str| r.resolve("GET", path).unwrap().service_path;

        // A single parameter, its value as it is in the path (not decoded).
        assert_eq!(
            sent("/api/blogpost/a%20b%3A/comments").as_deref(),
            Some("/blogpost/comment/a%20b%3A")
        );
        assert_eq!(
            sent("/api/blogpost/%61%3a/comments").as_deref(),
            Some("/blogpost/comment/%61%3a")
        );
        // An encoded slash never reaches it: a gateway refuses the path.
        assert!(request_path::check("/api/blogpost/a%2Fb/comments").is_err());
        // Every method a route with none listed answers is rewritten alike.
        assert_eq!(
            r.resolve("DELETE", "/api/blogpost/7/comments")
                .unwrap()
                .service_path
                .as_deref(),
            Some("/blogpost/comment/7")
        );
        // A catch-all, its remainder slashes and all, and its empty one.
        assert_eq!(
            sent("/files/a/b/c.txt").as_deref(),
            Some("/v1/storage/a/b/c.txt")
        );
        assert_eq!(
            sent("/files/a%20b/%C3%A9.txt").as_deref(),
            Some("/v1/storage/a%20b/%C3%A9.txt")
        );
        assert_eq!(sent("/files/").as_deref(), Some("/v1/storage/"));
        // A parameter the service path leaves out is dropped.
        assert_eq!(sent("/orgs/acme/users/42").as_deref(), Some("/users/42"));
        let routed = r.resolve("GET", "/orgs/acme/users/42").unwrap();
        assert_eq!(
            routed.params,
            [("org", "acme".to_string()), ("id", "42".to_string())]
        );
        // None to rewrite: a service path equal to the path, or empty.
        assert_eq!(sent("/same/1"), None);
        assert_eq!(sent("/plain/1"), None);
    }

    /// A path is routed with its segments decoded, as its service routes
    /// it: a literal segment is matched however it is encoded, and its
    /// parameters are as they are in the path.
    #[test]
    fn routes_on_the_path_decoded() {
        let (r, dups) = Router::build(&[
            route("/v1/items:batchGet", &["POST"], "items"),
            route("/v1/{name}", &["POST"], "names"),
            route("/caf\u{e9}/{id}", &["GET"], "cafe"),
        ]);
        assert!(dups.is_empty(), "{dups:?}");
        assert_eq!(r.route("POST", "/v1/items%3AbatchGet"), Ok("items"));
        assert_eq!(r.route("POST", "/v1/items%3abatchGet/"), Ok("items"));
        let routed = r.resolve("POST", "/v1/a%3Ab").unwrap();
        assert_eq!(routed.service, "names");
        assert_eq!(routed.params, [("name", "a%3Ab".to_string())]);
        let routed = r.resolve("GET", "/caf%C3%A9/x%20y/").unwrap();
        assert_eq!(routed.service, "cafe");
        assert_eq!(routed.params, [("id", "x%20y".to_string())]);
    }

    /// Exposing `/items/{id}` exposes no route beneath it on its service:
    /// the one segment `1%2Finternal` is two to a service that decodes the
    /// whole path, so a gateway refuses it rather than routing it.
    #[test]
    fn an_encoded_slash_reaches_no_route_beneath_a_parameter() {
        let (r, _) = Router::build(&[route("/items/{id}", &["GET"], "py")]);
        for path in ["/items/1%2Finternal", "/items/1%2finternal/"] {
            assert!(request_path::check(path).is_err(), "{path}");
        }
        assert_eq!(
            r.route("GET", "/items/1/internal"),
            Err(RouteMiss::UnknownPath)
        );
        // An encoded `%` is one: `%252F` is the text `%2F`, to every service.
        let path = "/items/1%252Finternal";
        assert_eq!(request_path::check(path), Ok(()));
        let routed = r.resolve("GET", path).unwrap();
        assert_eq!(routed.params, [("id", "1%252Finternal".to_string())]);
    }

    #[test]
    fn methods_on_one_path_may_come_from_different_services() {
        let (r, dups) = Router::build(&[
            route("/things", &["GET"], "reader"),
            route("/things", &["POST"], "writer"),
        ]);
        assert!(dups.is_empty(), "{dups:?}");
        assert_eq!(r.route("GET", "/things"), Ok("reader"));
        assert_eq!(r.route("POST", "/things"), Ok("writer"));
    }

    #[test]
    fn a_duplicate_method_keeps_the_first_and_is_reported() {
        // The parser diagnoses route conflicts; the gateway must still start,
        // so it reports rather than refusing.
        let (r, dups) = Router::build(&[
            route("/things", &["GET"], "first"),
            route("/things", &["GET"], "second"),
        ]);
        assert_eq!(r.route("GET", "/things"), Ok("first"));
        assert_eq!(dups.len(), 1);
        assert!(
            dups[0].contains("first") && dups[0].contains("second"),
            "{dups:?}"
        );
    }

    #[test]
    fn parameter_names_do_not_split_a_path() {
        let (r, dups) = Router::build(&[
            route("/users/{id}", &["GET"], "users"),
            route("/users/{userId}", &["DELETE"], "admin"),
            route("/users/{uid}/posts/{post}", &["GET"], "posts"),
        ]);
        assert!(dups.is_empty(), "{dups:?}");
        assert_eq!(r.route("GET", "/users/1"), Ok("users"));
        assert_eq!(r.route("DELETE", "/users/1"), Ok("admin"));
        assert_eq!(r.route("GET", "/users/1/posts/2"), Ok("posts"));
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn a_match_names_the_route_template_as_its_route_spells_it() {
        let (r, _) = Router::build(&[
            route("/users/{id}", &["GET"], "users"),
            route("/users/{userId}", &["DELETE"], "admin"),
            route("/files/{*path}", &["GET"], "files"),
        ]);
        let matched = |method, path| r.matched(method, path).map(|m| (m.service, m.route));
        assert_eq!(matched("GET", "/users/1"), Ok(("users", "/users/{id}")));
        assert_eq!(
            matched("DELETE", "/users/1"),
            Ok(("admin", "/users/{userId}"))
        );
        // A variant names its template.
        assert_eq!(matched("GET", "/users/1/"), Ok(("users", "/users/{id}")));
        assert_eq!(matched("GET", "/files/"), Ok(("files", "/files/{*path}")));
        assert_eq!(matched("GET", "/nope"), Err(RouteMiss::UnknownPath));
    }

    #[test]
    fn the_same_method_under_another_parameter_name_is_a_clash() {
        let (r, dups) = Router::build(&[
            route("/users/{id}", &["GET"], "first"),
            route("/users/{userId}", &["GET"], "second"),
        ]);
        assert_eq!(r.route("GET", "/users/1"), Ok("first"));
        assert_eq!(dups.len(), 1, "{dups:?}");
        assert!(dups[0].contains("/users/{userId}"), "{dups:?}");
    }

    #[test]
    fn a_route_without_methods_answers_every_method() {
        let (r, dups) = Router::build(&[route("/graphql", &[], "gql")]);
        assert!(dups.is_empty(), "{dups:?}");
        assert_eq!(r.route("GET", "/graphql"), Ok("gql"));
        assert_eq!(r.route("PATCH", "/graphql"), Ok("gql"));
    }

    #[test]
    fn a_route_without_methods_shares_its_path_with_no_other() {
        for routes in [
            [route("/x", &[], "any"), route("/x", &["GET"], "get")],
            [route("/x", &["GET"], "get"), route("/x", &[], "any")],
        ] {
            let (_, dups) = Router::build(&routes);
            assert_eq!(dups.len(), 1, "{routes:?}: {dups:?}");
        }
    }

    #[test]
    fn method_matching_is_case_insensitive() {
        let (r, _) = Router::build(&[route("/x", &["get"], "svc")]);
        assert_eq!(r.route("GET", "/x"), Ok("svc"));
        assert_eq!(r.route("get", "/x"), Ok("svc"));
    }

    #[test]
    fn grpc_paths_route_exactly() {
        let (r, _) = Router::build(&[route("/greet.Greeter/SayHello", &["POST"], "greeter")]);
        assert_eq!(r.route("POST", "/greet.Greeter/SayHello"), Ok("greeter"));
        assert_eq!(
            r.route("POST", "/greet.Greeter/Other"),
            Err(RouteMiss::UnknownPath)
        );
    }

    #[test]
    fn an_empty_table_routes_nothing() {
        let (r, _) = Router::build(&[]);
        assert_eq!(r.route("GET", "/anything"), Err(RouteMiss::UnknownPath));
    }

    #[test]
    fn a_trailing_slash_reaches_the_same_route() {
        let (r, dups) = Router::build(&[
            route("/users/{id}", &["GET"], "users"),
            route("/orders", &["POST"], "orders"),
        ]);
        assert!(dups.is_empty(), "{dups:?}");
        assert_eq!(r.route("GET", "/users/1/"), Ok("users"));
        assert_eq!(r.route("POST", "/orders/"), Ok("orders"));
        assert_eq!(
            r.route("POST", "/users/1/"),
            Err(RouteMiss::MethodNotAllowed)
        );
        // Variants are not templates of their own.
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn a_catch_all_also_matches_its_empty_remainder() {
        let (r, dups) = Router::build(&[route("/files/{*rest}", &["GET"], "files")]);
        assert!(dups.is_empty(), "{dups:?}");
        assert_eq!(r.route("GET", "/files/"), Ok("files"));
        assert_eq!(r.route("GET", "/files/a/b"), Ok("files"));
        assert_eq!(r.route("GET", "/files"), Err(RouteMiss::UnknownPath));
    }

    #[test]
    fn a_passthrough_serves_its_mount_point_with_and_without_a_slash() {
        let (r, dups) = Router::build(&[
            route("/llm", &["POST"], "proxy"),
            route("/llm/{*rest}", &["POST"], "proxy"),
        ]);
        assert!(dups.is_empty(), "{dups:?}");
        for path in ["/llm", "/llm/", "/llm/v1/chat"] {
            assert_eq!(r.route("POST", path), Ok("proxy"), "{path}");
        }
    }

    #[test]
    fn a_template_wins_over_another_templates_variant() {
        let (r, dups) = Router::build(&[
            route("/files/", &["GET"], "listing"),
            route("/files/{*rest}", &["GET", "POST"], "files"),
            route("/docs", &["GET"], "docs"),
            route("/docs/", &["GET"], "index"),
        ]);
        assert!(dups.is_empty(), "{dups:?}");
        assert_eq!(r.route("GET", "/files/"), Ok("listing"));
        // The variant still serves the methods the template does not.
        assert_eq!(r.route("POST", "/files/"), Ok("files"));
        assert_eq!(r.route("GET", "/docs/"), Ok("index"));
    }

    #[test]
    fn a_catch_alls_remainder_goes_before_a_trailing_slash() {
        let (r, dups) = Router::build(&[
            route("/files", &["GET"], "file"),
            route("/files/{*rest}", &["GET"], "files"),
        ]);
        assert!(dups.is_empty(), "{dups:?}");
        assert_eq!(r.route("GET", "/files"), Ok("file"));
        assert_eq!(r.route("GET", "/files/"), Ok("files"));
    }

    #[test]
    fn a_resolved_route_has_its_id_and_its_parameters_under_its_own_names() {
        let routes = [
            route("/users/{id}", &["GET"], "users"),
            route("/users/{userId}", &["DELETE"], "admin"),
            route("/users/{uid}/files/{*path}", &["GET"], "files"),
            route("/health", &[], "health"),
        ];
        let (r, dups) = Router::build(&routes);
        assert!(dups.is_empty(), "{dups:?}");
        let resolved = |method, path| r.resolve(method, path).map(|m| (m.id.0, m.route, m.params));
        assert_eq!(
            resolved("GET", "/users/42"),
            Ok((0, "/users/{id}", vec![("id", "42".to_string())]))
        );
        assert_eq!(
            resolved("DELETE", "/users/42/"),
            Ok((1, "/users/{userId}", vec![("userId", "42".to_string())]))
        );
        assert_eq!(
            resolved("GET", "/users/7/files/a/b"),
            Ok((
                2,
                "/users/{uid}/files/{*path}",
                vec![("uid", "7".to_string()), ("path", "a/b".to_string())]
            ))
        );
        // A catch-all's empty remainder.
        assert_eq!(
            resolved("GET", "/users/7/files/"),
            Ok((
                2,
                "/users/{uid}/files/{*path}",
                vec![("uid", "7".to_string()), ("path", String::new())]
            ))
        );
        assert_eq!(resolved("PUT", "/health"), Ok((3, "/health", vec![])));
        assert_eq!(
            resolved("POST", "/users/1"),
            Err(RouteMiss::MethodNotAllowed)
        );
        let resolved = r.resolve("GET", "/users/42").unwrap();
        assert_eq!(resolved.matched(), r.matched("GET", "/users/42").unwrap());
    }

    #[test]
    fn gateway_and_telemetry_match_the_same_catch_all() {
        let (r, dups) = Router::build(&[route("/{*rest}", &[], "web")]);
        assert!(dups.is_empty(), "{dups:?}");
        let service_routes = [ServiceRoute {
            path: "/{*rest}".into(),
            ..Default::default()
        }];
        let endpoints = EndpointRoutes::new([("web", service_routes.as_slice())]);
        for path in ["/", "/greetings"] {
            let gateway = r.matched("GET", path).unwrap();
            assert_eq!(
                endpoints.route("web", "GET", path).as_deref(),
                Some(gateway.route)
            );
        }
    }

    /// The route tables and the path sets expected for them.
    const PATH_SET_CASES: &[(&[&str], &[&str])] = include!("router/path_set_cases.rs");

    /// An Encore path (`/users/:id`, `/files/*rest`) as the route the parser
    /// records for it.
    fn encore_route(path: &str) -> Route {
        let segments: Vec<String> = path
            .trim_start_matches('/')
            .split('/')
            .map(|seg| match seg.as_bytes().first() {
                Some(b':') => format!("{{{}}}", &seg[1..]),
                Some(b'*') => format!("{{*{}}}", &seg[1..]),
                _ => seg.to_string(),
            })
            .collect();
        route(&format!("/{}", segments.join("/")), &["GET"], path)
    }

    /// The paths a table registers for `routes`: their templates and the
    /// variants of each.
    fn registered(routes: &[Route]) -> Vec<String> {
        let mut paths: Vec<String> = routes
            .iter()
            .map(|r| normalize(&r.path))
            .flat_map(|template| {
                let variant = variant(&template);
                std::iter::once(template).chain(variant)
            })
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    #[test]
    fn registers_the_path_set_a_service_registers() {
        for (endpoints, paths) in PATH_SET_CASES {
            let routes: Vec<Route> = endpoints.iter().map(|p| encore_route(p)).collect();
            assert_eq!(registered(&routes), *paths, "{endpoints:?}");

            // And the router holds every one of them.
            let (r, dups) = Router::build(&routes);
            assert!(dups.is_empty(), "{endpoints:?}: {dups:?}");
            for path in paths.iter() {
                let request = path.replace("{*rest}", "a/b");
                let request = (0..4).fold(request, |p, i| p.replace(&format!("{{p{i}}}"), "x"));
                assert!(r.route("GET", &request).is_ok(), "{endpoints:?}: {path}");
            }
        }
    }
}
