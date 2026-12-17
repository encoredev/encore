//! Matches, compiled: validated once, partially evaluated against each
//! route, and what is left evaluated per request.
//!
//! A [`Match`] is compiled into a [`Pred`]. At startup, [`Pred::partial`]
//! evaluates it against what is known of every request a route and method
//! take — the service, the route, the method when the route lists its
//! methods, and the path when the template has no parameters — leaving a
//! residual over what only the request knows: its headers, query and
//! cookies, the path of a template with parameters, and the method of a
//! route answering every method. [`Pred::eval`] evaluates a residual against
//! a request's [`Probe`], which parses the query and cookies only if a
//! residual reaches them.

use std::borrow::Cow;
use std::cell::OnceCell;

use http::HeaderMap;
use regex::Regex;

use super::interest::{Cond, FieldMatch, Match, PathMatch, ReadSet};
use crate::router::{Route, normalize};

/// A compiled [`Match`], or what is left of one after partial evaluation.
#[derive(Debug, Clone)]
pub(super) enum Pred {
    True,
    False,
    All(Vec<Pred>),
    Any(Vec<Pred>),
    Not(Box<Pred>),
    Service(Vec<String>),
    /// A route by its [`normalize`]d template, and a method of it (uppercase).
    Route {
        template: String,
        method: Option<String>,
    },
    /// Uppercase methods.
    Method(Vec<String>),
    Path(PathPred),
    /// A header, by its lowercase name.
    Header(String, CondPred),
    Query(String, CondPred),
    Cookie(String, CondPred),
}

