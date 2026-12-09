use std::collections::{BTreeMap, HashMap};

use serde::Serialize;

use crate::encore::runtime::v1 as rt;

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeConfig {
    /// The service this process hosts: see [`hosted_service`].
    pub current_service: Option<String>,

    /// The Worker of that service this process runs: see [`hosted_worker`].
    /// `None` for the service's main process.
    pub current_worker: Option<String>,

    /// Base URLs of the services this process can reach, keyed by service
    /// name.
    pub services: HashMap<String, String>,

    /// The routes of the services this process hosts: see [`ApiRoute`].
    pub routes: Vec<ApiRoute>,
}

/// A route of a service the process hosts, as its program serves it: what
/// the API framework overlays onto its declared routes (parser ADR 0023).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApiRoute {
    /// The service the route is of.
    pub service: String,
    /// The route's path, in matchit syntax: `/users/{id}`, `/files/{*rest}`.
    pub path: String,
    /// The methods it answers, uppercase; empty for every method.
    pub methods: Vec<String>,
    /// The name of the endpoint it routes to.
    pub endpoint: String,
    /// For an endpoint written with the API framework, the method that
    /// serves it, as `<import path>.<Type>.<Method>`; empty otherwise.
    pub handler: String,
    /// Whether the endpoint is a Sensitive Endpoint, recorded as only its
    /// method, route, status and timing.
    pub sensitive: bool,
    /// For an API framework endpoint, the most bytes a request's body may
    /// hold; `null` for no limit.
    pub body_limit: Option<u64>,
    /// Effective key/value tags (domain -> service -> group -> route).
    pub tags: BTreeMap<String, String>,
    /// Gateways exposing this endpoint, sorted (from effective expose rules).
    pub exposed_on: Vec<String>,
    /// Whether the endpoint handles the raw HTTP request directly.
    pub raw: bool,
    /// Whether the endpoint is a streaming (WebSocket) endpoint.
    pub stream: bool,
}

/// The routes of every service `deployment` hosts: one service's, in a
/// service's process; every service's, under `encore test` and `encore
/// exec`. A route without an endpoint routes to nothing the program serves,
/// and is left out.
fn routes(deployment: &rt::Deployment) -> Vec<ApiRoute> {
    deployment
        .hosted_services
        .iter()
        .flat_map(|svc| {
            svc.routes.iter().filter_map(|route| {
                let endpoint = route.endpoint.as_ref()?;
                Some(ApiRoute {
                    service: svc.name.clone(),
                    path: route.path.clone(),
                    methods: route.methods.clone(),
                    endpoint: endpoint.name.clone(),
                    handler: endpoint.handler.clone(),
                    sensitive: matches!(
                        endpoint.recording,
                        Some(rt::endpoint::Recording::Sensitive(_))
                    ),
                    body_limit: endpoint.body_limit,
                    tags: endpoint.tags.clone(),
                    exposed_on: endpoint.exposed_on.clone(),
                    raw: endpoint.raw,
                    stream: endpoint.stream,
                })
            })
        })
        .collect()
}

/// The service a process hosts, which is what its service-scoped resources
/// — its own metrics, say — belong to.
///
/// A process hosts exactly one: the supervisor gives each service's process
/// the slice of the runtime config that names it alone, and `encore run` a
/// config of its own. Only a process that runs the whole app — `encore test`
/// and `encore exec` — lists every service, and so hosts none in particular;
/// like one that lists none, it has no service here.
pub fn hosted_service(deployment: &rt::Deployment) -> Option<String> {
    match deployment.hosted_services.as_slice() {
        [service] => Some(service.name.clone()),
        _ => None,
    }
}

/// The Worker of its service a process runs (parser ADR 0014): what its
/// service's slice of the runtime config names. `None` for the service's
/// main process, and for a process that hosts no one service.
pub fn hosted_worker(deployment: &rt::Deployment) -> Option<String> {
    match deployment.hosted_services.as_slice() {
        [service] => service.worker.clone().filter(|w| !w.is_empty()),
        _ => None,
    }
}

