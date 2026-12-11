use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use anyhow::Context;

use crate::api::auth::{LocalAuthHandler, RemoteAuthHandler};
use crate::api::call::ServiceRegistry;
use crate::api::gateway::Gateway;
use crate::api::http_server::HttpServer;
use crate::api::paths::Pather;
use crate::api::reqauth::platform;
use crate::api::schema::encoding::EncodingConfig;
use crate::api::schema::JSONPayload;
use crate::api::{
    auth, cors, encore_routes, endpoints_from_meta, jsonschema, paths, reqauth, server, APIResult,
    Endpoint, ToResponse,
};
use crate::encore::parser::meta::v1 as meta;
use crate::encore::runtime::v1 as runtime;
use crate::trace::Tracer;
use crate::{api, metrics, model, pubsub, secrets, EncoreName, EndpointName, Hosted};

use super::encore_routes::healthz;
use super::websocket_client::WebSocketClient;
use super::{PValues, ResponsePayload};

pub struct ManagerConfig<'a> {
    pub meta: &'a meta::Data,
    pub environment: &'a runtime::Environment,
    pub gateways: Vec<runtime::Gateway>,
    pub hosted_services: Vec<runtime::HostedService>,
    pub hosted_gateway_rids: Vec<String>,
    pub svc_auth_methods: Vec<runtime::ServiceAuth>,
    pub deploy_id: String,
    pub egress_readiness: Option<runtime::EgressReadiness>,
    pub platform: &'a runtime::EncorePlatform,
    pub secrets: &'a secrets::Manager,
    pub service_discovery: runtime::ServiceDiscovery,
    pub http_client: reqwest::Client,
    pub tracer: Tracer,
    pub platform_validator: Arc<platform::RequestValidator>,
    pub pubsub_push_registry: pubsub::PushHandlerRegistry,
    pub runtime: tokio::runtime::Handle,
    pub testing: bool,
    pub proxied_push_subs: HashMap<String, super::gateway::ProxiedPushSub>,
    pub metrics: &'a metrics::Manager,
}

pub struct Manager {
    gateway_listen_addr: Option<String>,
    api_listener: Mutex<Option<std::net::TcpListener>>,
    service_registry: Arc<ServiceRegistry>,
    healthz: healthz::Handler,
    pubsub_push_registry: pubsub::PushHandlerRegistry,

    api_server: Option<server::Server>,
    runtime: tokio::runtime::Handle,

    gateways: HashMap<EncoreName, Gateway>,
    testing: bool,
    metrics: metrics::Manager,
}