/// A compiled [`PathMatch`], over paths with their trailing slash trimmed
/// ([`trim`]).
#[derive(Debug, Clone)]
pub(crate) enum PathPred {
    Exact(String),
    /// The prefix's segments.
    Prefix(Vec<String>),
    Glob(Vec<GlobSeg>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GlobSeg {
    Literal(String),
    /// `*`: one segment.
    One,
    /// `**`: any number of segments.
    Any,
}

/// A compiled [`Cond`].
#[derive(Debug, Clone)]
pub(super) enum CondPred {
    Present,
    Absent,
    Equals(String),
    Prefix(String),
    OneOf(Vec<String>),
    /// Anchored, so it matches whole values only.
    Regex(Regex),
}

impl Pred {
    /// Compiles `m`, refusing what could never be meant: an invalid regex,
    /// header name or method, or a path that does not start with `/`.
    pub fn compile(m: &Match) -> Result<Pred, String> {
        Ok(match m {
            Match::All(ms) => Pred::All(ms.iter().map(Pred::compile).collect::<Result<_, _>>()?),
            Match::AnyOf(ms) => Pred::Any(ms.iter().map(Pred::compile).collect::<Result<_, _>>()?),
            Match::Not(m) => Pred::Not(Box::new(Pred::compile(m)?)),
            Match::Service(services) => {
                if let Some(empty) = services.iter().find(|s| s.is_empty()) {
                    return Err(format!("invalid service name {empty:?}"));
                }
                Pred::Service(services.clone())
            }
            Match::Route(route) => {
                if !route.template.starts_with('/') {
                    return Err(format!(
                        "route template {:?} does not start with '/'",
                        route.template
                    ));
                }
                Pred::Route {
                    template: normalize(&route.template),
                    method: route.method.as_deref().map(method).transpose()?,
                }
            }
            Match::Method(methods) => Pred::Method(
                methods
                    .iter()
                    .map(|m| method(m))
                    .collect::<Result<_, _>>()?,
            ),
            Match::Path(path) => Pred::Path(PathPred::compile(path)?),
            Match::Header(field) => {
                let name = header_name(&field.name)?;
                // A public request's Encore headers are its client's, which
                // the gateway strips after matching: a match on them would
                // let a client choose which Middleware it passes, as one
                // matching on such a header's absence.
                if super::chain::encores(&name) {
                    return Err(format!(
                        "{name} is Encore's: no request a Middleware sees carries it, so a \
                         match cannot be on it"
                    ));
                }
                Pred::Header(name, CondPred::compile(field)?)
            }
            Match::Query(field) => Pred::Query(field_name(&field.name)?, CondPred::compile(field)?),
            Match::Cookie(field) => {
                Pred::Cookie(field_name(&field.name)?, CondPred::compile(field)?)
            }
        })
    }

    /// What is left of `self` for a request to `route`, knowing what
    /// `route` says.
    pub fn partial(&self, route: &RouteFacts) -> Pred {
        match self {
            Pred::True | Pred::False => self.clone(),
            Pred::All(ps) => all(ps.iter().map(|p| p.partial(route))),
            Pred::Any(ps) => any(ps.iter().map(|p| p.partial(route))),
            Pred::Not(p) => not(p.partial(route)),
            Pred::Service(services) => known(services.iter().any(|s| s == route.service)),
            Pred::Route { template, method } => {
                if *template != route.template {
                    return Pred::False;
                }
                match (method, route.method) {
                    (None, _) => Pred::True,
                    (Some(want), Some(have)) => known(takes(want, have, route.get)),
                    (Some(want), None) => Pred::Method(vec![want.clone()]),
                }
            }
            Pred::Method(methods) => match route.method {
                Some(have) => known(methods.iter().any(|m| takes(m, have, route.get))),
                None => self.clone(),
            },
            Pred::Path(path) => match path.partial(route) {
                Some(known_) => known(known_),
                None => self.clone(),
            },
            Pred::Header(..) | Pred::Query(..) | Pred::Cookie(..) => self.clone(),
        }
    }

    /// Whether a request satisfies `self`. Service and route predicates,
    /// which partial evaluation always decides, are false here.
    pub fn eval(&self, req: &Probe<'_>) -> bool {
        match self {
            Pred::True => true,
            Pred::False => false,
            Pred::All(ps) => ps.iter().all(|p| p.eval(req)),
            Pred::Any(ps) => ps.iter().any(|p| p.eval(req)),
            Pred::Not(p) => !p.eval(req),
            Pred::Service(_) | Pred::Route { .. } => false,
            // Only a route answering every method leaves a method to the
            // request, and that route answers `GET` too.
            Pred::Method(methods) => methods.iter().any(|m| takes(m, req.method, true)),
            Pred::Path(path) => path.eval_cached(req.path, &req.segments),
            Pred::Header(name, cond) => cond.eval(
                req.headers
                    .get_all(name.as_str())
                    .iter()
                    .map(|v| header_value(v)),
            ),
            Pred::Query(name, cond) => cond.eval(
                req.query()
                    .iter()
                    .filter(|(n, _)| n == name)
                    .map(|(_, v)| Cow::Borrowed(v.as_str())),
            ),
            Pred::Cookie(name, cond) => cond.eval(
                req.cookies()
                    .iter()
                    .filter(|(n, _)| n == name)
                    .map(|(_, v)| Cow::Borrowed(v.as_str())),
            ),
        }
    }

    /// The services and route templates `self` names, to warn of those the
    /// gateway does not serve.
    pub fn names<'p>(&'p self, services: &mut Vec<&'p str>, routes: &mut Vec<&'p str>) {
        match self {
            Pred::All(ps) | Pred::Any(ps) => ps.iter().for_each(|p| p.names(services, routes)),
            Pred::Not(p) => p.names(services, routes),
            Pred::Service(names) => services.extend(names.iter().map(String::as_str)),
            Pred::Route { template, .. } => routes.push(template),
            _ => {}
        }
    }
}

/// `ps`, all of which hold, simplified.
fn all(ps: impl Iterator<Item = Pred>) -> Pred {
    let mut left = Vec::new();
    for p in ps {
        match p {
            Pred::True => {}
            Pred::False => return Pred::False,
            p => left.push(p),
        }
    }
    match left.len() {
        0 => Pred::True,
        1 => left.pop().expect("one left"),
        _ => Pred::All(left),
    }
}

/// `ps`, one of which holds, simplified.
fn any(ps: impl Iterator<Item = Pred>) -> Pred {
    let mut left = Vec::new();
    for p in ps {
        match p {
            Pred::True => return Pred::True,
            Pred::False => {}
            p => left.push(p),
        }
    }
    match left.len() {
        0 => Pred::False,
        1 => left.pop().expect("one left"),
        _ => Pred::Any(left),
    }
}

fn not(p: Pred) -> Pred {
    match p {
        Pred::True => Pred::False,
        Pred::False => Pred::True,
        Pred::Not(p) => *p,
        p => Pred::Not(Box::new(p)),
    }
}

fn known(holds: bool) -> Pred {
    if holds { Pred::True } else { Pred::False }
}

/// Whether a match on the method `want` takes a request at `have`, both
/// uppercase, on a route that answers `GET` when `get`. There `GET` takes
/// `HEAD` too: a gateway routes `HEAD` wherever it routes `GET` (a route
/// listing `GET` lists `HEAD` beside it, and the rest answer every method),
/// and Go's `ServeMux`, Starlette and Encore's TypeScript router answer it
/// with the `GET` handler. A Middleware guarding `GET` that `HEAD` missed
/// would let a client run the handler past it and read its status and
/// headers. A route answering only `HEAD` has no `GET` handler to guard.
fn takes(want: &str, have: &str, get: bool) -> bool {
    want == have || (get && want == "GET" && have == "HEAD")
}

/// `m`, uppercase, if it is a method.
fn method(m: &str) -> Result<String, String> {
    http::Method::from_bytes(m.as_bytes())
        .map(|_| m.to_ascii_uppercase())
        .map_err(|_| format!("invalid method {m:?}"))
}

/// `name`, lowercase, if it is a header name.
pub(super) fn header_name(name: &str) -> Result<String, String> {
    http::HeaderName::from_bytes(name.as_bytes())
        .map(|n| n.as_str().to_string())
        .map_err(|_| format!("invalid header name {name:?}"))
}

/// `name`, if it can name a query parameter or a cookie.
pub(super) fn field_name(name: &str) -> Result<String, String> {
    if name.is_empty() {
        return Err("a query parameter or cookie name is empty".to_string());
    }
    Ok(name.to_string())
}

/// A header value as a string: as sent when it is visible ASCII, else read
/// as UTF-8, lossily.
pub(super) fn header_value(value: &http::HeaderValue) -> Cow<'_, str> {
    match value.to_str() {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(value.as_bytes()),
    }
}

