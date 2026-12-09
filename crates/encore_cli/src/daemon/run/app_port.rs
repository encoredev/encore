//! The app port: the session's one port, which reaches every Service, Gateway
//! and Frontend of the app by name (workspace ADR 0008).
//!
//! - `<name>.localhost:<port>` reaches the one named whole, its path and
//!   `Host` as sent: a service through the run proxy as any request to it, a
//!   gateway at its server, a frontend at its dev server, started as its
//!   front starts it.
//! - Any other host reaches a service or gateway by its path's first segment,
//!   which is taken off. A frontend under a path would break, so its name
//!   there is a page saying where it is.
//! - `/` on the bare host is an index of the app; a name that names nothing is
//!   a 404 saying which do, and which is nearest.
//!
//! The run publishes what the app has, and what of it runs, as a
//! [`Directory`]; the routing reads the last one published.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use encore_runtime_proxy::{AppRequest, AppResponse, AppRoute, AppRouter, Forward, ForwardTarget};
use serde_json::json;

use super::front::{Counted, FrontResolver};
use super::state::Activity;

/// What the app has, as the app port routes to it: published by the run as
/// it changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Directory {
    /// Whether the run has published one: before, a request is routed by its
    /// path to a service, as a run proxy routes any.
    pub published: bool,
    /// The app's name, for the index.
    pub app: String,
    /// The app port as the session has it, for URLs to a request without a
    /// port in its host.
    pub port: u16,
    pub services: BTreeSet<String>,
    /// The services hosting a frontend.
    pub hosts: BTreeSet<String>,
    /// The gateways, and where each one's server listens once it does.
    pub gateways: BTreeMap<String, Option<SocketAddr>>,
    /// The file-declared frontends.
    pub frontends: BTreeSet<String>,
    /// The fallback port of each frontend, and of each service hosting one:
    /// its front's.
    pub fallbacks: BTreeMap<String, u16>,
    /// The services and frontends that are up.
    pub running: BTreeSet<String>,
    /// Where the dev dashboard shows the app, if it has one.
    pub dashboard: Option<String>,
}

/// Something the app port says to the run's output: a hint, once.
pub(super) type Say = Arc<dyn Fn(String) + Send + Sync>;

/// What resolves a frontend named for a request to it, as its front does.
pub(super) type Frontends = Arc<dyn Fn(&str) -> Arc<dyn FrontResolver> + Send + Sync>;

/// The run's [`AppRouter`].
pub(super) struct AppPort {
    directory: RwLock<Arc<Directory>>,
    /// Starts a frontend for a request to it, and says where it listens.
    frontends: Frontends,
    /// What a connection to a frontend counts into, as its front's do.
    activity: Activity,
    say: Say,
    /// The frontends whose refusal of `.localhost` has been told of.
    told: Arc<Mutex<HashSet<String>>>,
}

impl AppPort {
    pub(super) fn new(frontends: Frontends, activity: Activity, say: Say) -> Self {
        AppPort {
            directory: RwLock::new(Arc::new(Directory::default())),
            frontends,
            activity,
            say,
            told: Arc::default(),
        }
    }

    /// Routes by `directory` from now on, if it differs from the one
    /// routed by.
    pub(super) fn publish(&self, directory: Directory) {
        let mut current = self.directory.write().unwrap();
        if **current != directory {
            *current = Arc::new(directory);
        }
    }

    fn directory(&self) -> Arc<Directory> {
        self.directory.read().unwrap().clone()
    }
}

#[async_trait]
impl AppRouter for AppPort {
    async fn route(&self, req: &AppRequest) -> AppRoute {
        let directory = self.directory();
        match decide(&directory, req) {
            Decision::Service {
                name,
                path,
                keep_host,
            } => AppRoute::Service {
                name,
                path,
                keep_host,
            },
            Decision::Gateway {
                name,
                addr,
                path,
                prefix,
            } => AppRoute::Forward(Forward {
                name: format!("gateway {name}"),
                target: Arc::new(GatewayTarget(addr)),
                path,
                prefix,
            }),
            Decision::Frontend { name } => AppRoute::Forward(Forward {
                name: format!("frontend {name}"),
                target: Arc::new(FrontendTarget {
                    resolver: (self.frontends)(&name),
                    activity: self.activity.clone(),
                    fallback: directory.fallbacks.get(&name).copied(),
                    host: req.host.clone().unwrap_or_default(),
                    say: self.say.clone(),
                    told: self.told.clone(),
                    name,
                }),
                path: req.path.clone(),
                prefix: None,
            }),
            Decision::Respond(response) => AppRoute::Respond(response),
        }
    }
}

