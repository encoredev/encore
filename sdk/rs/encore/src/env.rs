//! Metadata about the running application — its environment, build and
//! deployment — and about the services, gateways and frontends it reaches.
//!
//! ```no_run
//! let md = encore::env::app_meta();
//! if md.environment.r#type == encore::env::EnvironmentType::Production {
//!     // ...
//! }
//! ```
//!
//! # Components
//!
//! [`service`], [`gateway`] and [`frontend`] look up a service, gateway or
//! frontend of the app by name, with the URL it is reached at in the current
//! environment (without a trailing slash):
//!
//! ```no_run
//! use encore::env;
//!
//! # let token = "t";
//! let callback = format!("{}/webhooks/stripe", env::gateway("api").url);
//! let reset = format!("{}/reset?token={token}", env::frontend("web").url);
//! ```
//!
//! To call another service, use a [`ServiceClient`](crate::clients::ServiceClient)
//! rather than building requests to [`service`]'s URL yourself.
//!
//! Looking up a component records a dependency from the calling service on
//! that component, which is what makes Encore give the service its URL.
//! Because Encore parses these dependencies statically, pass the component's
//! declared name as a string literal, call the function directly (rather than
//! through a function pointer), and make the call inside a service. What it
//! returns can be used freely.

use std::collections::HashMap;
use std::sync::OnceLock;

use encore_sdk_core::meta::Components;
pub use encore_sdk_core::meta::{
    AppMeta, BuildMeta, CloudProvider, DeployMeta, EnvironmentMeta, EnvironmentType, FrontendMeta,
    GatewayMeta, HostedService,
};

/// An environment set expression selecting a subset of environments, such as
/// `"production"`, `"production | development"`, `"production & cloud(aws)"`,
/// `"production | name(staging)"`, or `"deployed ~ preview"`.
///
/// Parsed and validated statically by Encore at compile time.
pub type EnvSet = &'static str;

/// All production environments (`"production"`).
pub const PRODUCTION: EnvSet = "production";
/// All long-lived cloud development environments (`"development"`).
pub const DEVELOPMENT: EnvSet = "development";
/// All ephemeral / PR preview environments (`"preview"`).
pub const PREVIEW: EnvSet = "preview";
/// Local development (`"local"`).
pub const LOCAL: EnvSet = "local";
/// Automated test environments (`"test"`).
pub const TEST: EnvSet = "test";
/// All cloud-deployed environments: production, development, and preview (`"deployed"`).
pub const DEPLOYED: EnvSet = "deployed";
/// Every environment (`"all"`).
pub const ALL: EnvSet = "all";
/// No environments (`"none"`).
pub const NONE: EnvSet = "none";

/// Returns metadata about the running Encore application.
///
/// This is computed once when the runtime initializes (on first use of any
/// Encore resource), so repeated calls are inexpensive.
pub fn app_meta() -> &'static AppMeta {
    crate::runtime::core().app_meta()
}

/// A service of the application, as [`service`] returns it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ServiceMeta {
    /// The name of the service, as declared by the application.
    pub name: String,

    /// The base URL the service is called at, without a trailing slash (so
    /// paths can be appended directly, e.g. `{url}/users/42`).
    pub url: String,
}

/// Returns the service named `service`, with the base URL it is called at.
///
/// Requests to its URL made with a
/// [`ServiceClient`](crate::clients::ServiceClient) or through
/// [`PropagateLayer`](crate::clients::PropagateLayer) carry the caller's trace
/// and Request Context.
///
/// # Panics
///
/// Panics if the runtime has no base URL configured for `service` — either
/// because no service with that name exists or because the process was started
/// without Encore service discovery (such as a plain `cargo test`).
pub fn service(service: &str) -> &'static ServiceMeta {
    find_service(service).unwrap_or_else(|| panic!("{}", crate::clients::unknown_service(service)))
}

/// The service named `name`, as [`service`] returns it, and `None` where that
/// panics. Records the service's origin as one of the app's services', which
/// Request Context is sent to.
pub(crate) fn find_service(name: &str) -> Option<&'static ServiceMeta> {
    static SERVICES: OnceLock<HashMap<String, ServiceMeta>> = OnceLock::new();
    let services = SERVICES.get_or_init(|| {
        crate::runtime::core()
            .runtime_config()
            .services
            .iter()
            .map(|(name, url)| {
                let meta = ServiceMeta {
                    name: name.clone(),
                    url: url.trim_end_matches('/').to_string(),
                };
                (name.clone(), meta)
            })
            .collect()
    });
    let found = services.get(name)?;
    crate::clients::register(&found.url);
    Some(found)
}

/// Returns the API gateway named `gateway`, with the URL it is reached at in
/// the current environment and every origin it serves.
///
/// Its `url` is the first of its origins, without a trailing slash (so paths
/// can be appended directly, e.g. `{url}/webhooks/stripe`). `gateway` must
/// match the exact name declared in `encore.gateway.json` or the hosting
/// service (for example, `public_api` does not match `public-api`).
///
/// # Panics
///
/// Panics if no URL is configured for `gateway` — either because the app has no
/// gateway with that name or because the environment provides no origins for it.
pub fn gateway(gateway: &str) -> &'static GatewayMeta {
    let Some(gw) = components().gateway(gateway) else {
        panic!(
            "encore: no URL configured for gateway {gateway:?}: the app has no gateway with that name"
        )
    };
    if gw.url.is_empty() {
        panic!(
            "encore: no URL configured for gateway {gateway:?}: this environment provides no origins for it"
        )
    }
    gw
}

/// Returns the frontend named `frontend`, with the URL it is reached at in the
/// current environment and every origin it serves.
///
/// Its `url` is the first of its origins, without a trailing slash (so paths
/// can be appended directly, e.g. `{url}/reset`). `frontend` must match the
/// exact name declared in `encore.frontend.json` or the hosting service (for
/// example, `web_app` does not match `web-app`).
///
/// # Panics
///
/// Panics if no URL is configured for `frontend` — either because the app has
/// no frontend with that name, or because the environment provides no origins
/// for it.
pub fn frontend(frontend: &str) -> &'static FrontendMeta {
    components()
        .frontend(frontend)
        .filter(|fe| !fe.url.is_empty())
        .unwrap_or_else(|| {
            panic!(
                "encore: no URL configured for frontend {frontend:?}: either the app has no \
                 frontend with that name, or this environment provides no origins for it"
            )
        })
}

/// The runtime's gateways and frontends, with their URLs without a trailing
/// slash.
fn components() -> &'static Components {
    static COMPONENTS: OnceLock<Components> = OnceLock::new();
    COMPONENTS.get_or_init(|| {
        let mut components = crate::runtime::core().components().clone();
        for gw in components.gateways.values_mut() {
            gw.url = url_of(&gw.url);
        }
        for fe in components.frontends.values_mut() {
            fe.url = url_of(&fe.url);
        }
        components
    })
}

/// A component's URL: its first origin, `origin`, without a trailing slash.
fn url_of(origin: &str) -> String {
    origin.trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests {
    use super::url_of;

    #[test]
    fn the_url_is_the_origin_without_a_trailing_slash() {
        assert_eq!(url_of("https://example.com/"), "https://example.com");
        assert_eq!(
            url_of("http://web.localhost:4000"),
            "http://web.localhost:4000"
        );
        assert_eq!(url_of(""), "");
        assert_eq!(url_of("/"), "");
    }
}