impl CondPred {
    fn compile(field: &FieldMatch) -> Result<CondPred, String> {
        Ok(match &field.cond {
            Cond::Present => CondPred::Present,
            Cond::Absent => CondPred::Absent,
            Cond::Equals(v) => CondPred::Equals(v.clone()),
            Cond::Prefix(v) => CondPred::Prefix(v.clone()),
            Cond::OneOf(vs) => CondPred::OneOf(vs.clone()),
            Cond::Regex(re) => CondPred::Regex(
                Regex::new(&format!("^(?:{re})$"))
                    .map_err(|err| format!("invalid regex for {:?}: {err}", field.name))?,
            ),
        })
    }

    /// Whether a field with `values` (none when it is absent) satisfies it.
    fn eval<'v>(&self, mut values: impl Iterator<Item = Cow<'v, str>>) -> bool {
        match self {
            CondPred::Present => values.next().is_some(),
            CondPred::Absent => values.next().is_none(),
            CondPred::Equals(want) => values.any(|v| v == want.as_str()),
            CondPred::Prefix(prefix) => values.any(|v| v.starts_with(prefix.as_str())),
            CondPred::OneOf(wants) => values.any(|v| wants.iter().any(|w| v == w.as_str())),
            CondPred::Regex(re) => values.any(|v| re.is_match(&v)),
        }
    }
}

impl PathPred {
    pub(crate) fn compile(path: &PathMatch) -> Result<PathPred, String> {
        let pattern = match path {
            PathMatch::Exact(p) | PathMatch::Prefix(p) | PathMatch::Glob(p) => p,
        };
        if !pattern.starts_with('/') {
            return Err(format!("path {pattern:?} does not start with '/'"));
        }
        let segs = segments(trim(pattern));
        Ok(match path {
            PathMatch::Exact(p) => PathPred::Exact(trim(p).to_string()),
            PathMatch::Prefix(_) => PathPred::Prefix(segs.into_iter().map(String::from).collect()),
            PathMatch::Glob(_) => {
                let mut globs: Vec<GlobSeg> = Vec::with_capacity(segs.len());
                for seg in segs {
                    let glob = match seg {
                        "*" => GlobSeg::One,
                        "**" => GlobSeg::Any,
                        s if s.contains('*') => {
                            return Err(format!(
                                "glob {pattern:?}: a wildcard must be a whole segment"
                            ));
                        }
                        s => GlobSeg::Literal(s.to_string()),
                    };
                    // `**/**` is `**`, and matches no slower.
                    if !(glob == GlobSeg::Any && globs.last() == Some(&GlobSeg::Any)) {
                        globs.push(glob);
                    }
                }
                PathPred::Glob(globs)
            }
        })
    }

    /// Whether `path` (trimmed) satisfies it.
    pub(crate) fn eval(&self, path: &str) -> bool {
        self.eval_cached(path, &OnceCell::new())
    }