/// A gateway's server, at the address it listens on.
struct GatewayTarget(SocketAddr);

#[async_trait]
impl ForwardTarget for GatewayTarget {
    async fn resolve(&self, _unreachable: Option<u16>) -> Result<Vec<SocketAddr>, String> {
        Ok(vec![self.0])
    }
}

/// A file-declared frontend's dev server, started as its front starts it.
struct FrontendTarget {
    name: String,
    resolver: Arc<dyn FrontResolver>,
    activity: Activity,
    fallback: Option<u16>,
    /// The host the request was sent to.
    host: String,
    say: Say,
    told: Arc<Mutex<HashSet<String>>>,
}

#[async_trait]
impl ForwardTarget for FrontendTarget {
    async fn resolve(&self, unreachable: Option<u16>) -> Result<Vec<SocketAddr>, String> {
        let port = self.resolver.resolve(unreachable).await?;
        // Whichever loopback address the dev server listens on, as its
        // front connects (see `frontend::loopback_probe`).
        Ok(vec![
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
        ])
    }

    /// A request is activity for as long as it is open, as a connection to
    /// its front is: a hot-reload socket keeps the frontend up.
    fn open(&self) -> Box<dyn Send + Sync> {
        Box::new(Counted::new(self.activity.clone(), self.name.clone()))
    }

    fn refused(&self, _status: u16, body: &[u8]) {
        let Some(how) = host_check(body) else {
            return;
        };
        if !self.told.lock().unwrap().insert(self.name.clone()) {
            return;
        }
        let fallback = self
            .fallback
            .map(|port| format!(" In the meantime, it is available at http://localhost:{port}."))
            .unwrap_or_default();
        (self.say)(format!(
            "dev server for frontend {name} rejected host {host}: {how}.{fallback}",
            name = self.name,
            host = self.host,
        ));
    }
}

/// How to have the dev server whose host check refused a request, by its
/// response's `body`, allow `.localhost`. None for any other response.
fn host_check(body: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(&body[..body.len().min(4096)]);
    if text.contains("Blocked request. This host") {
        Some("allow \".localhost\" in Vite's `server.allowedHosts`")
    } else if text.contains("Invalid Host header") {
        Some("allow \".localhost\" in webpack-dev-server's `allowedHosts`")
    } else {
        None
    }
}

/// Where a request on the app port goes.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    /// To service `name`, sent `path`, its `Host` kept when `keep_host`.
    Service {
        name: String,
        path: String,
        keep_host: bool,
    },
    /// To gateway `name`'s server at `addr`, sent `path`, with `prefix` taken
    /// off it.
    Gateway {
        name: String,
        addr: SocketAddr,
        path: String,
        prefix: Option<String>,
    },
    /// To frontend `name`'s dev server, whole.
    Frontend {
        name: String,
    },
    Respond(AppResponse),
}

/// What a request's host names.
#[derive(Debug, PartialEq, Eq)]
enum HostName {
    /// No name: `localhost`, an address, another machine's name. `host` is
    /// it, without its port.
    Bare { host: String },
    /// `<name>.localhost`.
    Named(String),
    /// More than one label before `localhost`, which names nothing (yet).
    Nested(String),
}

