//! Where each Gateway and Frontend is reached: its **origins** (gateway ADR
//! 0005), and the check that a runtime config's are usable.
//!
//! An entry is an origin, `scheme://host[:port]`, or after the first a
//! pattern of one, `https://*.example.com` (any subdomain); `"*"`, after the
//! first, makes a gateway the catch-all, which serves the requests no
//! gateway's origins match. The first is the component's URL. The edge
//! routes to gateways by the hosts alone, as hostnames were routed: an exact
//! host first, then the most specific pattern, then the catch-all. Two
//! gateways with the same host are therefore ambiguous, and refused,
//! whatever their schemes and ports; an exact host inside another's pattern
//! is not, since the exact one wins.
//!
//! A frontend's origins route nothing (gateway ADR 0008): they are its URL
//! and what the gateways it calls allow for CORS. A frontend a service hosts
//! is reached through the gateways that route its service, and is listed at
//! their origins, so a frontend's hosts may be gateways' and other
//! frontends'.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv6Addr;

use crate::pb;

/// One entry of a component's origins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// `"*"`: the gateway serving the requests no origin matches.
    CatchAll,
    /// `scheme://host[:port]`.
    Origin {
        /// `http` or `https`, lowercase.
        scheme: String,
        host: Host,
        /// The port it names; none for the scheme's own.
        port: Option<u16>,
    },
}

/// An origin's host, as the edge matches it: lowercase, without a trailing
/// dot, and an IPv6 address without its brackets.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Host {
    /// `api.example.com`.
    Exact(String),
    /// `*.example.com`, as its suffix `.example.com`: any subdomain.
    Pattern(String),
}

impl Origin {
    /// Its host, or none for the catch-all.
    pub fn host(&self) -> Option<&Host> {
        match self {
            Origin::CatchAll => None,
            Origin::Origin { host, .. } => Some(host),
        }
    }
}

impl std::fmt::Display for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Host::Exact(host) => f.write_str(host),
            Host::Pattern(suffix) => write!(f, "*{suffix}"),
        }
    }
}

/// Parses one entry of a component's origins. The error says what is wrong
/// with it, after its value: `has no scheme: …`.
pub fn parse(entry: &str) -> Result<Origin, String> {
    let entry = entry.trim();
    if entry == "*" {
        return Ok(Origin::CatchAll);
    }
    let Some((scheme, rest)) = entry.split_once("://") else {
        return Err(format!(
            "has no scheme: give it as an origin, e.g. \"https://{}\"",
            entry.trim_end_matches('/')
        ));
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "has the scheme {scheme:?}: an origin's is http or https"
        ));
    }
    if rest.contains(['/', '?', '#']) {
        return Err(format!(
            "has a path: an origin is scheme://host[:port] alone, e.g. \"{scheme}://{}\"",
            rest.split(['/', '?', '#']).next().unwrap_or_default()
        ));
    }
    if rest.contains('@') {
        return Err("has a user: an origin is scheme://host[:port] alone".to_string());
    }
    let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
        let (addr, after) = v6
            .split_once(']')
            .ok_or_else(|| "has an unclosed [ in its host".to_string())?;
        if addr.parse::<Ipv6Addr>().is_err() {
            return Err(format!(
                "has {addr:?} in brackets, which is no IPv6 address"
            ));
        }
        let port = match after.strip_prefix(':') {
            Some(port) => Some(port),
            None if after.is_empty() => None,
            None => return Err("has something after its IPv6 address".to_string()),
        };
        (Host::Exact(addr.to_ascii_lowercase()), port)
    } else {
        let (host, port) = match rest.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        };
        (host_pattern(host)?, port)
    };
    let port = match port {
        None => None,
        Some(port) => Some(
            port.parse::<u16>()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| format!("has the port {port:?}, which is no port"))?,
        ),
    };
    Ok(Origin::Origin { scheme, host, port })
}

/// A host of an origin: exact, or `*.example.com`.
fn host_pattern(host: &str) -> Result<Host, String> {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    let (pattern, labels) = match normalized.strip_prefix("*.") {
        Some(labels) => (true, labels),
        None => (false, normalized.as_str()),
    };
    let valid = !labels.is_empty()
        && labels.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    if !valid {
        return Err(format!(
            "has the host {host:?}, which is no host: give an exact one, e.g. app.example.com, \
             or a pattern of one, e.g. *.example.com"
        ));
    }
    Ok(if pattern {
        Host::Pattern(format!(".{labels}"))
    } else {
        Host::Exact(labels.to_string())
    })
}

