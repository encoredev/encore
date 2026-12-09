//! `Cors`: the CORS policy each of the app's gateways is served with by
//! `encore run`, and how a request a page would send fares against it.
//!
//! The policies are built as the session builds them
//! ([`crate::daemon::run::cors`]), from the checkout's parse and the app
//! port the session serves on, or the one its settings give when none does.
//! The MCP server's `cors_check` tool calls the `cors_*` methods below
//! in-process.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use encore_gateway::cors::simulate::{BrowserRequest, Exchange, needs_preflight, simulate};
use encore_gateway::cors::{ALWAYS_ALLOWED_HEADERS, ALWAYS_EXPOSED_HEADERS};
use encore_gateway::csrf::{CsrfPolicy, Verdict};
use encore_lib::settings::listen;
use encore_parser::ir;

use super::{Api, status};
use crate::daemon::run::cors::{
    LocalCors, Source, frontend_cors_origins, frontend_hosts, local_cors,
};

/// The app port `encore run` takes when nothing says otherwise.
const DEFAULT_APP_PORT: u16 = 4000;

#[allow(refining_impl_trait)]
impl v3::Cors for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListCorsRequest>,
    ) -> ServiceResult<v3::ListCorsResponse> {
        Response::ok(self.cors_list(request.to_owned_message()).await?)
    }

    async fn simulate(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SimulateCorsRequest>,
    ) -> ServiceResult<v3::SimulateCorsResponse> {
        Response::ok(self.cors_simulate(request.to_owned_message()).await?)
    }
}

/// The app's gateways' local policies, and the app port they are as of.
struct Policies {
    /// By name, each with its declaration.
    gateways: Vec<(ir::Gateway, LocalCors)>,
    app_url: String,
    /// The app port the gateways are served on.
    port: u16,
    serving: bool,
    app_root: PathBuf,
}

impl Api {
    /// Every gateway's CORS policy, as `encore run` serves it.
    pub(crate) async fn cors_list(
        &self,
        request: v3::ListCorsRequest,
    ) -> Result<v3::ListCorsResponse, ConnectError> {
        let policies = self.cors_policies(&request.workspace).await?;
        Ok(v3::ListCorsResponse {
            gateways: policies
                .gateways
                .iter()
                .map(|(gw, cors)| policy_of(gw, cors, &policies.app_root))
                .collect(),
            app_url: policies.app_url,
            serving: policies.serving,
            ..Default::default()
        })
    }