/// Reads `host` (`web.localhost:4000`, `[::1]:4000`, `localhost`) into what
/// it names and its port, if it has one.
fn parse_host(host: &str) -> (HostName, Option<u16>) {
    let host = host.trim();
    let (name, port) = match host.strip_prefix('[') {
        // An IPv6 address: a bare host.
        Some(rest) => {
            let (addr, after) = rest.split_once(']').unwrap_or((rest, ""));
            let port = after.strip_prefix(':').and_then(|p| p.parse().ok());
            return (
                HostName::Bare {
                    host: format!("[{addr}]"),
                },
                port,
            );
        }
        None => match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => {
                (name, port.parse().ok())
            }
            _ => (host, None),
        },
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let named = match name.strip_suffix(".localhost") {
        Some("") | None => HostName::Bare { host: name },
        Some(label) if label.contains('.') => HostName::Nested(name),
        Some(label) => HostName::Named(label.to_string()),
    };
    (named, port)
}

/// What a name on the app port is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Service,
    Gateway,
    Frontend,
}

impl Kind {
    fn noun(self) -> &'static str {
        match self {
            Kind::Service => "service",
            Kind::Gateway => "gateway",
            Kind::Frontend => "frontend",
        }
    }
}

/// Where a request goes, by what `directory` has.
pub(super) fn decide(directory: &Directory, req: &AppRequest) -> Decision {
    let (host, port) = parse_host(req.host.as_deref().unwrap_or("localhost"));
    let urls = Urls {
        port: port.unwrap_or(directory.port),
        host: match &host {
            HostName::Bare { host } if host != "127.0.0.1" && host != "[::1]" => host.clone(),
            _ => "localhost".to_string(),
        },
    };
    // Until the run says what the app has, a request is a service's, as a
    // run proxy has it.
    if !directory.published {
        return match split_first(&req.path) {
            Some((name, rest)) => Decision::Service {
                name: name.to_string(),
                path: rest.to_string(),
                keep_host: false,
            },
            None => not_found(directory, req, &urls, "the app is not up yet", None),
        };
    }
    match host {
        HostName::Nested(host) => not_found(
            directory,
            req,
            &urls,
            &format!(
                "unknown host {host}: use a single subdomain before .localhost to reach a part \
                 of the app, such as {}",
                example(directory, &urls)
            ),
            None,
        ),
        // The component's own URL. A gateway a service hosts has the
        // service's name, and is what the name reaches.
        HostName::Named(name) => {
            if let Some(addr) = directory.gateways.get(&name) {
                return match addr {
                    Some(addr) => Decision::Gateway {
                        name,
                        addr: *addr,
                        path: req.path.clone(),
                        prefix: None,
                    },
                    None => starting(&name),
                };
            }
            if directory.services.contains(&name) {
                return Decision::Service {
                    name,
                    path: req.path.clone(),
                    keep_host: true,
                };
            }
            if directory.frontends.contains(&name) {
                return Decision::Frontend { name };
            }
            unknown(directory, req, &urls, &name)
        }
        HostName::Bare { .. } => {
            let Some((name, rest)) = split_first(&req.path) else {
                return index(directory, req, &urls);
            };
            // A service by its path is what every service calls another at,
            // so it wins over a gateway of its name.
            if directory.services.contains(name) {
                return Decision::Service {
                    name: name.to_string(),
                    path: rest.to_string(),
                    keep_host: false,
                };
            }
            if let Some(addr) = directory.gateways.get(name) {
                return match addr {
                    Some(addr) => Decision::Gateway {
                        name: name.to_string(),
                        addr: *addr,
                        path: rest.to_string(),
                        prefix: Some(format!("/{name}")),
                    },
                    None => starting(name),
                };
            }
            if directory.frontends.contains(name) {
                return frontend_by_path(directory, req, &urls, name);
            }
            unknown(directory, req, &urls, name)
        }
    }
}

/// `/foo/bar` → `("foo", "/bar")`, `/foo` → `("foo", "/")`; none for `/`.
fn split_first(path: &str) -> Option<(&str, &str)> {
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let (name, rest) = match trimmed.find('/') {
        Some(at) => trimmed.split_at(at),
        None => (trimmed, "/"),
    };
    (!name.is_empty()).then_some((name, rest))
}

/// How the URLs a page gives are built: for the port the request came to,
/// and with the host it named where a URL names one.
struct Urls {
    port: u16,
    /// `localhost`, or the address or name the request was sent to.
    host: String,
}

