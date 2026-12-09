//! Match HTTP methods and route templates without selecting a service.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Why a request could not be routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMiss {
    /// No route has this path on this gateway.
    UnknownPath,
    /// The path exists, but not for this method.
    MethodNotAllowed,
}

impl RouteMiss {
    /// The status to reject with. A known path with the wrong method is a 405,
    /// which tells a caller their URL is right and their verb is not —
    /// materially different guidance from "no such endpoint".
    pub fn status(self) -> u16 {
        match self {
            Self::UnknownPath => 404,
            Self::MethodNotAllowed => 405,
        }
    }
}

/// A route, by its place in the routes a table was built from: what keys
/// whatever else is built from the same routes, such as a gateway's
/// middleware chain, to the route a request matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RouteId(pub usize);

/// A matching route and its original path parameters.
pub struct PathMatch<'a> {
    pub id: RouteId,
    pub params: Vec<(&'a str, String)>,
}

/// A registered route.
#[derive(Debug, Clone)]
struct Target {
    id: RouteId,
    /// The names of the template's parameters, in order, as the route spells
    /// them. The table registers templates with their parameters renamed
    /// ([`normalize`]), so these are what a match's are named back to.
    params: Arc<[String]>,
    /// Whether the last of `params` is a catch-all.
    catch_all: bool,
}

impl Target {
    /// `matched`'s parameters under the route's own names.
    fn params(&self, matched: &matchit::Params<'_, '_>) -> Vec<(&str, String)> {
        let mut params: Vec<(&str, String)> = matched
            .iter()
            .filter_map(|(key, value)| {
                let index = match key.strip_prefix('p') {
                    Some(index) => index.parse().ok()?,
                    None => self.params.len().checked_sub(1)?,
                };
                Some((self.params.get(index)?.as_str(), value.to_string()))
            })
            .collect();
        // A catch-all's empty remainder is registered without it.
        if self.catch_all
            && params.len() < self.params.len()
            && let Some(name) = self.params.last()
        {
            params.push((name, String::new()));
        }
        params
    }
}

/// The routes registered for one path, by method.
#[derive(Default, Debug, Clone)]
struct MethodRoutes {
    /// Method (uppercase), or [`ANY_METHOD`] -> its route.
    by_method: HashMap<String, Target>,
}

impl MethodRoutes {
    /// The route answering `method` (uppercase), if any.
    fn target(&self, method: &str) -> Option<&Target> {
        self.by_method
            .get(method)
            .or_else(|| self.by_method.get(ANY_METHOD))
    }

    /// The first route registered at the path, by its place in the routes
    /// the table was built from: whatever the method.
    fn first(&self) -> Option<&Target> {
        self.by_method.values().min_by_key(|target| target.id)
    }

    /// The route already registered that a route for `method` would clash
    /// with. A route for any method clashes with every other route on its
    /// path.
    fn clash(&self, method: &str) -> Option<&Target> {
        self.by_method.get(method).or_else(|| match method {
            ANY_METHOD => self.by_method.values().next(),
            _ => self.by_method.get(ANY_METHOD),
        })
    }

    /// Adds each of `other`'s methods that clashes with none already here.
    fn fill_from(&mut self, other: &MethodRoutes) {
        for (method, target) in &other.by_method {
            if self.clash(method).is_none() {
                self.by_method.insert(method.clone(), target.clone());
            }
        }
    }
}

/// The key of a route that lists no methods, which answers all of them.
const ANY_METHOD: &str = "*";

/// A template's catch-all, as [`normalize`] spells it.
const CATCH_ALL: &str = "{*rest}";

/// A method and path template index.
#[derive(Default)]
pub struct RouteMatcher {
    /// Registered path -> its index in `paths`.
    inner: matchit::Router<usize>,
    /// The methods served at each registered path.
    paths: Vec<MethodRoutes>,
    /// How many of the registered paths are route templates. The rest are
    /// their [`variant`]s.
    templates: usize,
}

impl RouteMatcher {
    /// Builds an index from (template, methods, diagnostic label) tuples.
    /// Conflicts keep the first route and are reported.
    pub fn build<'a>(
        routes: impl IntoIterator<Item = (&'a str, &'a [String], &'a str)>,
    ) -> (Self, Vec<String>) {
        let mut conflicts = Vec::new();
        let mut router = Self::default();

        // The templates first, so a variant never takes a template's place,
        // and a template `matchit` cannot hold contributes no variant.
        let mut registered: HashMap<String, usize> = HashMap::new();
        let mut templates: Vec<String> = Vec::new();
        for (path, (spelled, methods)) in group(routes, &mut conflicts) {
            let index = router.paths.len();
            match router.inner.insert(path.clone(), index) {
                Ok(()) => {
                    router.paths.push(methods);
                    registered.insert(path.clone(), index);
                    templates.push(path);
                }
                Err(err) => conflicts.push(format!("route {spelled:?} is unusable: {err}")),
            }
        }
        router.templates = router.paths.len();

        // Then the variants, each serving only the methods nothing at its path
        // serves yet. Catch-all remainders go before trailing slashes, the
        // precedence `paths::compute` gives them: `/files/` belongs to
        // `/files/{*rest}` rather than to `/files`. A variant `matchit` cannot
        // hold is left out; its template still serves.
        let (remainders, slashes): (Vec<&String>, Vec<&String>) = templates
            .iter()
            .partition(|template| template.ends_with(CATCH_ALL));
        for template in remainders.into_iter().chain(slashes) {
            let Some(path) = variant(template) else {
                continue;
            };
            let methods = router.paths[registered[template.as_str()]].clone();
            match registered.get(&path) {
                Some(&index) => router.paths[index].fill_from(&methods),
                None => {
                    let index = router.paths.len();
                    if router.inner.insert(path.clone(), index).is_ok() {
                        router.paths.push(methods);
                        registered.insert(path, index);
                    }
                }
            }
        }

        (router, conflicts)
    }