impl ManagerConfig<'_> {
    pub fn build(mut self) -> anyhow::Result<Manager> {
        let gateway_listen_addr = if !self.hosted_gateway_rids.is_empty() {
            // We have a gateway. Have the gateway listen on the provided listen_addr.
            Some(listen_addr())
        } else {
            None
        };

        let api_listener = if !self.hosted_services.is_empty() {
            // If we already have a gateway, it's listening on the externally provided listen addr.
            // Use a random local port in that case.
            let addr = if gateway_listen_addr.is_some() {
                "127.0.0.1:0".to_string()
            } else {
                listen_addr()
            };
            let ln = std::net::TcpListener::bind(addr).context("unable to bind to port")?;
            Some(ln)
        } else {
            None
        };

        // Get the local address for use by the service registry
        // for calling services hosted by this instance.
        let own_api_address = match api_listener {
            None => None,
            Some(ref ln) => {
                let addr = ln
                    .local_addr()
                    .context("unable to determine listen address")?;
                Some(addr)
            }
        };

        let healthz_handler = encore_routes::healthz::Handler {
            app_revision: self.meta.app_revision.clone(),
            // Remove the "roll_" prefix from the deploy_id.
            deploy_id: self
                .deploy_id
                .strip_prefix("roll_")
                .unwrap_or(&self.deploy_id)
                .to_string(),
            app_slug: self.environment.app_slug.clone(),
            env_name: self.environment.env_name.clone(),
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            egress: encore_routes::healthz::EgressCheck::from_config(
                self.egress_readiness.as_ref(),
            ),
        };

        let hosted_services = Hosted::from_iter(self.hosted_services.into_iter().map(|s| s.name));
        let (endpoints, hosted_endpoints) = endpoints_from_meta(self.meta, &hosted_services)
            .context("unable to compute endpoints descriptions")?;

        let inbound_svc_auth = {
            let mut entries = Vec::with_capacity(self.svc_auth_methods.len());
            for auth in self.svc_auth_methods.drain(..) {
                let auth_method =
                    reqauth::service_auth_method(self.secrets, self.environment, auth)
                        .context("unable to initialize service auth method")?;
                entries.push(auth_method);
            }
            entries
        };

        let service_registry = ServiceRegistry::new(
            self.secrets,
            endpoints.clone(),
            self.environment,
            self.service_discovery,
            own_api_address
                .as_ref()
                .map(|addr| addr.to_string())
                .as_deref(),
            &inbound_svc_auth,
            &hosted_services,
            self.deploy_id.clone(),
            self.http_client.clone(),
            self.tracer.clone(),
        )
        .context("unable to create service registry")?;
        let service_registry = Arc::new(service_registry);

        let gateways_by_rid: HashMap<String, runtime::Gateway> =
            HashMap::from_iter(self.gateways.drain(..).map(|gw| (gw.rid.clone(), gw)));

        let hosted_gateways: HashMap<&str, &runtime::Gateway> =
            HashMap::from_iter(self.hosted_gateway_rids.iter().filter_map(|rid| {
                gateways_by_rid
                    .get(rid)
                    .map(|gw| (gw.encore_name.as_str(), gw))
            }));
        let mut gateways = HashMap::new();
        let routes = paths::compute(endpoints.values().map(|ep| RoutePerService(ep.to_owned())));

        let mut auth_data_schemas = HashMap::new();
        for gw in &self.meta.gateways {
            let Some(gw_cfg) = hosted_gateways.get(gw.encore_name.as_str()) else {
                continue;
            };
            let Some(cors_cfg) = &gw_cfg.cors else {
                anyhow::bail!("missing CORS configuration for gateway {}", gw.encore_name);
            };

            let auth_handler = build_auth_handler(
                self.meta,
                gw,
                &service_registry,
                self.http_client.clone(),
                self.tracer.clone(),
                self.metrics.registry(),
            )
            .context("unable to build authenticator")?;

            let meta_headers = cors::MetaHeaders::from_schema(&endpoints, auth_handler.as_ref());
            let cors_config = cors::config(cors_cfg, meta_headers)
                .context("failed to parse CORS configuration")?;

            auth_data_schemas.insert(
                gw.encore_name.clone(),
                auth_handler.as_ref().map(|ah| ah.auth_data().clone()),
            );

            gateways.insert(
                gw.encore_name.clone().into(),
                Gateway::new(
                    gw.encore_name.clone().into(),
                    service_registry.clone(),
                    routes.clone(),
                    auth_handler,
                    cors_config,
                    healthz_handler.clone(),
                    own_api_address,
                    self.proxied_push_subs.clone(),
                    self.tracer.clone(),
                    inbound_svc_auth.clone(),
                )
                .context("couldn't create gateway")?,
            );
        }

        let api_server = if !hosted_services.is_empty() {
            let server = server::Server::new(
                endpoints.clone(),
                hosted_endpoints,
                self.platform_validator,
                inbound_svc_auth,
                self.tracer.clone(),
                auth_data_schemas,
                Arc::clone(self.metrics.registry()),
                crate::meta::static_asset_etag(self.meta),
            )
            .context("unable to create API server")?;
            Some(server)
        } else {
            None
        };

        Ok(Manager {
            gateway_listen_addr,
            api_listener: Mutex::new(api_listener),
            service_registry,
            api_server,
            gateways,
            pubsub_push_registry: self.pubsub_push_registry,
            runtime: self.runtime,
            healthz: healthz_handler,
            testing: self.testing,
            metrics: self.metrics.clone(),
        })
    }
}

#[derive(Debug)]
struct RoutePerService(Arc<Endpoint>);

impl Pather for RoutePerService {
    type Key = EncoreName;
    type Value = Arc<Endpoint>;

    fn key(&self) -> Self::Key {
        self.0.name.service().into()
    }
    fn value(&self) -> Self::Value {
        self.0.clone()
    }
    fn path(&self) -> &meta::Path {
        &self.0.path
    }
}