impl Urls {
    fn named(&self, name: &str) -> String {
        format!("http://{name}.localhost:{}", self.port)
    }
    fn path(&self, name: &str) -> String {
        format!("http://{}:{}/{name}", self.host, self.port)
    }
    fn fallback(&self, port: u16) -> String {
        format!("http://{}:{port}", self.host)
    }
}

/// Every name the app has, with what it is: a hosted gateway's name is a
/// service's too.
fn names(directory: &Directory) -> Vec<(&str, Kind)> {
    let mut all: Vec<(&str, Kind)> = directory
        .services
        .iter()
        .map(|n| (n.as_str(), Kind::Service))
        .chain(
            directory
                .gateways
                .keys()
                .map(|n| (n.as_str(), Kind::Gateway)),
        )
        .chain(
            directory
                .frontends
                .iter()
                .map(|n| (n.as_str(), Kind::Frontend)),
        )
        .collect();
    all.sort();
    all
}

/// An example of a component's URL, for a page about a host naming nothing.
fn example(directory: &Directory, urls: &Urls) -> String {
    let name = names(directory)
        .first()
        .map(|(n, _)| n.to_string())
        .unwrap_or_else(|| "web".to_string());
    urls.named(&name)
}

/// The name of `known` nearest to `name`: the one spelled with `-` for its
/// `_`, else the one fewest edits away, if any is near enough to be a typo.
fn nearest<'a>(name: &str, known: &[&'a str]) -> Option<&'a str> {
    let dashed = name.replace('_', "-").to_ascii_lowercase();
    if let Some(found) = known.iter().find(|k| **k == dashed) {
        return Some(found);
    }
    let near = (dashed.chars().count() / 3).max(2);
    known
        .iter()
        .map(|k| (edit_distance(&dashed, k), *k))
        .filter(|(d, _)| *d <= near)
        .min()
        .map(|(_, k)| k)
}

/// The Levenshtein distance between `a` and `b`.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitute = prev + usize::from(ca != *cb);
            prev = row[j + 1];
            row[j + 1] = substitute.min(prev + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// A 404 for `name`, which names nothing.
fn unknown(directory: &Directory, req: &AppRequest, urls: &Urls, name: &str) -> Decision {
    let all = names(directory);
    let known: Vec<&str> = all.iter().map(|(n, _)| *n).collect();
    let near = nearest(name, &known);
    let mut why = format!("no service, gateway, or frontend named {name:?}");
    if let Some(near) = near {
        let _ = write!(why, ": did you mean {near:?}?");
    }
    not_found(directory, req, urls, &why, near)
}

/// A 404 saying `why`, and what the app has.
fn not_found(
    directory: &Directory,
    req: &AppRequest,
    urls: &Urls,
    why: &str,
    near: Option<&str>,
) -> Decision {
    let all = names(directory);
    let mut text = format!("{why}\n");
    let mut by_kind: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, kind) in &all {
        by_kind.entry(kind.noun()).or_default().push(name);
    }
    if !all.is_empty() {
        let listed: Vec<String> = by_kind
            .iter()
            .map(|(kind, names)| format!("{kind}s {}", names.join(", ")))
            .collect();
        let _ = writeln!(text, "Available: {}.", listed.join("; "));
    }
    let _ = writeln!(text, "See {} for every URL.", index_url(urls));
    let json = json!({
        "error": "not_found",
        "message": why,
        "nearest": near,
        "names": all.iter().map(|(n, k)| json!({"name": n, "kind": k.noun()})).collect::<Vec<_>>(),
    });
    let mut body = format!("<p>{}</p>", escape(why));
    if !all.is_empty() {
        body.push_str("<p>Available:</p><ul>");
        for (name, kind) in &all {
            let _ = write!(body, "<li>{} {}</li>", kind.noun(), escape(name));
        }
        body.push_str("</ul>");
    }
    let _ = write!(
        body,
        "<p><a href=\"{0}\">{0}</a> lists every URL.</p>",
        escape(&index_url(urls))
    );
    Decision::Respond(page(req, 404, "Not found", &text, &body, json, directory))
}

fn index_url(urls: &Urls) -> String {
    format!("http://{}:{}/", urls.host, urls.port)
}