    fn eval_cached<'p>(&self, path: &'p str, parts: &OnceCell<Vec<&'p str>>) -> bool {
        let parts = || parts.get_or_init(|| segments(path));
        match self {
            PathPred::Exact(want) => path == want,
            PathPred::Prefix(prefix) => {
                let segs = parts();
                segs.len() >= prefix.len() && prefix.iter().zip(segs).all(|(p, s)| p == s)
            }
            PathPred::Glob(globs) => glob(globs, parts()),
        }
    }

    /// Whether every path `route` serves satisfies it (`Some(true)`), none
    /// does (`Some(false)`), or it depends on the request (`None`).
    fn partial(&self, route: &RouteFacts) -> Option<bool> {
        if let Some(path) = &route.literal {
            return Some(self.eval(path));
        }
        let template = &route.segments;
        match self {
            // The template's literals decide a prefix they cover, and one
            // they contradict, or longer than any path the route has.
            PathPred::Prefix(prefix) => {
                let mut depends = false;
                for (i, want) in prefix.iter().enumerate() {
                    match template.get(i) {
                        None => return Some(false),
                        Some(TemplateSeg::Literal(have)) if have != want => return Some(false),
                        Some(TemplateSeg::Literal(_)) => {}
                        Some(TemplateSeg::Param) => depends = true,
                        Some(TemplateSeg::CatchAll) => return None,
                    }
                }
                (!depends).then_some(true)
            }
            // A path the template cannot have is decided; any other depends
            // on the parameters' values.
            PathPred::Exact(want) => {
                let want = segments(want);
                let catch_all = template.last() == Some(&TemplateSeg::CatchAll);
                let fixed = template.len() - usize::from(catch_all);
                if want.len() < fixed || (!catch_all && want.len() != fixed) {
                    return Some(false);
                }
                let clash = template[..fixed]
                    .iter()
                    .zip(&want)
                    .any(|(seg, want)| matches!(seg, TemplateSeg::Literal(have) if have != want));
                if clash { Some(false) } else { None }
            }
            PathPred::Glob(_) => None,
        }
    }
}

/// Whether `path` matches `globs`, `**` taking any number of segments.
fn glob(globs: &[GlobSeg], mut path: &[&str]) -> bool {
    // Split at each `**` into runs of fixed length. The first and last
    // runs are anchored at the ends of the path.
    let mut runs = globs.split(|g| *g == GlobSeg::Any);
    let prefix = runs.next().unwrap();
    if path.len() < prefix.len() || !matches_run(prefix, path) {
        return false;
    }
    path = &path[prefix.len()..];
    let Some(suffix) = runs.next_back() else {
        return path.is_empty();
    };
    let Some(end) = path.len().checked_sub(suffix.len()) else {
        return false;
    };
    if !matches_run(suffix, &path[end..]) {
        return false;
    }
    path = &path[..end];

    // The earliest match leaves the most room for later runs. Compilation
    // collapses adjacent `**` wildcards, so every interior run is nonempty.
    for run in runs {
        let Some(i) = path.windows(run.len()).position(|w| matches_run(run, w)) else {
            return false;
        };
        path = &path[i + run.len()..];
    }
    true
}

/// Whether the first `run.len()` segments of `path` match a run without `**`.
fn matches_run(run: &[GlobSeg], path: &[&str]) -> bool {
    run.iter().zip(path).all(|(g, s)| match g {
        GlobSeg::Literal(lit) => lit == s,
        GlobSeg::One => true,
        GlobSeg::Any => unreachable!("runs are split at **"),
    })
}

/// `path` without the one trailing slash the router ignores; `/` stays.
pub(crate) fn trim(path: &str) -> &str {
    match path.strip_suffix('/') {
        Some(trimmed) if !trimmed.is_empty() => trimmed,
        _ => path,
    }
}

/// The segments of a trimmed path: none for `/`.
fn segments(path: &str) -> Vec<&str> {
    match path {
        "/" | "" => Vec::new(),
        path => path.strip_prefix('/').unwrap_or(path).split('/').collect(),
    }
}

/// A segment of a route's template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TemplateSeg {
    Literal(String),
    Param,
    /// The rest of the path, possibly nothing: the router also serves a
    /// catch-all's empty remainder.
    CatchAll,
}

/// What every request a route takes at a method shares.
#[derive(Debug)]
pub(super) struct RouteFacts<'a> {
    pub service: &'a str,
    /// The [`normalize`]d template.
    pub template: String,
    /// The method, for a route listing methods; none for one answering
    /// every method.
    pub method: Option<&'a str>,
    /// Whether the route answers `GET`: it lists it, or lists no methods.
    pub get: bool,
    /// The template's segments, trimmed.
    pub segments: Vec<TemplateSeg>,
    /// The one path, trimmed, the route serves when its template has no
    /// parameters.
    pub literal: Option<String>,
}