fn build_auth_handler(
    meta: &meta::Data,
    gw: &meta::Gateway,
    service_registry: &ServiceRegistry,
    http_client: reqwest::Client,
    tracer: Tracer,
    metrics_registry: &Arc<metrics::Registry>,
) -> anyhow::Result<Option<auth::Authenticator>> {
    let Some(explicit) = &gw.explicit else {
        return Ok(None);
    };
    let Some(auth) = &explicit.auth_handler else {
        return Ok(None);
    };

    let auth_params = auth.params.as_ref().context("missing auth params")?;
    let mut builder = jsonschema::Builder::new(meta);
    let schema = {
        let mut cfg = EncodingConfig {
            meta,
            registry_builder: &mut builder,
            default_loc: None,
            rpc_path: None,
            supports_body: false,
            supports_query: true,
            supports_header: true,
            supports_path: false,
            supports_http_status: false,
        };

        cfg.compute(auth_params)
            .context("unable to compute auth handler schema")?
    };

    let auth_data_schema_idx =
        builder.register_type(auth.auth_data.as_ref().context("missing auth data")?)?;

    let registry = builder.build();
    let schema = schema
        .build(&registry)
        .context("unable to build auth handler schema")?;

    // let is_local = hosted_services.contains(&explicit.service_name);
    let is_local = true;
    let name = EndpointName::new(explicit.service_name.clone(), auth.name.clone());
    let requests_total =
        metrics::requests_total_counter(metrics_registry, &explicit.service_name, &auth.name);

    let auth_data = registry.schema(auth_data_schema_idx);
    let auth_handler = if is_local {
        auth::Authenticator::local(
            schema.clone(),
            auth_data,
            LocalAuthHandler {
                name,
                schema,
                handler: Default::default(),
                tracer,
                requests_total,
            },
        )?
    } else {
        auth::Authenticator::remote(
            schema,
            auth_data.clone(),
            RemoteAuthHandler::new(name, service_registry, http_client, auth_data, tracer)?,
        )?
    };

    Ok(Some(auth_handler))
}

impl Manager {
    pub fn gateway(&self, name: &EncoreName) -> Option<&Gateway> {
        self.gateways.get(name)
    }

    pub fn server(&self) -> Option<&server::Server> {
        self.api_server.as_ref()
    }