/// A gateway declared whose server is not listening yet.
fn starting(name: &str) -> Decision {
    Decision::Respond(AppResponse {
        status: 503,
        content_type: "text/plain; charset=utf-8",
        body: format!("gateway {name} is starting: try again in a moment\n"),
    })
}

/// The page a frontend's name in a path is: where the frontend is instead.
fn frontend_by_path(directory: &Directory, req: &AppRequest, urls: &Urls, name: &str) -> Decision {
    let named = urls.named(name);
    let fallback = directory.fallbacks.get(name).map(|p| urls.fallback(*p));
    let mut text = format!(
        "{name} is a frontend and cannot be served under a path prefix because its pages request \
         assets at absolute paths. Open it at {named}/"
    );
    let mut body = format!(
        "<p>{name} is a frontend and cannot be served under a path prefix because its pages \
         request assets at absolute paths.</p><p>Open it at <a href=\"{named}/\">{named}/</a>"
    );
    if let Some(fallback) = &fallback {
        let _ = write!(text, ", or if *.localhost does not resolve, at {fallback}/");
        let _ = write!(
            body,
            ", or if <code>*.localhost</code> does not resolve, at \
             <a href=\"{fallback}/\">{fallback}/</a>"
        );
    }
    text.push_str(".\n");
    body.push_str(".</p>");
    let json = json!({
        "error": "frontend",
        "message": text.trim_end(),
        "urls": std::iter::once(named.clone()).chain(fallback.clone()).collect::<Vec<_>>(),
    });
    Decision::Respond(page(
        req,
        404,
        &format!("{name} is a frontend"),
        &text,
        &body,
        json,
        directory,
    ))
}

/// The index of the app, at `/` on the bare host.
fn index(directory: &Directory, req: &AppRequest, urls: &Urls) -> Decision {
    let mut entries = Vec::new();
    for (name, kind) in names(directory) {
        let mut links = vec![urls.named(name)];
        let fallback = directory.fallbacks.get(name).map(|p| urls.fallback(*p));
        match kind {
            Kind::Service => {
                links.extend(fallback.filter(|_| directory.hosts.contains(name)));
                links.push(urls.path(name));
            }
            // A service of its name, which hosts it, has the path.
            Kind::Gateway if !directory.services.contains(name) => links.push(urls.path(name)),
            Kind::Gateway => {}
            Kind::Frontend => links.extend(fallback),
        }
        // A hosted gateway's name reaches the gateway, not its service.
        if kind == Kind::Service && directory.gateways.contains_key(name) {
            links.remove(0);
        }
        let running = match kind {
            Kind::Gateway => directory.gateways.get(name).is_some_and(Option::is_some),
            _ => directory.running.contains(name),
        };
        entries.push((name, kind, links, running));
    }
    // Services hosting a frontend also appear in the frontends section, beside
    // file-declared frontends (like hosted gateways appear in gateways).
    for name in &directory.hosts {
        if directory.frontends.contains(name) {
            continue;
        }
        let mut links = vec![urls.named(name)];
        if let Some(port) = directory.fallbacks.get(name) {
            links.push(urls.fallback(*port));
        }
        let running = directory.running.contains(name);
        entries.push((name.as_str(), Kind::Frontend, links, running));
    }
    entries.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));

    let json = json!({
        "app": directory.app,
        "dashboard": directory.dashboard,
        "components": entries.iter().map(|(name, kind, links, running)| json!({
            "name": name,
            "kind": kind.noun(),
            "running": running,
            "urls": links,
        })).collect::<Vec<_>>(),
    });
    let mut text = String::new();
    let mut body = String::new();
    for kind in [Kind::Gateway, Kind::Frontend, Kind::Service] {
        let of_kind: Vec<_> = entries.iter().filter(|e| e.1 == kind).collect();
        if of_kind.is_empty() {
            continue;
        }
        let _ = writeln!(text, "{}s", kind.noun());
        let _ = write!(body, "<h2>{}s</h2><table>", kind.noun());
        for (name, _, links, running) in of_kind {
            let state = if *running { "running" } else { "not running" };
            let _ = writeln!(text, "  {name:<20} {state:<12} {}", links.join("  "));
            let _ = write!(
                body,
                "<tr><td>{}</td><td class=\"{}\">{state}</td><td>",
                escape(name),
                if *running { "up" } else { "down" },
            );
            for link in links {
                let _ = write!(body, "<a href=\"{0}/\">{0}</a> ", escape(link));
            }
            body.push_str("</td></tr>");
        }
        body.push_str("</table>");
    }
    if entries.is_empty() {
        text.push_str("The app has no services, gateways, or frontends yet.\n");
        body.push_str("<p>The app has no services, gateways, or frontends yet.</p>");
    }
    if let Some(dashboard) = &directory.dashboard {
        let _ = writeln!(text, "\ndev dashboard  {dashboard}");
        let _ = write!(
            body,
            "<p>Dev dashboard: <a href=\"{0}\">{0}</a></p>",
            escape(dashboard)
        );
    }
    let title = match directory.app.is_empty() {
        true => "Encore app".to_string(),
        false => directory.app.clone(),
    };
    Decision::Respond(page(req, 200, &title, &text, &body, json, directory))
}