impl<'a> RouteFacts<'a> {
    pub fn new(route: &'a Route, method: Option<&'a str>) -> Self {
        let template = normalize(&route.path);
        let segments: Vec<TemplateSeg> = segments(trim(&template))
            .into_iter()
            .map(|seg| {
                if seg.starts_with("{*") {
                    TemplateSeg::CatchAll
                } else if seg.starts_with('{') && !seg.starts_with("{{") && seg.ends_with('}') {
                    TemplateSeg::Param
                } else {
                    TemplateSeg::Literal(seg.to_string())
                }
            })
            .collect();
        let literal = segments
            .iter()
            .all(|s| matches!(s, TemplateSeg::Literal(_)))
            .then(|| trim(&route.path).to_string());
        RouteFacts {
            service: &route.service,
            template,
            method,
            get: route.methods.is_empty()
                || route.methods.iter().any(|m| m.eq_ignore_ascii_case("GET")),
            segments,
            literal,
        }
    }
}

/// What a residual is evaluated against: one request.
pub(super) struct Probe<'r> {
    /// Uppercase.
    pub method: &'r str,
    /// Trimmed.
    pub path: &'r str,
    segments: OnceCell<Vec<&'r str>>,
    pub headers: &'r HeaderMap,
    pub raw_query: Option<&'r str>,
    query: OnceCell<Vec<(String, String)>>,
    cookies: OnceCell<Vec<(String, String)>>,
}

impl<'r> Probe<'r> {
    pub fn new(
        method: &'r str,
        path: &'r str,
        headers: &'r HeaderMap,
        raw_query: Option<&'r str>,
    ) -> Self {
        Probe {
            method,
            path: trim(path),
            segments: OnceCell::new(),
            headers,
            raw_query,
            query: OnceCell::new(),
            cookies: OnceCell::new(),
        }
    }

    fn query(&self) -> &[(String, String)] {
        self.query
            .get_or_init(|| parse_query(self.raw_query, &ReadSet::All))
    }

    fn cookies(&self) -> &[(String, String)] {
        self.cookies
            .get_or_init(|| parse_cookies(self.headers, &ReadSet::All))
    }
}

impl ReadSet {
    fn includes(&self, name: &str) -> bool {
        match self {
            ReadSet::All => true,
            ReadSet::Names(names) => names.iter().any(|n| n == name),
        }
    }
}

/// The selected query parameters, names and values percent-decoded as a form
/// is (`+` is a space), in order.
pub(super) fn parse_query(query: Option<&str>, reads: &ReadSet) -> Vec<(String, String)> {
    let Some(query) = query else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            // Match on the decoded name so we can skip decoding and copying
            // values the hook will never see.
            let name = decode(name);
            reads
                .includes(&name)
                .then(|| (name.into_owned(), decode(value).into_owned()))
        })
        .collect()
}

/// `s` percent-decoded, with `+` a space. A `%` not followed by two hex
/// digits is kept as it is, and bytes that are not UTF-8 are replaced.
fn decode(s: &str) -> Cow<'_, str> {
    if !s.contains(['%', '+']) {
        return Cow::Borrowed(s);
    }
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' => match (
                bytes.get(i + 1).and_then(|&b| hex(b)),
                bytes.get(i + 2).and_then(|&b| hex(b)),
            ) {
                (Some(hi), Some(lo)) => {
                    out.push(hi << 4 | lo);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// The selected cookies of a request's `Cookie` headers, in order: `name=value`
/// pairs separated by `;`, values as sent but for the quotes around one.
pub(super) fn parse_cookies(headers: &HeaderMap, reads: &ReadSet) -> Vec<(String, String)> {
    let mut selected = Vec::new();
    for header in headers.get_all(http::header::COOKIE) {
        for (name, value) in cookies(&header_value(header)) {
            if reads.includes(name) {
                selected.push((name.to_owned(), value.to_owned()));
            }
        }
    }
    selected
}

/// The cookies of one `Cookie` header's value, as [`parse_cookies`] takes
/// them: for a binding that reads cookies from the headers it was shown.
pub fn cookies(value: &str) -> impl Iterator<Item = (&str, &str)> {
    value.split(';').filter_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        let name = name.trim();
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        (!name.is_empty()).then_some((name, value))
    })
}