/// Why a component's origins are unusable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{component}{}", match origin {
    Some(origin) => format!(": origin {origin:?} {problem}"),
    None => format!(" {problem}"),
})]
pub struct OriginError {
    /// Which component: `gateway "api"`, `frontend "web"`.
    pub component: String,
    /// The entry that is unusable; none when the problem is the list's.
    pub origin: Option<String>,
    pub problem: String,
}

/// Checks the origins of every gateway and frontend in `cfg`: that each has
/// some, the first of them a concrete origin (no pattern, not `"*"`); that
/// every entry is an origin, `scheme://host[:port]`, a pattern of one, or
/// for a gateway `"*"`; that at most one gateway has `"*"`; and that no
/// gateway's host is another gateway's, compared as the edge compares them.
/// A frontend's hosts are not compared: the edge routes by gateways' alone.
pub fn check_origins(cfg: &pb::RuntimeConfig) -> Result<(), OriginError> {
    let Some(resources) = cfg.infra.as_ref().and_then(|i| i.resources.as_ref()) else {
        return Ok(());
    };
    let components = resources
        .gateways
        .iter()
        .map(|g| (format!("gateway {:?}", g.encore_name), &g.origins, true))
        .chain(
            resources
                .frontends
                .iter()
                .map(|f| (format!("frontend {:?}", f.encore_name), &f.origins, false)),
        );
    // Each gateway's host claimed so far, by the gateway, and the
    // catch-all's.
    let mut claimed: BTreeMap<Host, String> = BTreeMap::new();
    let mut catch_all: Option<String> = None;
    for (component, origins, gateway) in components {
        let error = |origin: &str, problem: String| OriginError {
            component: component.clone(),
            origin: Some(origin.to_string()),
            problem,
        };
        if origins.is_empty() {
            return Err(OriginError {
                component: component.clone(),
                origin: None,
                problem: "has no origins: give its URL first, e.g. [\"https://app.example.com\"]"
                    .to_string(),
            });
        }
        // One host listed twice by the same component — for http and
        // https, say — is no conflict.
        let mut own = BTreeSet::new();
        for (i, entry) in origins.iter().enumerate() {
            let parsed = parse(entry).map_err(|problem| error(entry, problem))?;
            let host = match parsed {
                Origin::CatchAll if i == 0 => {
                    return Err(error(
                        entry,
                        "is first, where the URL goes: give the URL first, then \"*\"".to_string(),
                    ));
                }
                Origin::CatchAll if !gateway => {
                    return Err(error(
                        entry,
                        "is a gateway's alone: a frontend is never where requests matching no \
                         origin go"
                            .to_string(),
                    ));
                }
                Origin::CatchAll => {
                    if let Some(other) = &catch_all
                        && *other != component
                    {
                        return Err(error(
                            entry,
                            format!("is {other}'s already: an app has one catch-all at most"),
                        ));
                    }
                    catch_all = Some(component.clone());
                    continue;
                }
                Origin::Origin {
                    host: Host::Pattern(_),
                    ..
                } if i == 0 => {
                    return Err(error(
                        entry,
                        "is a pattern, and the first origin is the URL: give a concrete one \
                         first"
                            .to_string(),
                    ));
                }
                Origin::Origin { host, .. } => host,
            };
            if !gateway || !own.insert(host.clone()) {
                continue;
            }
            if let Some(other) = claimed.get(&host) {
                return Err(error(
                    entry,
                    format!("has the host {host}, which is {other}'s"),
                ));
            }
            claimed.insert(host, component.clone());
        }
    }
    Ok(())
}

/// Gives the gateways of a runtime config written before origins their
/// origins from what it says instead: a platform that writes `base_url` and
/// `hostnames`, as v1's runtimes read them. A gateway's `base_url` is its
/// first origin and each hostname `https://<hostname>` after it; one with no
/// hostnames was the catch-all, and is still (`*`). A gateway with origins is
/// left alone, and so is every other part of the config.
// Reads the fields origins replaced, which it is for.
#[allow(deprecated)]
pub fn fill_legacy(cfg: &mut pb::RuntimeConfig) {
    if let Some(resources) = cfg.infra.as_mut().and_then(|i| i.resources.as_mut()) {
        for gateway in &mut resources.gateways {
            if gateway.origins.is_empty() {
                gateway.origins = legacy_origins(&gateway.base_url, &gateway.hostnames);
            }
        }
    }
    let discoveries = cfg
        .deployment
        .iter_mut()
        .filter_map(|d| d.service_discovery.as_mut());
    for discovery in discoveries {
        for location in discovery.gateways.values_mut() {
            // Its base URL is the container serving it, not the gateway's.
            if location.origins.is_empty() {
                location.origins = legacy_origins("", &location.hostnames);
            }
        }
    }
}