/// A response saying `text`, as the request asks: JSON when it asks for
/// JSON, an HTML page `body` when it accepts HTML, else the text.
fn page(
    req: &AppRequest,
    status: u16,
    title: &str,
    text: &str,
    body: &str,
    json: serde_json::Value,
    directory: &Directory,
) -> AppResponse {
    let accept = req.accept.to_ascii_lowercase();
    if accept.contains("application/json") {
        return AppResponse {
            status,
            content_type: "application/json",
            body: json.to_string(),
        };
    }
    if status == 200 || accept.contains("text/html") {
        let app = match directory.app.is_empty() {
            true => String::new(),
            false => format!("<p class=\"app\">{}</p>", escape(&directory.app)),
        };
        return AppResponse {
            status,
            content_type: "text/html; charset=utf-8",
            body: format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title>\
                 <style>{STYLE}</style></head><body>{app}<h1>{title}</h1>{body}</body></html>",
                title = escape(title),
            ),
        };
    }
    AppResponse {
        status,
        content_type: "text/plain; charset=utf-8",
        body: text.to_string(),
    }
}

const STYLE: &str = "body{font:15px/1.5 system-ui,sans-serif;margin:2em auto;max-width:56em;\
padding:0 1em;color:#222}h1{font-size:1.4em}h2{font-size:1.1em;margin-top:1.5em}\
.app{color:#777;margin:0}table{border-collapse:collapse}td{padding:.2em 1.2em .2em 0}\
.up{color:#1a7f37}.down{color:#777}a{color:#0969da}code{font-size:.9em}";