    pub fn call(
        &self,
        target: EndpointName,
        data: JSONPayload,
        source: Option<Arc<model::Request>>,
        opts: Option<CallOpts>,
    ) -> impl Future<Output = APIResult<ResponsePayload>> + 'static {
        self.service_registry.api_call(target, data, source, opts)
    }

    pub fn endpoints(&self) -> &api::EndpointMap {
        self.service_registry.endpoints()
    }

    pub fn metrics_registry(&self) -> &Arc<metrics::Registry> {
        self.metrics.registry()
    }

    pub fn stream(
        &self,
        endpoint_name: EndpointName,
        data: JSONPayload,
        source: Option<Arc<model::Request>>,
        opts: Option<api::CallOpts>,
    ) -> impl Future<Output = APIResult<WebSocketClient>> + 'static {
        self.service_registry
            .connect_stream(endpoint_name, data, source, opts)
    }

    /// Starts serving the API.
    pub fn start_serving(
        &self,
        shutdown: crate::shutdown::ShutdownHandle,
    ) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let api = self.api_server.as_ref().map(|srv| srv.router());

        async fn fallback(
            req: axum::http::Request<axum::body::Body>,
        ) -> axum::response::Response<axum::body::Body> {
            api::Error {
                code: api::ErrCode::NotFound,
                message: "endpoint not found".to_string(),
                internal_message: Some(format!("no such endpoint exists: {}", req.uri().path())),
                stack: None,
                details: None,
            }
            .to_response(None)
        }

        let encore_routes = encore_routes::Desc {
            healthz: self.healthz.clone(),
            push_registry: self.pubsub_push_registry.clone(),
        }
        .router();

        let fallback = axum::Router::new().fallback(fallback);
        let server = HttpServer::new(encore_routes, api, fallback);

        let api_listener = self.api_listener.lock().unwrap().take();
        let gateway_listener = self.gateway_listen_addr.clone();

        // TODO handle multiple gateways
        let gateway = self.gateways.values().next().cloned();
        let testing = self.testing;

        // Check the container's egress, which healthz waits on, if asked to.
        if let Some(egress) = self.healthz.egress.clone() {
            self.runtime.spawn(egress.run());
        }

        // Wire up the healthz shutdown flag.
        let shutting_down = self.healthz.shutting_down.clone();
        {
            let shutdown = shutdown.clone();
            self.runtime.spawn(async move {
                shutdown.cancelled().await;
                shutting_down.store(true, std::sync::atomic::Ordering::Relaxed);
            });
        }

        self.runtime.spawn(async move {
            // Fires if either server exits before shutdown (error/panic).
            // Each task holds a drop guard so the token fires even on panic.
            let server_exited = tokio_util::sync::CancellationToken::new();

            // Start the gateway (Pingora). On shutdown it stops accepting
            // connections and waits for in-flight proxy requests to drain.
            let gateway_handle = match (gateway, gateway_listener) {
                (Some(gw), Some(ln)) if !testing => {
                    log::debug!(addr=&ln; "gateway listening for incoming requests");
                    let gw_shutdown = shutdown.clone();
                    let guard = server_exited.clone().drop_guard();
                    Some(tokio::spawn(async move {
                        let _guard = guard;
                        if let Err(err) = gw.serve(&ln, gw_shutdown).await {
                            log::error!("api gateway failed: {:?}", err);
                        }
                    }))
                }
                (Some(_), None) => {
                    ::log::error!("internal encore error: misconfigured api gateway (missing listener), skipping");
                    None
                }
                (None, Some(_)) => {
                    ::log::error!("internal encore error: misconfigured api gateway (missing gateway config), skipping");
                    None
                }
                _ => None,
            };

            // Start the API server (axum) with graceful shutdown.
            // The shutdown signal depends on whether there's a gateway:
            // - With gateway: shut down after gateway finishes draining,
            //   since the gateway proxies to the API server.
            // - Without gateway: shut down directly on the global signal.
            let api_shutdown = tokio_util::sync::CancellationToken::new();
            let api_handle = match api_listener {
                Some(ln) => {
                    let addr = ln.local_addr().map(|addr| addr.to_string()).unwrap_or_default();
                    log::debug!(addr = addr; "api server listening for incoming requests");

                    ln.set_nonblocking(true)
                        .context("unable to set nonblocking")?;
                    let axum_listener = tokio::net::TcpListener::from_std(ln)
                        .context("unable to convert listener to tokio")?;
                    let signal = api_shutdown.clone();
                    let guard = server_exited.clone().drop_guard();
                    Some(tokio::spawn(async move {
                        let _guard = guard;
                        axum::serve(axum_listener, server)
                            .with_graceful_shutdown(signal.cancelled_owned())
                            .await
                            .inspect_err(|err| log::error!("api server failed: {:?}", err))
                            .ok();
                    }))
                }
                None => None,
            };


            if gateway_handle.is_none() && api_handle.is_none() {
                ::log::debug!("no api server or gateway to serve");
                return Ok(());
            }

            // Wait for shutdown signal, or for either server to exit unexpectedly.
            // Biased so shutdown always takes priority if both fire simultaneously.
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => {}
                _ = server_exited.cancelled() => {
                    // A server exited before shutdown. Check which one and
                    // extract the error/panic details.
                    if let Some(h) = gateway_handle {
                        if h.is_finished() {
                            if let Err(err) = h.await {
                                anyhow::bail!("gateway failed: {err:?}");
                            }
                            anyhow::bail!("gateway exited unexpectedly");
                        }
                    }
                    if let Some(h) = api_handle {
                        if h.is_finished() {
                            if let Err(err) = h.await {
                                anyhow::bail!("api server failed: {err:?}");
                            }
                            anyhow::bail!("api server exited unexpectedly");
                        }
                    }
                    anyhow::bail!("server exited unexpectedly");
                }
            }

            // Drain in order: gateway first (it proxies to the API server),
            // then API server.
            if let Some(h) = gateway_handle {
                let _ = h.await;
            }
            api_shutdown.cancel();
            if let Some(h) = api_handle {
                let _ = h.await;
            }

            Ok(())
        })
    }
}

fn listen_addr() -> String {
    if let Ok(addr) = std::env::var("ENCORE_LISTEN_ADDR") {
        return addr;
    }
    if let Ok(port) = std::env::var("PORT") {
        return format!("0.0.0.0:{port}");
    }
    "0.0.0.0:8080".to_string()
}

#[derive(Debug)]
pub struct CallOpts {
    pub auth: Option<AuthOpts>,
}

#[derive(Debug)]
pub struct AuthOpts {
    pub data: PValues,
    pub user_id: String,
}
