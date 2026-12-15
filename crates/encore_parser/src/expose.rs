//! Expose rules (parser ADR 0020): the routes a gateway takes requests on,
//! and where on a service each sends them.
//!
//! A rule is declared in a service's `api.expose`, naming its gateway, or in
//! a gateway's own `expose`, naming its service. It takes one of three forms:
//!
//! - `{ "path": "/users/{id}" }`: requests matching the template go to the
//!   service at the same path;
//! - `{ "src": "/api/{*rest}", "dst": "/{*rest}" }`: requests matching `src`
//!   go to the service at `dst`, built from the parameters `src` binds;
//! - `{ "grpc": ["shop.v1.ProductService"] }`: every method of a gRPC
//!   service, or a single method, each at its own path.
//!
//! Templates are `matchit`'s, the router the gateway and every conflict check
//! use: literal segments, `{name}` for one segment, and a final `{*name}` for
//! the rest of the path. Every method is routed; which ones a path answers is
//! the service's to say.
//!
//! This module parses rules and holds what is known about a template alone.
//! Resolving the rules against the app's services and gateways is
//! [`crate::queries::gateway_routes`]'s.

use std::cell::OnceCell;

use serde_json::Value;

use crate::ir::ExposeRoute;

/// Parses one expose rule: `value`, an object naming its counterpart under
/// `target` (`"gateway"` in a service's `api.expose`, `"service"` in a
/// gateway's `expose`) and taking one of the three route forms. Returns the
/// counterpart's name and the route.
pub(crate) fn parse_rule(value: Value, target: &str) -> Result<(String, ExposeRoute), String> {
    let Value::Object(mut obj) = value else {
        return Err(format!(
            "an expose rule must be an object, e.g. {{ \"{target}\": \"api\", \"path\": \"/users/{{id}}\" }}"
        ));
    };
    let name = match obj.remove(target) {
        Some(Value::String(name)) if !name.is_empty() => name,
        Some(Value::String(_)) => return Err(format!("an expose rule's \"{target}\" is empty")),
        Some(_) => return Err(format!("an expose rule's \"{target}\" must be a string")),
        None => {
            return Err(format!(
                "an expose rule must name its \"{target}\"{}",
                match target {
                    "gateway" => ": there is no default gateway",
                    _ => "",
                }
            ));
        }
    };
    let string = |obj: &mut serde_json::Map<String, Value>, key: &str| match obj.remove(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("an expose rule's \"{key}\" must be a string")),
    };
    let path = string(&mut obj, "path")?;
    let src = string(&mut obj, "src")?;
    let dst = string(&mut obj, "dst")?;
    let grpc = match obj.remove("grpc") {
        None => None,
        Some(Value::Array(items)) => Some(
            items
                .into_iter()
                .map(|item| match item {
                    Value::String(s) => Ok(s),
                    _ => Err("an expose rule's \"grpc\" must list names, as strings".to_string()),
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => {
            return Err(
                "an expose rule's \"grpc\" must be a list of fully-qualified gRPC services or methods, e.g. [\"shop.v1.ProductService\"]"
                    .to_string(),
            )
        }
    };
    if let Some(key) = obj.keys().next() {
        let hint = match key.as_str() {
            "methods" => ": every method of an exposed path is routed",
            "source" | "destination" => ": an expose rule takes \"src\" and \"dst\"",
            _ => "",
        };
        return Err(format!(
            "unknown expose rule key \"{key}\" (expected \"{target}\" and one of \"path\", \"src\" with \"dst\", or \"grpc\"){hint}"
        ));
    }
    let route = match (path, src, dst, grpc) {
        (Some(path), None, None, None) => {
            check_template(&path, "path")?;
            ExposeRoute::Path(path)
        }
        (None, Some(src), Some(dst), None) => {
            let from = check_template(&src, "src")?;
            let to = check_template(&dst, "dst")?;
            if normalize(&src) == normalize(&dst) {
                return Err(format!(
                    "an expose rule's \"src\" and \"dst\" are the same route: write it as {{ \"path\": {src:?} }}"
                ));
            }
            check_rewrite(&from, &to, &dst)?;
            ExposeRoute::Rewrite { src, dst }
        }
        (None, None, None, Some(names)) => {
            if names.is_empty() {
                return Err(
                    "expose rule \"grpc\" list must not be empty: specify the gRPC services or methods to expose"
                        .to_string(),
                );
            }
            let mut seen = std::collections::HashSet::new();
            for name in &names {
                if !is_proto_fqn(name) {
                    return Err(format!(
                        "an expose rule's \"grpc\" names fully-qualified gRPC services (\"shop.v1.ProductService\") or methods (\"shop.v1.ProductService.List\"), got {name:?}"
                    ));
                }
                if !seen.insert(name) {
                    return Err(format!("an expose rule's \"grpc\" lists {name:?} twice"));
                }
            }
            ExposeRoute::Grpc(names)
        }
        (None, Some(_), None, None) => {
            return Err("an expose rule with \"src\" must also specify \"dst\" (the target path on the service)".to_string())
        }
        (None, None, Some(_), None) => {
            return Err("an expose rule with \"dst\" must also specify \"src\" (the incoming path on the gateway)".to_string())
        }
        (None, None, None, None) => {
            return Err(
                "an expose rule must specify \"path\", \"src\" and \"dst\", or \"grpc\""
                    .to_string(),
            )
        }
        _ => {
            return Err(
                "an expose rule takes only one of \"path\", \"src\" with \"dst\", or \"grpc\""
                    .to_string(),
            )
        }
    };
    Ok((name, route))
}

/// Parses a list of expose rules at `what` (`"api"."expose"`), each naming
/// its counterpart under `target`.
pub(crate) fn parse_rules(
    value: Value,
    what: &str,
    target: &str,
) -> Result<Vec<(String, ExposeRoute)>, String> {
    let Value::Array(items) = value else {
        return Err(format!(
            "{what} must be a list of expose rules, e.g. [{{ \"{target}\": \"api\", \"path\": \"/users/{{id}}\" }}]"
        ));
    };
    items
        .into_iter()
        .enumerate()
        .map(|(i, item)| parse_rule(item, target).map_err(|e| format!("{what}[{i}]: {e}")))
        .collect()
}

/// One parameter of a template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Param {
    pub name: String,
    /// Whether it is the final `{*name}`, which takes the rest of the path.
    pub catch_all: bool,
}

/// Checks that `template` is a route template a gateway can hold, returning
/// its parameters in order. `key` names the field, for the message.
pub(crate) fn check_template(template: &str, key: &str) -> Result<Vec<Param>, String> {
    let err = |why: String| Err(format!("an expose rule's \"{key}\" {template:?} {why}"));
    if !template.starts_with('/') {
        return err("must start with \"/\"".to_string());
    }
    if template == "/__encore" || template.starts_with("/__encore/") {
        return err("is under /__encore, which is Encore's".to_string());
    }
    let params = template_params(template).or_else(err)?;
    // Whatever else `matchit` refuses is refused here too.
    if let Err(e) = matchit::Router::<()>::new().insert(normalize(template), ()) {
        return err(format!("is not a valid gateway route template: {e}"));
    }
    Ok(params)
}

/// The parameters of `template`, a `/`-rooted `matchit` template, in order,
/// or why it is none: whole-segment `{name}`s and a final `{*name}`, each
/// bound once. What `matchit` refuses besides is the caller's to check.
/// Shared with the `encore.frontend.json` parser, whose redirects and
/// rewrites match such templates.
pub(crate) fn template_params(template: &str) -> Result<Vec<Param>, String> {
    let err = |why: String| Err(why);
    let path = template.strip_prefix('/').unwrap_or(template);
    let segments: Vec<&str> = path.split('/').collect();
    let mut params: Vec<Param> = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        if seg.contains("..") && seg.trim_matches('.').is_empty() {
            return err("must not contain a \"..\" segment".to_string());
        }
        if !seg.contains('{') && !seg.contains('}') {
            if seg.is_empty() && i + 1 < segments.len() {
                return err("has an empty segment (\"//\")".to_string());
            }
            continue;
        }
        let Some(inner) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            return err(format!(
                "has a parameter that is not a whole segment ({seg:?}): a parameter is a segment of its own, \"{{name}}\", or a final \"{{*name}}\""
            ));
        };
        let (name, catch_all) = match inner.strip_prefix('*') {
            Some(name) => (name, true),
            None => (inner, false),
        };
        if name.is_empty() || name.contains(['{', '}', '*', '/']) {
            return err(format!("has a parameter with an invalid name ({seg:?})"));
        }
        if catch_all && i + 1 != segments.len() {
            return err(format!(
                "has a catch-all ({seg:?}) that is not its last segment"
            ));
        }
        if params.iter().any(|p| p.name == name) {
            return err(format!("binds the parameter {name:?} twice"));
        }
        params.push(Param {
            name: name.to_string(),
            catch_all,
        });
    }
    Ok(params)
}