/// `text` for HTML.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directory() -> Directory {
        Directory {
            published: true,
            app: "shop".into(),
            port: 51000,
            services: ["users".into(), "edge".into(), "site".into()].into(),
            hosts: ["site".into()].into(),
            gateways: [
                ("api".to_string(), Some("127.0.0.1:61001".parse().unwrap())),
                ("edge".to_string(), Some("127.0.0.1:61002".parse().unwrap())),
                ("admin".to_string(), None),
            ]
            .into(),
            frontends: ["web".into()].into(),
            fallbacks: [("web".to_string(), 4001), ("site".to_string(), 4002)].into(),
            running: ["users".into()].into(),
            dashboard: Some("http://localhost:9400/shop".into()),
        }
    }

    fn req(host: &str, path: &str) -> AppRequest {
        AppRequest {
            host: Some(host.into()),
            path: path.into(),
            accept: String::new(),
        }
    }

    fn respond(decision: Decision) -> AppResponse {
        match decision {
            Decision::Respond(response) => response,
            other => panic!("expected a response, got {other:?}"),
        }
    }

    #[test]
    fn a_host_is_read_for_the_name_before_localhost() {
        let bare = |h: &str| HostName::Bare { host: h.into() };
        assert_eq!(
            parse_host("web.localhost:4000"),
            (HostName::Named("web".into()), Some(4000))
        );
        assert_eq!(
            parse_host("WEB.LocalHost."),
            (HostName::Named("web".into()), None)
        );
        assert_eq!(
            parse_host("localhost:4000"),
            (bare("localhost"), Some(4000))
        );
        assert_eq!(
            parse_host("127.0.0.1:4000"),
            (bare("127.0.0.1"), Some(4000))
        );
        assert_eq!(parse_host("[::1]:4000"), (bare("[::1]"), Some(4000)));
        assert_eq!(parse_host("192.168.1.5"), (bare("192.168.1.5"), None));
        assert_eq!(
            parse_host("web.main.localhost:4000"),
            (HostName::Nested("web.main.localhost".into()), Some(4000))
        );
    }

    #[test]
    fn a_name_in_the_host_reaches_its_component_whole() {
        let dir = directory();
        assert_eq!(
            decide(&dir, &req("users.localhost:4000", "/users/1")),
            Decision::Service {
                name: "users".into(),
                path: "/users/1".into(),
                keep_host: true,
            }
        );
        assert_eq!(
            decide(&dir, &req("api.localhost:4000", "/orders")),
            Decision::Gateway {
                name: "api".into(),
                addr: "127.0.0.1:61001".parse().unwrap(),
                path: "/orders".into(),
                prefix: None,
            }
        );
        assert_eq!(
            decide(&dir, &req("web.localhost:4000", "/@vite/client")),
            Decision::Frontend { name: "web".into() }
        );
        // A service hosting a frontend is the service.
        assert!(matches!(
            decide(&dir, &req("site.localhost:4000", "/")),
            Decision::Service {
                keep_host: true,
                ..
            }
        ));
        // A gateway a service hosts is what its name reaches.
        assert!(matches!(
            decide(&dir, &req("edge.localhost:4000", "/")),
            Decision::Gateway { .. }
        ));
    }

    #[test]
    fn a_path_reaches_a_service_or_a_gateway_with_its_segment_taken_off() {
        let dir = directory();
        for host in ["localhost:4000", "127.0.0.1:51000", "192.168.1.5:4000"] {
            assert_eq!(
                decide(&dir, &req(host, "/users/1")),
                Decision::Service {
                    name: "users".into(),
                    path: "/1".into(),
                    keep_host: false,
                }
            );
            assert_eq!(
                decide(&dir, &req(host, "/api/orders")),
                Decision::Gateway {
                    name: "api".into(),
                    addr: "127.0.0.1:61001".parse().unwrap(),
                    path: "/orders".into(),
                    prefix: Some("/api".into()),
                }
            );
        }
        // The service a gateway of its name is hosted by, by path: what
        // services call it at.
        assert!(matches!(
            decide(&dir, &req("localhost:4000", "/edge/x")),
            Decision::Service { .. }
        ));
        // A gateway not listening yet says so.
        assert_eq!(
            respond(decide(&dir, &req("localhost:4000", "/admin/x"))).status,
            503
        );
    }

    #[test]
    fn a_frontend_by_path_is_a_page_saying_where_it_is() {
        let dir = directory();
        let mut request = req("localhost:4000", "/web/index.html");
        request.accept = "text/html,*/*".into();
        let page = respond(decide(&dir, &request));
        assert_eq!(page.status, 404);
        assert!(page.content_type.starts_with("text/html"));
        assert!(
            page.body.contains("http://web.localhost:4000/"),
            "{}",
            page.body
        );
        assert!(
            page.body.contains("http://localhost:4001/"),
            "{}",
            page.body
        );
    }

    #[test]
    fn the_index_lists_each_component_with_its_urls() {
        let dir = directory();
        let html = respond(decide(&dir, &req("localhost:4000", "/")));
        assert_eq!(html.status, 200);
        assert!(html.content_type.starts_with("text/html"));
        assert!(
            html.body.contains("http://api.localhost:4000"),
            "{}",
            html.body
        );
        assert!(
            html.body.contains("http://localhost:9400/shop"),
            "{}",
            html.body
        );
        // Gateways first, then frontends (file-declared and service-hosted),
        // then services.
        let gateways_at = html.body.find("<h2>gateways</h2>").expect("gateways");
        let frontends_at = html.body.find("<h2>frontends</h2>").expect("frontends");
        let services_at = html.body.find("<h2>services</h2>").expect("services");
        assert!(
            gateways_at < frontends_at && frontends_at < services_at,
            "{}",
            html.body
        );

        let mut request = req("localhost:4000", "/");
        request.accept = "application/json".into();
        let json: serde_json::Value =
            serde_json::from_str(&respond(decide(&dir, &request)).body).unwrap();
        assert_eq!(json["app"], "shop");
        let find = |name: &str, kind: &str| {
            json["components"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == name && c["kind"] == kind)
                .unwrap_or_else(|| panic!("{name} {kind} in {json}"))
                .clone()
        };
        let users = find("users", "service");
        assert_eq!(users["running"], true);
        assert_eq!(
            users["urls"],
            json!(["http://users.localhost:4000", "http://localhost:4000/users"])
        );
        assert_eq!(
            find("api", "gateway")["urls"],
            json!(["http://api.localhost:4000", "http://localhost:4000/api"])
        );
        assert_eq!(find("api", "gateway")["running"], true);
        assert_eq!(
            find("web", "frontend")["urls"],
            json!(["http://web.localhost:4000", "http://localhost:4001"])
        );
        assert_eq!(find("web", "frontend")["running"], false);
        assert_eq!(
            find("site", "frontend")["urls"],
            json!(["http://site.localhost:4000", "http://localhost:4002"])
        );
        assert_eq!(find("site", "frontend")["running"], false);
        assert_eq!(
            find("site", "service")["urls"],
            json!([
                "http://site.localhost:4000",
                "http://localhost:4002",
                "http://localhost:4000/site"
            ])
        );
        // A hosted gateway's name is its own, and the path the service's.
        assert_eq!(
            find("edge", "gateway")["urls"],
            json!(["http://edge.localhost:4000"])
        );
        assert_eq!(
            find("edge", "service")["urls"],
            json!(["http://localhost:4000/edge"])
        );
    }

    #[test]
    fn a_name_naming_nothing_is_a_404_with_the_nearest() {
        let dir = directory();
        for (host, path, near) in [
            ("localhost:4000", "/usres/1", Some("users")),
            ("uesrs.localhost:4000", "/", Some("users")),
            ("localhost:4000", "/web_app", None),
            ("localhost:4000", "/zzzzzz", None),
        ] {
            let mut request = req(host, path);
            request.accept = "application/json".into();
            let response = respond(decide(&dir, &request));
            assert_eq!(response.status, 404, "{host}{path}");
            let json: serde_json::Value = serde_json::from_str(&response.body).unwrap();
            assert_eq!(json["nearest"], json!(near), "{host}{path}: {json}");
        }
        // `_` for `-` is the nearest whatever the distance.
        let mut dir = directory();
        dir.services.insert("user-events".into());
        let text = respond(decide(&dir, &req("localhost:4000", "/user_events")));
        assert!(
            text.body.contains("did you mean \"user-events\"?"),
            "{}",
            text.body
        );
        assert!(
            text.body
                .contains("services edge, site, user-events, users"),
            "{}",
            text.body
        );
    }

    #[test]
    fn more_than_one_label_before_localhost_is_a_404() {
        let response = respond(decide(&directory(), &req("web.main.localhost:4000", "/")));
        assert_eq!(response.status, 404);
        assert!(
            response.body.contains("unknown host web.main.localhost"),
            "{}",
            response.body
        );
    }

    #[test]
    fn before_the_app_is_published_a_path_is_a_service() {
        let dir = Directory::default();
        assert_eq!(
            decide(&dir, &req("api.localhost:4000", "/users/1")),
            Decision::Service {
                name: "users".into(),
                path: "/1".into(),
                keep_host: false,
            }
        );
    }

    #[test]
    fn a_dev_server_refusing_the_host_is_told_how_to_allow_it() {
        assert!(
            host_check(b"Blocked request. This host (\"web.localhost\") is not allowed.")
                .unwrap()
                .contains("server.allowedHosts")
        );
        assert!(
            host_check(b"Invalid Host header")
                .unwrap()
                .contains("allowedHosts")
        );
        assert_eq!(host_check(b"Not Found"), None);
    }
}
