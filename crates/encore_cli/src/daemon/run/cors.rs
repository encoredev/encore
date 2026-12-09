//! The CORS policy a gateway is served with by a local run, and where each
//! of its origins and headers comes from ([`local_cors`]): what the run's
//! gateways are served with ([`gateway_cors`]), and what the API's
//! `Cors` service shows and simulates requests against.

use std::collections::{BTreeMap, BTreeSet};

use encore_lib::runtimepb::gateway::{
    Cors, CorsAllowedOrigins, cors::AllowedOriginsWithCredentials,
};
use encore_parser::ir;

/// Where an origin or a header of a gateway's local policy comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    /// The policy the gateway declares.
    Declared,
    /// Its `local` settings, which replace what they name in a local run.
    Local,
    /// The frontend so named, which lists the gateway in its `gateways`,
    /// at its origin on the app port.
    Frontend(String),
    /// The run's own origins: loopback, and the interface it listens on.
    Run,
    /// What a gateway that declares no policy is served with.
    Default,
    /// The endpoints exposed on the gateway, whose headers it allows and
    /// exposes.
    Endpoints,
}

/// A gateway's CORS policy in a local run, each origin and header with where
/// it comes from (see [`local_cors`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct LocalCors {
    /// The app turns the gateway's CORS off: its services answer for it.
    pub off: bool,
    pub with_credentials: Vec<(String, Source)>,
    /// `*` among them allows any.
    pub without_credentials: Vec<(String, Source)>,
    /// Beyond those every policy allows; `*` allows any.
    pub allow_headers: Vec<(String, Source)>,
    /// Beyond those every policy exposes; `*` exposes any.
    pub expose_headers: Vec<(String, Source)>,
    pub private_network: bool,
}

impl LocalCors {
    /// The policy as the gateway takes it.
    pub(crate) fn to_proto(&self) -> Cors {
        if self.off {
            return Cors {
                disabled: true,
                ..Default::default()
            };
        }
        let names = |list: &[(String, Source)]| list.iter().map(|(v, _)| v.clone()).collect();
        Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: Some(AllowedOriginsWithCredentials::AllowedOrigins(
                CorsAllowedOrigins {
                    allowed_origins: names(&self.with_credentials),
                },
            )),
            allowed_origins_without_credentials: Some(CorsAllowedOrigins {
                allowed_origins: names(&self.without_credentials),
            }),
            extra_allowed_headers: names(&self.allow_headers),
            extra_exposed_headers: names(&self.expose_headers),
            allow_private_network_access: self.private_network,
        }
    }
}

/// The CORS policy `gateway` is served with locally: the one it declares,
/// with its `local` settings in place of what they replace, or for one that
/// declares none, the default policy. Either way, credentials are allowed
/// from the run's own origins too (see [`run_origins`]), where a frontend dev
/// server or a page served by the app itself is, and from those of the
/// frontends it allows (parser ADR 0020), exactly, as `frontend_origins`
/// gives them by name: its name on the app port, which is the session's and
/// every client's (workspace ADR 0009), and its fallback, a `localhost`
/// origin, which the run's own origins cover besides. One whose CORS the app
/// turns off is served with it off.
///
/// Origins without credentials are any unless listed, as on Encore Cloud.
/// Private network access is off unless `local` turns it on: it is what keeps
/// a public page from reaching a gateway on this machine. A gateway that
/// declares no policy allows and exposes any header, as it always has
/// locally: which origins may send credentials is what keeps it safe.
///
/// `computed` is the gateway's policy as the app's metadata has it, whose
/// headers of the endpoints exposed on the gateway are allowed and exposed
/// besides the declared ones, as the policy says to.
pub(crate) fn gateway_cors(
    gateway: Option<&ir::Gateway>,
    listen_ip: std::net::IpAddr,
    computed: Option<&encore_lib::metapb::GatewayCors>,
    frontend_origins: &BTreeMap<String, Vec<String>>,
) -> Cors {
    local_cors(gateway, listen_ip, computed, frontend_origins).to_proto()
}