impl RuntimeConfig {
    pub fn new(rt: &rt::RuntimeConfig) -> Self {
        let deployment = rt.deployment.as_ref();
        let current_service = deployment.and_then(hosted_service);
        let current_worker = deployment.and_then(hosted_worker);
        let services = deployment
            .and_then(|d| d.service_discovery.as_ref())
            .map(|sd| {
                sd.services
                    .iter()
                    .map(|(name, loc)| (name.clone(), loc.base_url.clone()))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            current_service,
            current_worker,
            services,
            routes: deployment.map(routes).unwrap_or_default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosting(services: &[&str]) -> rt::Deployment {
        rt::Deployment {
            hosted_services: services
                .iter()
                .map(|name| rt::HostedService {
                    name: name.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn route(path: &str, endpoint: Option<rt::Endpoint>) -> rt::hosted_service::Route {
        rt::hosted_service::Route {
            path: path.into(),
            methods: vec!["GET".into()],
            endpoint,
        }
    }

    #[test]
    fn the_routes_are_those_of_the_hosted_services_with_their_handlers() {
        let mut deployment = hosting(&["users"]);
        deployment.hosted_services[0].routes = vec![
            route(
                "/users/{id}",
                Some(rt::Endpoint {
                    name: "Get".into(),
                    handler: "encore.app/users.Service.Get".into(),
                    body_limit: Some(1024),
                    recording: Some(rt::endpoint::Recording::Sensitive(rt::Sensitive {})),
                    tags: BTreeMap::from([("access".into(), "public".into())]),
                    exposed_on: vec!["api".into()],
                    raw: false,
                    stream: false,
                }),
            ),
            route(
                "/legacy",
                Some(rt::Endpoint {
                    name: "legacy".into(),
                    ..Default::default()
                }),
            ),
            // Routes to nothing the program serves.
            route("/nothing", None),
        ];
        let cfg = RuntimeConfig::new(&rt::RuntimeConfig {
            deployment: Some(deployment),
            ..Default::default()
        });
        assert_eq!(
            cfg.routes,
            [
                ApiRoute {
                    service: "users".into(),
                    path: "/users/{id}".into(),
                    methods: vec!["GET".into()],
                    endpoint: "Get".into(),
                    handler: "encore.app/users.Service.Get".into(),
                    sensitive: true,
                    body_limit: Some(1024),
                    tags: BTreeMap::from([("access".into(), "public".into())]),
                    exposed_on: vec!["api".into()],
                    raw: false,
                    stream: false,
                },
                ApiRoute {
                    service: "users".into(),
                    path: "/legacy".into(),
                    methods: vec!["GET".into()],
                    endpoint: "legacy".into(),
                    handler: String::new(),
                    sensitive: false,
                    body_limit: None,
                    tags: BTreeMap::new(),
                    exposed_on: Vec::new(),
                    raw: false,
                    stream: false,
                },
            ]
        );
        // The JSON the API framework reads (crate::ffi::api).
        assert_eq!(
            serde_json::to_value(&cfg.routes[0]).unwrap(),
            serde_json::json!({
                "service": "users",
                "path": "/users/{id}",
                "methods": ["GET"],
                "endpoint": "Get",
                "handler": "encore.app/users.Service.Get",
                "sensitive": true,
                "body_limit": 1024,
                "tags": {"access": "public"},
                "exposed_on": ["api"],
                "raw": false,
                "stream": false,
            })
        );
    }

    #[test]
    fn a_process_hosts_the_one_service_its_config_names() {
        assert_eq!(hosted_service(&hosting(&["orders"])), Some("orders".into()));
        // The whole app, for `encore test` or `encore exec`: no one service.
        assert_eq!(hosted_service(&hosting(&["orders", "users"])), None);
        assert_eq!(hosted_service(&hosting(&[])), None);
    }

    #[test]
    fn a_worker_process_runs_the_worker_its_service_s_slice_names() {
        let mut deployment = hosting(&["orders"]);
        assert_eq!(hosted_worker(&deployment), None, "the main process");
        deployment.hosted_services[0].worker = Some(String::new());
        assert_eq!(hosted_worker(&deployment), None, "the main process");
        deployment.hosted_services[0].worker = Some("fulfillment".into());
        assert_eq!(hosted_worker(&deployment), Some("fulfillment".into()));
        let cfg = RuntimeConfig::new(&rt::RuntimeConfig {
            deployment: Some(deployment),
            ..Default::default()
        });
        assert_eq!(cfg.current_service.as_deref(), Some("orders"));
        assert_eq!(cfg.current_worker.as_deref(), Some("fulfillment"));
    }
}