    /// Match without allocating path parameters.
    pub fn matched(&self, method: &str, path: &str) -> Result<RouteId, RouteMiss> {
        self.target(method, path).map(|(target, _)| target.id)
    }

    /// Match and extract the original path parameter values.
    pub fn resolve(&self, method: &str, path: &str) -> Result<PathMatch<'_>, RouteMiss> {
        let (target, matched) = self.target(method, path)?;
        Ok(PathMatch {
            id: target.id,
            params: target.params(&matched.params),
        })
    }

    /// The first registered route at this path, regardless of method.
    pub fn first_at(&self, path: &str) -> Result<PathMatch<'_>, RouteMiss> {
        let matched = self.inner.at(path).map_err(|_| RouteMiss::UnknownPath)?;
        let target = self.paths[*matched.value]
            .first()
            .ok_or(RouteMiss::MethodNotAllowed)?;
        Ok(PathMatch {
            id: target.id,
            params: target.params(&matched.params),
        })
    }

    fn target<'r, 'p>(
        &'r self,
        method: &str,
        path: &'p str,
    ) -> Result<(&'r Target, matchit::Match<'r, 'p, &'r usize>), RouteMiss> {
        let matched = self.inner.at(path).map_err(|_| RouteMiss::UnknownPath)?;
        let target = self.paths[*matched.value]
            .target(&method.to_ascii_uppercase())
            .ok_or(RouteMiss::MethodNotAllowed)?;
        Ok((target, matched))
    }

    /// How many distinct path templates the table serves.
    pub fn len(&self) -> usize {
        self.templates
    }

    /// Whether the table serves nothing — every request will 404.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `routes` merged by method under their [`normalize`]d templates, each with
/// the template as the first route to use it spells it.
///
/// Grouped before anything is inserted. Inserting into `matchit` as we go
/// would be wrong: `at("/users/special")` *matches* an already-inserted
/// `/users/{id}`, so a distinct literal route would silently merge into the
/// parameterized one.
fn group<'a>(
    routes: impl IntoIterator<Item = (&'a str, &'a [String], &'a str)>,
    conflicts: &mut Vec<String>,
) -> BTreeMap<String, (String, MethodRoutes)> {
    let mut by_path: BTreeMap<String, (String, MethodRoutes)> = BTreeMap::new();
    let mut labels = Vec::new();
    for (id, (path, allowed, label)) in routes.into_iter().enumerate() {
        labels.push(label);
        let (params, catch_all) = param_names(path);
        let params: Arc<[String]> = params.into();
        let (_, entry) = by_path
            .entry(normalize(path))
            .or_insert_with(|| (path.to_owned(), MethodRoutes::default()));
        let methods: Vec<String> = if allowed.is_empty() {
            vec![ANY_METHOD.to_string()]
        } else {
            allowed.iter().map(|m| m.to_ascii_uppercase()).collect()
        };
        for method in methods {
            match entry.clash(&method) {
                Some(existing) => conflicts.push(format!(
                    "{method} {} is served by both {} and {}",
                    path, labels[existing.id.0], label
                )),
                None => {
                    let target = Target {
                        id: RouteId(id),
                        params: params.clone(),
                        catch_all,
                    };
                    entry.by_method.insert(method, target);
                }
            }
        }
    }
    by_path
}

/// `template` with its parameters named by position and its catch-all named
/// `rest`: `/users/{id}/posts/{*path}` becomes `/users/{p0}/posts/{*rest}`.
///
/// Parameter names are not part of a route, and `matchit` refuses two
/// templates that differ only in them. The parser's conflict checks normalise
/// the same way (`encore_parser::ir::normalize_template`).
pub fn normalize(template: &str) -> String {
    let mut params = 0;
    template
        .split('/')
        .map(|seg| {
            if seg.starts_with("{*") && seg.ends_with('}') {
                CATCH_ALL.to_string()
            } else if seg.starts_with('{') && !seg.starts_with("{{") && seg.ends_with('}') {
                params += 1;
                format!("{{p{}}}", params - 1)
            } else {
                seg.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The names of `template`'s parameters, in order, and whether the last is a
/// catch-all: `/users/{id}/files/{*path}` has `id` and `path`, the second a
/// catch-all. Read as [`normalize`] reads segments, so the names line up
/// with the positions it gives them.
fn param_names(template: &str) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    let mut catch_all = false;
    for seg in template.split('/') {
        if let Some(name) = seg.strip_prefix("{*").and_then(|s| s.strip_suffix('}')) {
            names.push(name.to_string());
            catch_all = true;
        } else if seg.starts_with('{') && !seg.starts_with("{{") && seg.ends_with('}') {
            names.push(seg[1..seg.len() - 1].to_string());
        }
    }
    (names, catch_all)
}

/// The other path the service behind a normalised template accepts, if it
/// has one: a catch-all's empty remainder, which `matchit`'s catch-all does
/// not match (`/files/` for `/files/{*rest}`), or else the template with a
/// trailing slash (`/users/{p0}/` for `/users/{p0}`).
///
/// A template and its variant are the paths `paths::compute` registers for
/// one endpoint.
pub fn variant(template: &str) -> Option<String> {
    if let Some(prefix) = template.strip_suffix(CATCH_ALL) {
        return Some(prefix.to_string());
    }
    if template == "/" || template.ends_with('/') {
        return None;
    }
    Some(format!("{template}/"))
}