/// [`gateway_cors`], each origin and header with where it comes from.
pub(crate) fn local_cors(
    gateway: Option<&ir::Gateway>,
    listen_ip: std::net::IpAddr,
    computed: Option<&encore_lib::metapb::GatewayCors>,
    frontend_origins: &BTreeMap<String, Vec<String>>,
) -> LocalCors {
    if gateway.is_some_and(ir::Gateway::cors_off) {
        return LocalCors {
            off: true,
            ..Default::default()
        };
    }
    let declared = gateway.and_then(ir::Gateway::cors_policy);
    let any_header = vec!["*".to_string()];
    let default = ir::GatewayCors {
        allow_headers: any_header.clone(),
        expose_headers: any_header,
        ..Default::default()
    };
    let (cors, own) = match declared {
        Some(cors) => (cors, Source::Declared),
        None => (&default, Source::Default),
    };
    let sourced = |list: Vec<String>, source: &Source| -> Vec<(String, Source)> {
        list.into_iter().map(|v| (v, source.clone())).collect()
    };
    let local = cors.local.clone().unwrap_or_default();
    let without = match (
        local.allow_origins_without_credentials,
        cors.allow_origins_without_credentials.clone(),
    ) {
        (Some(local), _) => sourced(local, &Source::Local),
        (None, Some(declared)) => sourced(declared, &own),
        (None, None) => vec![("*".to_string(), Source::Default)],
    };
    let mut with = match local.allow_origins_with_credentials {
        Some(local) => sourced(local, &Source::Local),
        None => sourced(cors.allow_origins_with_credentials.clone(), &own),
    };
    // Every frontend listing the gateway, at its origins here, as deployed.
    for name in gateway
        .map(|gw| gw.frontends.as_slice())
        .unwrap_or_default()
    {
        for origin in frontend_origins.get(name).into_iter().flatten() {
            if !with.iter().any(|(o, _)| o == origin) {
                with.push((origin.clone(), Source::Frontend(name.clone())));
            }
        }
    }
    with.extend(sourced(run_origins(listen_ip), &Source::Run));
    LocalCors {
        off: false,
        with_credentials: with,
        without_credentials: without,
        allow_headers: union(
            sourced(cors.allow_headers.clone(), &own),
            computed.map(|c| c.static_allowed_headers.as_slice()),
        ),
        expose_headers: union(
            sourced(cors.expose_headers.clone(), &own),
            computed.map(|c| c.static_exposed_headers.as_slice()),
        ),
        private_network: local.allow_private_network_access,
    }
}

/// `declared`, then those of `computed` it doesn't have, as the endpoints'.
fn union(
    mut declared: Vec<(String, Source)>,
    computed: Option<&[String]>,
) -> Vec<(String, Source)> {
    for header in computed.unwrap_or_default() {
        if !declared.iter().any(|(h, _)| h.eq_ignore_ascii_case(header)) {
            declared.push((header.clone(), Source::Endpoints));
        }
    }
    declared
}

/// The origins a local run's own pages are served from, over HTTP or HTTPS
/// on any port: loopback, and the interface the run listens on when it
/// names one. A frontend's dev server and the app's own pages are there,
/// where no other site is.
pub(crate) fn run_origins(listen_ip: std::net::IpAddr) -> Vec<String> {
    let mut hosts = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "[::1]".to_string(),
    ];
    if !listen_ip.is_loopback() && !listen_ip.is_unspecified() {
        hosts.push(match listen_ip {
            std::net::IpAddr::V4(ip) => ip.to_string(),
            std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        });
    }
    let mut origins = Vec::new();
    for host in hosts {
        for scheme in ["http", "https"] {
            origins.push(format!("{scheme}://{host}"));
            origins.push(format!("{scheme}://{host}:*"));
        }
    }
    origins
}

/// The URL the web surface or gateway `name` has on the app port `port`.
pub(crate) fn named_url(name: &str, port: u16) -> String {
    format!("http://{name}.localhost:{port}")
}

/// The origins a gateway allowing a web surface allows it at, by name: its
/// name on the app port `port`, for each of `surfaces`. Its front is a
/// `localhost` origin, which every local gateway allows on any port
/// ([`run_origins`]).
pub(crate) fn frontend_cors_origins(
    surfaces: impl IntoIterator<Item = String>,
    port: u16,
) -> BTreeMap<String, Vec<String>> {
    surfaces
        .into_iter()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .map(|name| {
            let url = named_url(&name, port);
            (name, vec![url])
        })
        .collect()
}

/// The services of `meta` that host a frontend.
pub(crate) fn frontend_hosts(meta: Option<&encore_parser::AppProto>) -> Vec<String> {
    meta.and_then(|m| m.data.resources.as_ref())
        .map(|r| {
            r.frontends
                .values()
                .filter_map(|f| match f.host.as_ref() {
                    Some(encore_lib::metapb::frontend::Host::Service(name)) => Some(name.clone()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}