    /// A request a page would send, run through a gateway's policy as a
    /// browser does.
    pub(crate) async fn cors_simulate(
        &self,
        request: v3::SimulateCorsRequest,
    ) -> Result<v3::SimulateCorsResponse, ConnectError> {
        let origin = request.origin.trim().trim_end_matches('/').to_string();
        if origin.is_empty() {
            return Err(ConnectError::invalid_argument(
                "missing origin (expected a page origin such as https://app.example.com)",
            ));
        }
        let policies = self.cors_policies(&request.workspace).await?;
        let (gateway, cors) = pick_gateway(&policies.gateways, &request.gateway)?;
        let policy = encore_gateway::cors::config(
            &cors.to_proto(),
            encore_gateway::cors::MetaHeaders::none(),
        )
        .map_err(|err| {
            ConnectError::failed_precondition(format!(
                "gateway {}'s CORS policy can't be served: {err:#}",
                gateway.name
            ))
        })?;
        let browser = BrowserRequest {
            origin,
            method: request.method,
            headers: request
                .headers
                .into_iter()
                .map(|h| (h.name, h.value))
                .collect(),
            credentials: request.credentials,
            private_network: request.private_network,
        };
        let simulation = simulate(&policy, &browser);
        // With the gateway's CORS off, the browser sends the request whatever
        // the service answers its preflight, and the gateway judges it.
        let csrf = match simulation.request {
            None if !simulation.off => Verdict::Unchecked(
                "the browser never sends it: its preflight is refused".to_string(),
            ),
            None | Some(_) => {
                let csrf =
                    CsrfPolicy::from_proto(gateway.csrf.as_ref().map(ir::Csrf::to_proto).as_ref())
                        .map_err(|err| {
                            ConnectError::failed_precondition(format!(
                                "gateway {}'s CSRF check can't be served: {err:#}",
                                gateway.name
                            ))
                        })?;
                let path = match request.path.trim() {
                    "" => "/",
                    path => path,
                };
                // As `encore run` serves the gateway: at its name on the app
                // port.
                let host = format!("{}.localhost:{}", gateway.name, policies.port);
                let verdict = encore_gateway::csrf::simulate(&csrf, &policy, &browser, path, &host)
                    .map_err(|err| ConnectError::internal(err.to_string()))?;
                // Then the service answers the preflight, which decides
                // whether the gateway ever sees the request.
                match verdict {
                    Verdict::Refused(why) if simulation.off && needs_preflight(&browser) => {
                        Verdict::Refused(format!(
                            "{why}, if the service lets the browser send it: with the gateway's \
                             CORS off, the service answers its preflight"
                        ))
                    }
                    verdict => verdict,
                }
            }
        };
        Ok(v3::SimulateCorsResponse {
            off: simulation.off,
            allowed: simulation.allowed(),
            refusal: simulation.refusal().unwrap_or_default().to_string(),
            preflight: simulation.preflight.as_ref().map(exchange_of).into(),
            request: simulation.request.as_ref().map(exchange_of).into(),
            policy: buffa::MessageField::some(policy_of(gateway, cors, &policies.app_root)),
            app_url: policies.app_url,
            serving: policies.serving,
            csrf: buffa::MessageField::some(verdict_of(csrf)),
            ..Default::default()
        })
    }

    /// The local policies of the app's gateways, as of the app port its
    /// session serves on, or, with none serving, the one `encore run` would
    /// take.
    async fn cors_policies(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
    ) -> Result<Policies, ConnectError> {
        let target = self.target(workspace)?;
        let app_root = target.app_root.clone();
        let revision = self
            .daemon
            .workspaces
            .revision(&app_root)
            .await
            .map_err(status)?;
        let served = self.daemon.workspaces.get(&app_root).and_then(|ws| {
            ws.with_state(|doc| {
                doc.exit
                    .is_none()
                    .then(|| doc.proxy_url().map(str::to_string))
                    .flatten()
            })
        });
        let serving = served.is_some();
        let (app_url, ip, port) = match served.as_deref().and_then(app_address) {
            Some((ip, port)) => (served.clone().unwrap_or_default(), ip, port),
            None => {
                let addr = configured_address(&app_root);
                let url = format!("http://{}", listen::advertised(addr));
                (url, addr.ip(), addr.port())
            }
        };

        let metadata = &revision.snapshot.output.metadata;
        let meta = revision.meta();
        let surfaces = metadata
            .frontends
            .iter()
            .map(|fe| fe.name.clone())
            .chain(frontend_hosts(Some(meta)));
        let frontend_origins = frontend_cors_origins(surfaces, port);
        let computed = |name: &str| {
            meta.data
                .resources
                .as_ref()?
                .gateways
                .get(name)?
                .cors
                .as_ref()
        };
        let mut gateways: Vec<(ir::Gateway, LocalCors)> = metadata
            .gateways
            .iter()
            .map(|gw| {
                let cors = local_cors(Some(gw), ip, computed(&gw.name), &frontend_origins);
                (gw.clone(), cors)
            })
            .collect();
        gateways.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        Ok(Policies {
            gateways,
            app_url,
            port,
            serving,
            app_root,
        })
    }
}