/// That `dst` uses only the parameters `src` binds, a catch-all of `src`
/// filling only a catch-all: a catch-all's value can hold `/`, which a
/// single segment can't.
fn check_rewrite(src: &[Param], dst: &[Param], dst_template: &str) -> Result<(), String> {
    for param in dst {
        match src.iter().find(|p| p.name == param.name) {
            None => {
                return Err(format!(
                    "an expose rule's \"dst\" {dst_template:?} uses the parameter {:?}, which its \"src\" doesn't bind",
                    param.name
                ));
            }
            Some(bound) if bound.catch_all && !param.catch_all => {
                return Err(format!(
                    "an expose rule's \"dst\" {dst_template:?} puts the catch-all {:?} of its \"src\" in a single segment: a catch-all's value can hold \"/\", so it can only fill a catch-all, \"{{*{}}}\"",
                    param.name, param.name
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// A gRPC method a service serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrpcMethod {
    /// Its fully-qualified name, `shop.v1.ProductService.List`.
    pub name: String,
    /// Its path, `/shop.v1.ProductService/List`.
    pub path: String,
}

/// Why a `grpc` rule's name resolves to no method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrpcMiss {
    /// It names no service and no method the service serves.
    Unknown,
    /// It names a method of a service it serves, which has no such method.
    NoMethod { service: String },
}

/// The paths of the methods `name` names among `methods`: every method of a
/// service, or a single method.
pub(crate) fn grpc_paths(methods: &[GrpcMethod], name: &str) -> Result<Vec<String>, GrpcMiss> {
    let of_service: Vec<String> = methods
        .iter()
        .filter(|m| {
            m.name
                .strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('.') && !rest[1..].contains('.'))
        })
        .map(|m| m.path.clone())
        .collect();
    if !of_service.is_empty() {
        return Ok(of_service);
    }
    if let Some(m) = methods.iter().find(|m| m.name == name) {
        return Ok(vec![m.path.clone()]);
    }
    match name.rsplit_once('.') {
        Some((service, _)) if methods.iter().any(|m| grpc_service(&m.name) == service) => {
            Err(GrpcMiss::NoMethod {
                service: service.to_string(),
            })
        }
        _ => Err(GrpcMiss::Unknown),
    }
}

/// The service of a method's fully-qualified name.
pub(crate) fn grpc_service(method: &str) -> &str {
    method
        .rsplit_once('.')
        .map_or(method, |(service, _)| service)
}

/// A protobuf fully-qualified name: dot-separated identifiers.
fn is_proto_fqn(s: &str) -> bool {
    !s.is_empty()
        && s.split('.').all(|part| {
            let mut chars = part.chars();
            matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

/// `template` with its parameters named by position, as the conflict checks
/// and the gateway's router register it ([`crate::ir::normalize_template`]).
pub(crate) fn normalize(template: &str) -> String {
    crate::ir::normalize_template(template)
}

/// A route compared with many others in one pass. Compile its matcher at
/// most once, and only if we need to match in this direction.
pub(crate) struct Template {
    path: String,
    router: OnceCell<Option<matchit::Router<()>>>,
}

impl Template {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            router: OnceCell::new(),
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// Whether some request matches both templates. Read each as a path,
    /// its parameters as text, and match it against the other.
    pub fn overlaps(&self, other: &Self) -> bool {
        self.covers(other) || other.covers(self)
    }

    /// Whether the other template, read as a path, matches this one.
    pub fn covers(&self, other: &Self) -> bool {
        let router = self.router.get_or_init(|| {
            let mut router = matchit::Router::new();
            let normalized = normalize(&self.path);
            router.insert(normalized.clone(), ()).ok()?;
            // A catch-all takes its empty remainder too.
            if let Some(prefix) = normalized.strip_suffix("{*rest}") {
                let _ = router.insert(prefix.to_string(), ());
            }
            Some(router)
        });
        router.as_ref().is_some_and(|r| r.at(&other.path).is_ok())
    }
}

/// Whether some method is in both lists, an empty one being every method.
pub(crate) fn methods_meet(a: &[impl AsRef<str>], b: &[impl AsRef<str>]) -> bool {
    a.is_empty()
        || b.is_empty()
        || a.iter().any(|m| {
            b.iter()
                .any(|n| m.as_ref().eq_ignore_ascii_case(n.as_ref()))
        })
}

/// Whether every request `inner` takes, `outer` takes too, compared segment
/// by segment: a parameter takes any one segment, a catch-all any rest of
/// the path. Unlike [`Template::covers`], which reads `inner` as a path, a catch-all
/// in `inner` is the rest of the path, not one segment.
pub(crate) fn includes(outer: &str, inner: &str) -> bool {
    let catch_all = |s: &str| s.starts_with("{*") && s.ends_with('}');
    let param = |s: &str| s.starts_with('{') && s.ends_with('}');
    let outer: Vec<&str> = outer.split('/').collect();
    let inner: Vec<&str> = inner.split('/').collect();
    for (i, o) in outer.iter().enumerate() {
        if catch_all(o) {
            return inner.len() > i;
        }
        match inner.get(i) {
            Some(n) if !catch_all(n) && (param(o) || o == n) => {}
            _ => return false,
        }
    }
    inner.len() == outer.len()
}

/// Where a service's route `endpoint` (a template) is reached through a
/// rewrite of `src` to `dst`: `endpoint` read as a path, matched against
/// `dst`, and the values that binds put into `src`. `None` when `dst`
/// doesn't take it, or when `src` binds a parameter `dst` doesn't use,
/// which leaves the endpoint's public path undecided.
pub(crate) fn reverse(src: &str, dst: &str, endpoint: &str) -> Option<String> {
    let mut router = matchit::Router::new();
    router.insert(dst.to_string(), ()).ok()?;
    let mut empty_rest = None;
    if let Some(prefix) = dst.strip_suffix('}').and_then(|_| {
        let i = dst.rfind("/{*")?;
        Some(&dst[..=i])
    }) {
        let name = dst[prefix.len() + 2..dst.len() - 1].to_string();
        if router.insert(prefix.to_string(), ()).is_ok() {
            empty_rest = Some((prefix.to_string(), name));
        }
    }
    let matched = router.at(endpoint).ok()?;
    let mut values: Vec<(String, String)> = matched
        .params
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    if let Some((prefix, name)) = &empty_rest
        && endpoint == prefix
    {
        values.push((name.clone(), String::new()));
    }
    fill(src, &values)
}

/// `template` with each parameter replaced by its value in `values`. `None`
/// when one has no value.
pub(crate) fn fill(template: &str, values: &[(String, String)]) -> Option<String> {
    let mut out = Vec::new();
    for seg in template.split('/') {
        match seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            Some(inner) => {
                let name = inner.strip_prefix('*').unwrap_or(inner);
                let (_, value) = values.iter().find(|(k, _)| k == name)?;
                out.push(value.clone());
            }
            None => out.push(seg.to_string()),
        }
    }
    let path = out.join("/");
    // An empty catch-all leaves a trailing slash, as the path it took had.
    Some(if path.is_empty() {
        "/".to_string()
    } else {
        path
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(v: Value) -> Result<ExposeRoute, String> {
        parse_rule(v, "gateway").map(|(_, r)| r)
    }

    #[test]
    fn parses_the_three_forms() {
        assert_eq!(
            rule(json!({ "gateway": "api", "path": "/users/{id}" })).unwrap(),
            ExposeRoute::Path("/users/{id}".into())
        );
        assert_eq!(
            rule(json!({ "gateway": "api", "src": "/api/{*rest}", "dst": "/{*rest}" })).unwrap(),
            ExposeRoute::Rewrite {
                src: "/api/{*rest}".into(),
                dst: "/{*rest}".into()
            }
        );
        assert_eq!(
            rule(json!({ "gateway": "api", "grpc": ["shop.v1.ProductService"] })).unwrap(),
            ExposeRoute::Grpc(vec!["shop.v1.ProductService".into()])
        );
    }

    #[test]
    fn a_rule_names_its_gateway() {
        let err = rule(json!({ "path": "/x" })).unwrap_err();
        assert!(err.contains("must name its \"gateway\""), "{err}");
        assert!(err.contains("no default gateway"), "{err}");
        let err = parse_rule(json!({ "path": "/x" }), "service").unwrap_err();
        assert!(err.contains("must name its \"service\""), "{err}");
    }

    #[test]
    fn refuses_mixed_and_partial_forms() {
        for (v, want) in [
            (
                json!({ "gateway": "api", "path": "/a", "src": "/b", "dst": "/c" }),
                "only one of",
            ),
            (
                json!({ "gateway": "api", "src": "/b" }),
                "must also specify \"dst\"",
            ),
            (
                json!({ "gateway": "api", "dst": "/b" }),
                "must also specify \"src\"",
            ),
            (json!({ "gateway": "api" }), "must specify \"path\""),
            (json!({ "gateway": "api", "grpc": [] }), "must not be empty"),
            (
                json!({ "gateway": "api", "grpc": ["not a name"] }),
                "fully-qualified",
            ),
            (
                json!({ "gateway": "api", "path": "/a", "methods": ["GET"] }),
                "every method",
            ),
            (
                json!({ "gateway": "api", "src": "/a/{id}", "dst": "/a/{x}" }),
                "the same route",
            ),
        ] {
            let err = rule(v.clone()).unwrap_err();
            assert!(err.contains(want), "{v}: {err}");
        }
    }

    #[test]
    fn checks_templates() {
        for (t, want) in [
            ("users", "must start with \"/\""),
            ("/__encore/healthz", "Encore's"),
            ("/a{x}", "not a whole segment"),
            ("/{*rest}/a", "not its last segment"),
            ("/{a}/{a}", "twice"),
            ("/a//b", "empty segment"),
        ] {
            let err = check_template(t, "path").unwrap_err();
            assert!(err.contains(want), "{t}: {err}");
        }
        assert!(check_template("/", "path").is_ok());
        assert!(check_template("/users/", "path").is_ok());
    }

    #[test]
    fn dst_uses_only_what_src_binds() {
        let err = rule(json!({ "gateway": "api", "src": "/a", "dst": "/b/{id}" })).unwrap_err();
        assert!(err.contains("doesn't bind"), "{err}");
        let err =
            rule(json!({ "gateway": "api", "src": "/a/{*rest}", "dst": "/b/{rest}" })).unwrap_err();
        assert!(err.contains("can only fill a catch-all"), "{err}");
        // A single segment fills a catch-all; `src` may drop parameters.
        assert!(rule(json!({ "gateway": "api", "src": "/a/{id}", "dst": "/b/{*id}" })).is_ok());
        assert!(rule(json!({ "gateway": "api", "src": "/api/{*rest}", "dst": "/" })).is_ok());
    }

    #[test]
    fn overlapping_templates() {
        let overlap = |a: &str, b: &str| Template::new(a).overlaps(&Template::new(b));
        assert!(overlap("/users/me", "/users/{id}"));
        assert!(overlap("/api/{*rest}", "/api/users/{id}"));
        // A catch-all takes its empty remainder, not the path it hangs off.
        assert!(overlap("/api/{*rest}", "/api/"));
        assert!(!overlap("/api/{*rest}", "/api"));
        assert!(!overlap("/users/{id}", "/orders/{id}"));
        assert!(!overlap("/users", "/users/{id}"));
    }

    #[test]
    fn a_template_matches_many_paths_in_both_directions() {
        let users = Template::new("/users/{id}");
        let me = Template::new("/users/me");
        let all = Template::new("/users/{*rest}");
        assert!(users.covers(&me));
        assert!(!me.covers(&users));
        assert!(me.overlaps(&users));
        assert!(!users.overlaps(&Template::new("/users/42/posts")));
        assert!(all.overlaps(&Template::new("/users/")));
        assert!(!all.overlaps(&Template::new("/users")));
        assert!(all.overlaps(&users));
        assert!(users.covers(&Template::new("/users/{userId}")));
    }

    #[test]
    fn included_templates() {
        assert!(includes("/users/{id}", "/users/me"));
        assert!(!includes("/users/me", "/users/{id}"));
        assert!(includes("/users/{id}", "/users/{userId}"));
        // A catch-all is the rest of the path, never one segment.
        assert!(includes("/files/{*rest}", "/files/{name}"));
        assert!(!includes("/files/{name}", "/files/{*rest}"));
        assert!(includes("/files/{*rest}", "/files/a/{*more}"));
        assert!(includes("/files/{*rest}", "/files/"));
        assert!(!includes("/files/{*rest}", "/files"));
        assert!(!includes("/users/{id}", "/users/{id}/posts"));
    }

    #[test]
    fn resolves_grpc_names() {
        let methods = [
            GrpcMethod {
                name: "shop.v1.ProductService.List".into(),
                path: "/shop.v1.ProductService/List".into(),
            },
            GrpcMethod {
                name: "shop.v1.ProductService.Get".into(),
                path: "/shop.v1.ProductService/Get".into(),
            },
        ];
        assert_eq!(
            grpc_paths(&methods, "shop.v1.ProductService")
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            grpc_paths(&methods, "shop.v1.ProductService.Get").unwrap(),
            ["/shop.v1.ProductService/Get"]
        );
        assert_eq!(
            grpc_paths(&methods, "shop.v1.ProductService.Lsit"),
            Err(GrpcMiss::NoMethod {
                service: "shop.v1.ProductService".into()
            })
        );
        assert_eq!(
            grpc_paths(&methods, "shop.v1.OrderService"),
            Err(GrpcMiss::Unknown)
        );
        // A package is no service.
        assert_eq!(grpc_paths(&methods, "shop.v1"), Err(GrpcMiss::Unknown));
    }

    #[test]
    fn reverses_a_rewrite() {
        assert_eq!(
            reverse(
                "/api/blogpost/{id}/comments",
                "/blogpost/comment/{id}",
                "/blogpost/comment/{commentId}"
            )
            .as_deref(),
            Some("/api/blogpost/{commentId}/comments")
        );
        assert_eq!(
            reverse("/api/{*rest}", "/{*rest}", "/users/{id}").as_deref(),
            Some("/api/users/{id}")
        );
        assert_eq!(
            reverse("/api/{*rest}", "/{*rest}", "/").as_deref(),
            Some("/api/")
        );
        // `src` binds what `dst` drops: the endpoint's public path is undecided.
        assert_eq!(reverse("/api/{*rest}", "/", "/"), None);
        assert_eq!(reverse("/a", "/b", "/c"), None);
    }
}