/// The origins `base_url` and `hostnames` stood for.
///
/// `base_url` is an origin only where the gateway answers for its host, by
/// a hostname that is it or a pattern covering it, or the gateway has no
/// hostnames: a platform that gave every gateway the environment's primary
/// URL as its `base_url` routed by the hostnames alone, and the primary URL
/// is the default gateway's. Taken from every gateway's `base_url`, it would
/// be claimed by each of them, and a request for it served by whichever came
/// first. Where it is an origin it is the first, the gateway's URL; else the
/// first concrete hostname is, never a pattern.
fn legacy_origins(base_url: &str, hostnames: &[String]) -> Vec<String> {
    let hostnames: Vec<&str> = hostnames
        .iter()
        .map(|h| h.trim())
        .filter(|h| !h.is_empty())
        .collect();
    let mut origins: Vec<String> = Vec::new();
    if let Some(origin) = origin_of(base_url) {
        let host = host_of(&origin).trim_end_matches('.').to_ascii_lowercase();
        let answered = hostnames
            .iter()
            .any(|hostname| match host_pattern(hostname) {
                Ok(Host::Exact(exact)) => exact == host,
                // `*.example.com` covers any subdomain of it, not itself.
                Ok(Host::Pattern(suffix)) => host.len() > suffix.len() && host.ends_with(&suffix),
                Err(_) => false,
            });
        if hostnames.is_empty() || answered {
            origins.push(origin);
        }
    }
    // Concrete hostnames before patterns: the first origin is a URL.
    let (exact, patterns): (Vec<&str>, Vec<&str>) = hostnames
        .iter()
        .partition(|hostname| !matches!(host_pattern(hostname), Ok(Host::Pattern(_))));
    for hostname in exact.into_iter().chain(patterns) {
        let origin = format!("https://{hostname}");
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    if hostnames.is_empty() {
        origins.push("*".to_string());
    }
    origins
}

/// The host of an origin `scheme://host[:port]`, without its port.
fn host_of(origin: &str) -> &str {
    let authority = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    match authority.strip_prefix('[') {
        // An IPv6 address, `[::1]:8080`.
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    }
}

/// The `scheme://host[:port]` of `url`, if it has a scheme.
fn origin_of(url: &str) -> Option<String> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    (!scheme.is_empty() && !authority.is_empty()).then(|| format!("{scheme}://{authority}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(gateways: &[(&str, &[&str])], frontends: &[(&str, &[&str])]) -> pb::RuntimeConfig {
        let origins = |origins: &[&str]| origins.iter().map(|h| h.to_string()).collect();
        pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: gateways
                        .iter()
                        .map(|(name, list)| pb::Gateway {
                            encore_name: name.to_string(),
                            origins: origins(list),
                            ..Default::default()
                        })
                        .collect(),
                    frontends: frontends
                        .iter()
                        .map(|(name, list)| pb::Frontend {
                            encore_name: name.to_string(),
                            origins: origins(list),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn origins_parse_to_their_scheme_host_and_port() {
        let origin = |scheme: &str, host: Host, port| Origin::Origin {
            scheme: scheme.into(),
            host,
            port,
        };
        let exact = |h: &str| Host::Exact(h.into());
        assert_eq!(
            parse("https://API.Example.com."),
            Ok(origin("https", exact("api.example.com"), None))
        );
        assert_eq!(
            parse("HTTP://localhost:4000"),
            Ok(origin("http", exact("localhost"), Some(4000)))
        );
        assert_eq!(
            parse("https://*.example.com"),
            Ok(origin("https", Host::Pattern(".example.com".into()), None))
        );
        assert_eq!(
            parse("http://[::1]:8080"),
            Ok(origin("http", exact("::1"), Some(8080)))
        );
        assert_eq!(parse(" * "), Ok(Origin::CatchAll));
    }

    #[test]
    fn what_is_not_an_origin_says_why() {
        for (bad, why) in [
            (
                "app.example.com",
                "has no scheme: give it as an origin, e.g. \"https://app.example.com\"",
            ),
            ("ftp://example.com", "has the scheme \"ftp\""),
            ("https://example.com/", "has a path"),
            ("https://example.com/app", "has a path"),
            ("https://user@example.com", "has a user"),
            ("https://example.com:http", "has the port \"http\""),
            ("https://example.com:0", "has the port \"0\""),
            ("https://", "has the host \"\""),
            ("https://a.*.example.com", "has the host"),
            ("https://*", "has the host"),
            ("https://example..com", "has the host"),
            ("https://[::1", "has an unclosed ["),
            (
                "https://[nope]",
                "has \"nope\" in brackets, which is no IPv6 address",
            ),
        ] {
            let problem = parse(bad).expect_err(bad);
            assert!(problem.starts_with(why), "{bad}: {problem}");
        }
    }

    #[test]
    fn components_on_their_own_hosts_are_fine() {
        let cfg = config(
            &[
                ("api", &["https://api.example.com", "*"]),
                ("admin", &["https://admin.example.com"]),
            ],
            &[
                (
                    "web",
                    &[
                        "https://example.com",
                        "https://www.example.com",
                        "http://example.com",
                    ],
                ),
                (
                    "docs",
                    &["https://docs.example.com", "https://*.docs.example.com"],
                ),
            ],
        );
        assert_eq!(check_origins(&cfg), Ok(()));
    }

    #[test]
    fn a_component_has_origins() {
        let err = check_origins(&config(&[("api", &[])], &[])).unwrap_err();
        assert_eq!(err.origin, None);
        assert!(
            err.to_string()
                .starts_with("gateway \"api\" has no origins"),
            "{err}"
        );
        let err = check_origins(&config(&[], &[("web", &[])])).unwrap_err();
        assert!(err.to_string().starts_with("frontend \"web\""), "{err}");
    }

    #[test]
    fn the_first_origin_is_concrete() {
        for first in ["*", "https://*.example.com"] {
            let err = check_origins(&config(&[("api", &[first])], &[])).unwrap_err();
            assert_eq!(err.origin.as_deref(), Some(first));
        }
    }

    #[test]
    fn a_bare_host_is_refused_with_the_origin_to_give() {
        let err = check_origins(&config(&[("api", &["api.example.com"])], &[])).unwrap_err();
        assert_eq!(
            err.to_string(),
            "gateway \"api\": origin \"api.example.com\" has no scheme: give it as an origin, \
             e.g. \"https://api.example.com\""
        );
    }

    #[test]
    fn the_catch_all_is_one_gateways() {
        let err =
            check_origins(&config(&[], &[("web", &["https://example.com", "*"])])).unwrap_err();
        assert!(err.problem.starts_with("is a gateway's alone"), "{err}");

        let err = check_origins(&config(
            &[
                ("api", &["https://api.example.com", "*"]),
                ("admin", &["https://admin.example.com", "*"]),
            ],
            &[],
        ))
        .unwrap_err();
        assert_eq!(err.component, "gateway \"admin\"");
        assert_eq!(
            err.problem,
            "is gateway \"api\"'s already: an app has one catch-all at most"
        );
        // Listed twice by the one gateway, it is still one.
        let cfg = config(&[("api", &["https://api.example.com", "*", "*"])], &[]);
        assert_eq!(check_origins(&cfg), Ok(()));
    }

    #[test]
    fn a_host_another_gateway_has_is_refused_whatever_its_scheme_and_port() {
        let cfg = config(
            &[
                ("api", &["https://API.example.com."]),
                (
                    "admin",
                    &["https://admin.dev", "http://api.example.com:8080"],
                ),
            ],
            &[],
        );
        let err = check_origins(&cfg).unwrap_err();
        assert_eq!(
            err.to_string(),
            "gateway \"admin\": origin \"http://api.example.com:8080\" has the host \
             api.example.com, which is gateway \"api\"'s"
        );

        // The same pattern too.
        let cfg = config(
            &[
                ("api", &["https://api.example.com", "https://*.example.com"]),
                ("admin", &["https://admin.dev", "https://*.example.com"]),
            ],
            &[],
        );
        assert!(check_origins(&cfg).is_err());

        // Listed twice by one gateway, it is that gateway's alone.
        let cfg = config(
            &[("api", &["https://example.com", "http://example.com."])],
            &[],
        );
        assert_eq!(check_origins(&cfg), Ok(()));
    }

    /// A frontend's origins route nothing (gateway ADR 0008), so its hosts
    /// may be a gateway's, as a frontend a service hosts is listed at the
    /// origins of the gateways that route its service, and another
    /// frontend's.
    #[test]
    fn a_frontends_hosts_may_be_a_gateways_or_another_frontends() {
        let cfg = config(
            &[(
                "api",
                &["https://api.example.com", "https://*.example.com", "*"],
            )],
            &[
                ("web", &["https://api.example.com", "https://*.example.com"]),
                ("shop", &["http://API.example.com:8080"]),
                ("docs", &["https://docs.example.com"]),
                ("blog", &["https://docs.example.com"]),
            ],
        );
        assert_eq!(check_origins(&cfg), Ok(()));
    }

    #[test]
    fn an_exact_host_inside_a_pattern_is_no_conflict() {
        // The exact host wins.
        let cfg = config(
            &[
                ("api", &["https://api.example.com", "https://*.example.com"]),
                ("admin", &["https://admin.example.com"]),
            ],
            &[],
        );
        assert_eq!(check_origins(&cfg), Ok(()));
    }

    /// Gateways that each have the environment's primary URL as `base_url`
    /// route by their hostnames, as before: the primary URL is an origin of
    /// the one whose hostnames have it, and of no other.
    #[test]
    #[allow(deprecated)]
    fn a_base_url_another_gateway_answers_for_is_not_an_origin() {
        let gateway = |name: &str, hostnames: &[&str]| pb::Gateway {
            encore_name: name.into(),
            base_url: "https://staging-app.encr.app".into(),
            hostnames: hostnames.iter().map(|h| h.to_string()).collect(),
            ..Default::default()
        };
        let mut cfg = pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: vec![
                        gateway(
                            "admin",
                            &["admin-staging-app.encr.app", "app-abc.a.run.app"],
                        ),
                        gateway("api", &["app-abc.a.run.app", "staging-app.encr.app"]),
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        fill_legacy(&mut cfg);
        let gateways = &cfg
            .infra
            .as_ref()
            .unwrap()
            .resources
            .as_ref()
            .unwrap()
            .gateways;
        assert_eq!(
            gateways[0].origins,
            [
                "https://admin-staging-app.encr.app",
                "https://app-abc.a.run.app"
            ]
        );
        assert_eq!(
            gateways[1].origins,
            ["https://staging-app.encr.app", "https://app-abc.a.run.app"]
        );
        assert_eq!(host_of("http://[::1]:8080"), "::1");
        assert_eq!(
            host_of("https://Staging-App.encr.app:443"),
            "Staging-App.encr.app"
        );
    }

    /// A base_url a pattern hostname covers is the gateway's URL, and a
    /// pattern is never first.
    #[test]
    fn a_pattern_hostname_is_never_the_first_origin() {
        assert_eq!(
            legacy_origins("https://api.example.com", &["*.example.com".to_string()]),
            ["https://api.example.com", "https://*.example.com"]
        );
        // A pattern covers subdomains, not its own suffix.
        assert_eq!(
            legacy_origins("https://example.com", &["*.example.com".to_string()]),
            ["https://*.example.com"]
        );
        assert_eq!(
            legacy_origins(
                "https://elsewhere.example.org",
                &["*.example.com".to_string(), "api.example.com".to_string()]
            ),
            ["https://api.example.com", "https://*.example.com"]
        );
    }

    /// A config written before origins routes and names its gateways as it
    /// did: base_url first, each hostname over HTTPS, none the catch-all.
    #[test]
    #[allow(deprecated)]
    fn a_config_written_before_origins_gets_them_from_base_url_and_hostnames() {
        let mut cfg = pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: vec![
                        pb::Gateway {
                            encore_name: "api".into(),
                            base_url: "https://staging-app.encr.app/".into(),
                            hostnames: vec![
                                "staging-app.encr.app".into(),
                                "*.app.example.com".into(),
                            ],
                            ..Default::default()
                        },
                        pb::Gateway {
                            encore_name: "any".into(),
                            base_url: "http://localhost:8080".into(),
                            ..Default::default()
                        },
                        pb::Gateway {
                            encore_name: "new".into(),
                            base_url: "https://old.example.com".into(),
                            origins: vec!["https://new.example.com".into()],
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            deployment: Some(pb::Deployment {
                service_discovery: Some(pb::ServiceDiscovery {
                    gateways: [(
                        "admin".to_string(),
                        pb::service_discovery::GatewayLocation {
                            base_url: "http://10.0.0.2:8080".into(),
                            hostnames: vec!["admin-staging-app.encr.app".into()],
                            ..Default::default()
                        },
                    )]
                    .into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        fill_legacy(&mut cfg);
        let gateways = &cfg
            .infra
            .as_ref()
            .unwrap()
            .resources
            .as_ref()
            .unwrap()
            .gateways;
        assert_eq!(
            gateways[0].origins,
            ["https://staging-app.encr.app", "https://*.app.example.com"]
        );
        assert_eq!(gateways[1].origins, ["http://localhost:8080", "*"]);
        assert_eq!(gateways[2].origins, ["https://new.example.com"]);
        let discovery = cfg.deployment.unwrap().service_discovery.unwrap();
        assert_eq!(
            discovery.gateways["admin"].origins,
            ["https://admin-staging-app.encr.app"]
        );
    }
}