/// The gateway `name` names, or, unnamed, the app's only one.
fn pick_gateway<'a>(
    gateways: &'a [(ir::Gateway, LocalCors)],
    name: &str,
) -> Result<(&'a ir::Gateway, &'a LocalCors), ConnectError> {
    let names = || {
        gateways
            .iter()
            .map(|(gw, _)| gw.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let name = name.trim();
    if gateways.is_empty() {
        return Err(ConnectError::failed_precondition(
            "this app declares no gateways; its services are accessed directly through the app port",
        ));
    }
    let found = match name {
        "" if gateways.len() == 1 => gateways.first(),
        "" => {
            return Err(ConnectError::invalid_argument(format!(
                "this app has multiple gateways; specify one: {}",
                names()
            )));
        }
        name => gateways.iter().find(|(gw, _)| gw.name == name),
    };
    found.map(|(gw, cors)| (gw, cors)).ok_or_else(|| {
        ConnectError::not_found(format!(
            "gateway {name:?} not found; available gateways: {}",
            names()
        ))
    })
}

/// `cors`, `gateway`'s local policy, as the API gives it.
fn policy_of(gateway: &ir::Gateway, cors: &LocalCors, app_root: &Path) -> v3::CorsPolicy {
    let file = match &gateway.host {
        ir::GatewayHost::Service(_) => "encore.service.json",
        _ => "encore.gateway.json",
    };
    let file = Path::new(&gateway.root_dir).join(file);
    // The parse's root is the real path: `/tmp` is `/private/tmp` on macOS.
    let real_root = std::fs::canonicalize(app_root).ok();
    let file = file
        .strip_prefix(app_root)
        .ok()
        .or_else(|| file.strip_prefix(real_root.as_deref()?).ok())
        .unwrap_or(&file)
        .to_string_lossy()
        .into_owned();
    let declared = gateway.cors_policy().is_some();
    let csrf = buffa::MessageField::some(match &gateway.csrf {
        None => v3::CsrfCheck::default(),
        Some(ir::Csrf::Off) => v3::CsrfCheck {
            off: true,
            ..Default::default()
        },
        Some(ir::Csrf::On(settings)) => v3::CsrfCheck {
            off: false,
            trusted_origins: settings.trusted_origins.clone(),
            insecure_bypass_patterns: settings.insecure_bypass_patterns.clone(),
            ..Default::default()
        },
    });
    if cors.off {
        return v3::CorsPolicy {
            gateway: gateway.name.clone(),
            off: true,
            file,
            declared,
            csrf,
            ..Default::default()
        };
    }
    let always = |names: &[http::HeaderName]| -> Vec<v3::CorsEntry> {
        names
            .iter()
            .map(|name| v3::CorsEntry {
                value: name.to_string(),
                source: v3::CorsSource::CORS_SOURCE_ALWAYS.into(),
                ..Default::default()
            })
            .collect()
    };
    let with_always = |always: Vec<v3::CorsEntry>, own: &[(String, Source)]| {
        let mut entries = entries(own);
        for entry in always {
            if !entries
                .iter()
                .any(|e| e.value.eq_ignore_ascii_case(&entry.value))
            {
                entries.push(entry);
            }
        }
        entries
    };
    #[allow(clippy::borrow_interior_mutable_const)]
    let (allowed, exposed) = (
        with_always(always(&ALWAYS_ALLOWED_HEADERS), &cors.allow_headers),
        with_always(always(&ALWAYS_EXPOSED_HEADERS), &cors.expose_headers),
    );
    v3::CorsPolicy {
        gateway: gateway.name.clone(),
        off: false,
        origins_with_credentials: entries(&cors.with_credentials),
        origins_without_credentials: entries(&cors.without_credentials),
        allowed_headers: allowed,
        exposed_headers: exposed,
        private_network_access: cors.private_network,
        file,
        declared,
        csrf,
        ..Default::default()
    }
}

/// `verdict`, as the API gives it.
fn verdict_of(verdict: Verdict) -> v3::CsrfVerdict {
    use v3::CsrfOutcome::*;
    let (outcome, detail) = match verdict {
        Verdict::Unchecked(why) => (CSRF_OUTCOME_NOT_CHECKED, why),
        Verdict::TrustedOrigin => (CSRF_OUTCOME_TRUSTED_ORIGIN, String::new()),
        Verdict::AllowedByCors => (CSRF_OUTCOME_ALLOWED_BY_CORS, String::new()),
        Verdict::Exempt(pattern) => (CSRF_OUTCOME_EXEMPT, pattern),
        Verdict::Refused(why) => (CSRF_OUTCOME_REFUSED, why),
    };
    v3::CsrfVerdict {
        outcome: outcome.into(),
        detail,
        ..Default::default()
    }
}

fn entries(list: &[(String, Source)]) -> Vec<v3::CorsEntry> {
    list.iter()
        .map(|(value, source)| {
            let (source, frontend) = match source {
                Source::Declared => (v3::CorsSource::CORS_SOURCE_DECLARED, ""),
                Source::Local => (v3::CorsSource::CORS_SOURCE_LOCAL, ""),
                Source::Frontend(name) => (v3::CorsSource::CORS_SOURCE_FRONTEND, name.as_str()),
                Source::Run => (v3::CorsSource::CORS_SOURCE_RUN, ""),
                Source::Default => (v3::CorsSource::CORS_SOURCE_DEFAULT, ""),
                Source::Endpoints => (v3::CorsSource::CORS_SOURCE_ENDPOINTS, ""),
            };
            v3::CorsEntry {
                value: value.clone(),
                source: source.into(),
                frontend: frontend.to_string(),
                ..Default::default()
            }
        })
        .collect()
}

fn exchange_of(exchange: &Exchange) -> v3::CorsExchange {
    let headers = |list: &[(String, String)]| {
        list.iter()
            .map(|(name, value)| v3::HttpHeader {
                name: name.clone(),
                value: value.clone(),
                ..Default::default()
            })
            .collect()
    };
    v3::CorsExchange {
        method: exchange.method.clone(),
        request_headers: headers(&exchange.request_headers),
        response_headers: headers(&exchange.response_headers),
        refusal: exchange.refusal.clone().unwrap_or_default(),
        ..Default::default()
    }
}

/// The interface and port of `url`, the app port's: loopback for a host
/// that is no IP literal.
fn app_address(url: &str) -> Option<(IpAddr, u16)> {
    let url = url::Url::parse(url).ok()?;
    let port = url.port_or_known_default()?;
    let ip = match url.host()? {
        url::Host::Ipv4(ip) => IpAddr::V4(ip),
        url::Host::Ipv6(ip) => IpAddr::V6(ip),
        url::Host::Domain(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
    };
    Some((ip, port))
}

/// Where the app port of a session opened now binds, as the run resolves
/// the app's settings (`run.listen`, a host name looked up): loopback and
/// 4000 unless they say.
fn configured_address(app_root: &Path) -> SocketAddr {
    let fallback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_APP_PORT);
    let Some(configured) = encore_lib::settings::ResolvedSettings::for_app(app_root)
        .ok()
        .and_then(|settings| settings.run_listen().ok())
    else {
        return fallback;
    };
    match listen::resolve(&configured, None, None) {
        Ok(addr) if addr.port() == 0 => SocketAddr::new(addr.ip(), DEFAULT_APP_PORT),
        Ok(addr) => addr,
        Err(_) => fallback,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With no session, the app port is where `run.listen` binds, a host
    /// name looked up as the run looks it up.
    #[test]
    fn the_configured_app_port_is_resolved_as_the_run_resolves_it() {
        let app = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(app.path().join(".encore")).unwrap();
        std::fs::write(
            app.path().join(".encore/settings.toml"),
            "[run]\nlisten = \"localhost:4100\"\n",
        )
        .unwrap();
        let addr = configured_address(app.path());
        assert_eq!(addr.port(), 4100, "{addr}");
        assert!(addr.ip().is_loopback(), "{addr}");
    }
}
