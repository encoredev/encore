//! Metadata about the running application, for introspection by the SDKs.
//!
//! Everything here is derived from the runtime config — the one place that knows
//! which environment, deployment and infrastructure the process was handed. It
//! is computed once, when the [`crate::Runtime`] is built, and read through
//! [`crate::Runtime::app_meta`]; each language SDK projects it into its own
//! idiom (Go over the C ABI, TypeScript over napi, Python over PyO3, Rust
//! directly).

use std::collections::HashMap;

use serde::Serialize;

use crate::encore::runtime::v1 as rt;

#[derive(Debug, Clone, Default, Serialize)]
pub struct AppMeta {
    /// The Encore application ID. If the application is not linked to the Encore platform this will be an empty string.
    /// To link to the Encore platform run `encore platform link` from your terminal in the root directory of the Encore app.
    pub app_id: String,

    /// The Encore application slug — the human-readable identifier shown in the
    /// Encore Cloud dashboard and used by the CLI. Empty if the application is
    /// not linked to the Encore platform.
    ///
    /// Distinct from [`Self::app_id`]: the id is opaque and stable, the slug is
    /// readable and may be renamed. Locally the two are the same.
    pub app_slug: String,

    /// Information about the environment the app is running in.
    pub environment: EnvironmentMeta,

    /// Information about the build.
    pub build: BuildMeta,

    /// Information about the deployment.
    pub deploy: DeployMeta,
}

impl AppMeta {
    pub fn new(rt: &rt::RuntimeConfig) -> AppMeta {
        let env = rt.environment.as_ref();

        let app_id = env.map(|e| e.app_id.clone()).unwrap_or_default();
        let app_slug = env.map(|e| e.app_slug.clone()).unwrap_or_default();

        AppMeta {
            app_id,
            app_slug,
            environment: env.map_or_else(EnvironmentMeta::default, EnvironmentMeta::from),
            build: rt
                .deployment
                .as_ref()
                .map_or_else(BuildMeta::default, BuildMeta::from),
            deploy: rt
                .deployment
                .as_ref()
                .map_or_else(DeployMeta::default, DeployMeta::from),
        }
    }
}

/// The app's components this service is given, by name: the gateways and
/// frontends its code looks up (`env::gateway("api")`, `env::frontend("web")`)
/// and the one it hosts, and no other. Read through
/// [`crate::Runtime::components`]; apart from [`AppMeta`] because a component
/// is looked up by name, never listed.
///
/// A gateway or frontend the code names is in the runtime config: the parser
/// records the lookup as a usage of it (ADR 0004), and the runtime config
/// lists every component a service uses. One the runtime config names none to,
/// as under `encore test`, is absent.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Components {
    /// The gateways, keyed by name.
    pub gateways: HashMap<String, GatewayMeta>,

    /// The frontends, keyed by name. One the runtime config names no origins
    /// for is left out: there is no URL to give for it.
    pub frontends: HashMap<String, FrontendMeta>,
}

impl Components {
    pub fn new(rt: &rt::RuntimeConfig) -> Components {
        let resources = rt.infra.as_ref().and_then(|infra| infra.resources.as_ref());
        let gateways = resources
            .map(|res| {
                res.gateways
                    .iter()
                    .map(|gw| (gw.encore_name.clone(), GatewayMeta::from(gw)))
                    .collect()
            })
            .unwrap_or_default();
        let frontends = resources
            .map(|res| {
                res.frontends
                    .iter()
                    .filter(|fe| !fe.origins.is_empty())
                    .map(|fe| (fe.encore_name.clone(), FrontendMeta::from(fe)))
                    .collect()
            })
            .unwrap_or_default();

        Components {
            gateways,
            frontends,
        }
    }

    /// The gateway with the given name, if this service is given it: its
    /// code looks its URL up, or it hosts it.
    pub fn gateway(&self, name: &str) -> Option<&GatewayMeta> {
        self.gateways.get(name)
    }

    /// The frontend with the given name, if this service is given it — its
    /// code looks its URL up, or it hosts it — and the environment says
    /// where it is reached.
    pub fn frontend(&self, name: &str) -> Option<&FrontendMeta> {
        self.frontends.get(name)
    }
}

/// An API gateway serving the application.
#[derive(Debug, Clone, Default, Serialize)]
pub struct GatewayMeta {
    /// The name of the gateway, as declared by the application.
    pub name: String,

    /// The URL the API of this running application is called at through
    /// this gateway: the first of its origins.
    ///
    /// Empty when the environment gives the gateway no origins.
    pub url: String,

    /// Every origin the gateway is reached at in this environment
    /// (`scheme://host[:port]`), the first its URL. After the first, an entry
    /// may be a pattern of one, `https://*.example.com`, or `*`, which makes
    /// the gateway the one serving requests no other origin matches.
    pub origins: Vec<String>,
}

impl From<&rt::Gateway> for GatewayMeta {
    fn from(gw: &rt::Gateway) -> Self {
        GatewayMeta {
            name: gw.encore_name.clone(),
            url: gw.origins.first().cloned().unwrap_or_default(),
            origins: gw.origins.clone(),
        }
    }
}

/// A frontend of the application, and where it is reached.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FrontendMeta {
    /// The name of the frontend: for one a service hosts, the service's.
    pub name: String,

    /// The URL the frontend is reached at: the first of its origins.
    pub url: String,

    /// Every origin the frontend is reached at in this environment, the
    /// first its URL; after the first, an entry may be a pattern of one,
    /// `https://*.example.com`.
    pub origins: Vec<String>,
}

impl From<&rt::Frontend> for FrontendMeta {
    fn from(fe: &rt::Frontend) -> Self {
        FrontendMeta {
            name: fe.encore_name.clone(),
            url: fe.origins.first().cloned().unwrap_or_default(),
            origins: fe.origins.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EnvironmentMeta {
    /// The name of environment that this application.
    /// For local development it is "local".
    pub name: String,

    /// The type of environment is this application running in.
    /// For local development it is "development".
    pub r#type: EnvironmentType,

    /// The cloud this is running in.
    /// For local development it is "local".
    pub cloud: CloudProvider,
}

impl From<&rt::Environment> for EnvironmentMeta {
    fn from(env: &rt::Environment) -> Self {
        let env_type = rt::environment::Type::try_from(env.env_type)
            .unwrap_or(rt::environment::Type::Unspecified);
        let cloud = rt::environment::Cloud::try_from(env.cloud)
            .unwrap_or(rt::environment::Cloud::Unspecified);
        EnvironmentMeta {
            name: env.env_name.clone(),
            r#type: EnvironmentType::from(&env_type),
            cloud: CloudProvider::from(&cloud),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum EnvironmentType {
    // A production environment.
    Production,
    // A long-lived cloud-hosted, non-production environment, such as test environments, or local development.
    #[default]
    Development,
    // A short-lived cloud-hosted, non-production environments, such as preview environments
    Ephemeral,
    // When running automated tests.
    Test,
}

impl From<&rt::environment::Type> for EnvironmentType {
    fn from(env: &rt::environment::Type) -> Self {
        use rt::environment::Type::*;
        match env {
            Production => Self::Production,
            Ephemeral => Self::Ephemeral,
            Test => Self::Test,
            Development | Unspecified => Self::Development,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
#[derive(Default)]
pub enum CloudProvider {
    AWS,
    GCP,
    Azure,
    Encore,
    #[default]
    Local,
}

impl From<&rt::environment::Cloud> for CloudProvider {
    fn from(cloud: &rt::environment::Cloud) -> Self {
        use rt::environment::Cloud::*;
        match cloud {
            Aws => Self::AWS,
            Gcp => Self::GCP,
            Azure => Self::Azure,
            Encore => Self::Encore,
            Local | Unspecified => Self::Local,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BuildMeta {
    // The VCS revision the deployed application was built from.
    pub revision: String,
}

impl From<&rt::Deployment> for BuildMeta {
    fn from(rt: &rt::Deployment) -> Self {
        BuildMeta {
            revision: rt.revision.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HostedService {
    // The name of the service
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeployMeta {
    // The unique id of the deployment. Generated by the Encore Platform.
    pub id: String,
    // The time the deployment was made.
    pub deploy_time: chrono::DateTime<chrono::Utc>,
    // The services hosted by this deployment.
    pub hosted_services: Vec<HostedService>,
    /// The Worker of its service this process runs (parser ADR 0014);
    /// `None` for the service's main process.
    pub worker: Option<String>,
}

impl From<&rt::Deployment> for DeployMeta {
    fn from(rt: &rt::Deployment) -> Self {
        DeployMeta {
            id: rt.deploy_id.clone(),
            deploy_time: rt
                .deployed_at
                .as_ref()
                .and_then(|d| chrono::DateTime::from_timestamp(d.seconds, d.nanos as u32))
                .unwrap_or_else(chrono::Utc::now),
            hosted_services: rt
                .hosted_services
                .iter()
                .map(|s| HostedService {
                    name: s.name.clone(),
                })
                .collect(),
            worker: crate::runtime_config::hosted_worker(rt),
        }
    }
}

impl Default for DeployMeta {
    fn default() -> Self {
        DeployMeta {
            id: "".into(),
            deploy_time: chrono::Utc::now(),
            hosted_services: vec![],
            worker: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_gateways(names: &[(&str, &str)]) -> rt::RuntimeConfig {
        rt::RuntimeConfig {
            environment: Some(rt::Environment {
                app_id: "app-abcd".into(),
                app_slug: "app".into(),
                env_name: "prod".into(),
                env_type: rt::environment::Type::Production as i32,
                cloud: rt::environment::Cloud::Gcp as i32,
                ..Default::default()
            }),
            infra: Some(rt::Infrastructure {
                resources: Some(rt::infrastructure::Resources {
                    gateways: names
                        .iter()
                        .map(|(name, url)| rt::Gateway {
                            rid: format!("gw:{name}"),
                            encore_name: (*name).into(),
                            origins: vec![(*url).into(), "*".into()],
                            ..Default::default()
                        })
                        .collect(),
                    frontends: vec![
                        rt::Frontend {
                            rid: "fe:web".into(),
                            encore_name: "web".into(),
                            origins: vec![
                                "https://example.com".into(),
                                "https://*.example.com".into(),
                            ],
                            ..Default::default()
                        },
                        // Not reached anywhere in this environment.
                        rt::Frontend {
                            rid: "fe:docs".into(),
                            encore_name: "docs".into(),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn gateways_are_keyed_by_name() {
        let md = Components::new(&cfg_with_gateways(&[
            ("api", "https://api.example.com"),
            ("admin", "https://admin.example.com"),
        ]));

        assert_eq!(md.gateways.len(), 2);
        let api = md.gateway("api").unwrap();
        assert_eq!(api.url, "https://api.example.com");
        assert_eq!(api.origins, ["https://api.example.com", "*"]);
        assert_eq!(api.name, "api");
        assert_eq!(
            md.gateway("admin").unwrap().url,
            "https://admin.example.com"
        );
        assert!(md.gateway("nope").is_none());
    }

    #[test]
    fn frontends_are_keyed_by_name_where_they_are_reached() {
        let md = Components::new(&cfg_with_gateways(&[]));
        let web = md.frontend("web").unwrap();
        assert_eq!(web.name, "web");
        assert_eq!(web.url, "https://example.com");
        assert_eq!(
            web.origins,
            ["https://example.com", "https://*.example.com"]
        );
        assert!(md.frontend("docs").is_none(), "no origins, no URL to give");
    }

    /// A worker process declares no gateway. That is a valid configuration, not a
    /// broken one, so it reports an empty map rather than a placeholder URL.
    #[test]
    fn no_gateways_yields_empty_map() {
        let md = Components::new(&cfg_with_gateways(&[]));
        assert!(md.gateways.is_empty());
    }

    /// The JSON encoding is the contract the Go (C ABI) and Python (PyO3) SDKs
    /// decode, so pin the field names and the enum spellings.
    #[test]
    fn json_encoding_is_the_cross_language_contract() {
        let md = AppMeta::new(&cfg_with_gateways(&[("api", "https://api.example.com")]));
        let json: serde_json::Value = serde_json::to_value(&md).unwrap();

        assert_eq!(json["app_id"], "app-abcd");
        assert_eq!(json["app_slug"], "app");
        assert!(json.get("gateways").is_none(), "looked up by name instead");
        assert!(json.get("frontends").is_none(), "looked up by name instead");
        assert_eq!(json["environment"]["name"], "prod");
        assert_eq!(json["environment"]["type"], "production");
        assert_eq!(json["environment"]["cloud"], "gcp");
        assert!(json["deploy"]["deploy_time"].is_string());
        assert!(json["deploy"]["hosted_services"].is_array());
        assert!(json["deploy"]["worker"].is_null(), "the main process");
    }

    /// The components' JSON encoding is the contract the Go (C ABI) and
    /// Python (PyO3) SDKs decode, so pin the field names.
    #[test]
    fn components_json_encoding_is_the_cross_language_contract() {
        let md = Components::new(&cfg_with_gateways(&[("api", "https://api.example.com")]));
        let json: serde_json::Value = serde_json::to_value(&md).unwrap();

        assert_eq!(json["gateways"]["api"]["name"], "api");
        assert_eq!(json["gateways"]["api"]["url"], "https://api.example.com");
        assert_eq!(
            json["gateways"]["api"]["origins"],
            serde_json::json!(["https://api.example.com", "*"])
        );
        assert_eq!(json["frontends"]["web"]["name"], "web");
        assert_eq!(json["frontends"]["web"]["url"], "https://example.com");
        assert_eq!(
            json["frontends"]["web"]["origins"],
            serde_json::json!(["https://example.com", "https://*.example.com"])
        );
    }

    #[test]
    fn a_worker_process_names_its_worker() {
        let mut cfg = cfg_with_gateways(&[]);
        cfg.deployment = Some(rt::Deployment {
            hosted_services: vec![rt::HostedService {
                name: "orders".into(),
                worker: Some("fulfillment".into()),
                ..Default::default()
            }],
            ..Default::default()
        });
        let md = AppMeta::new(&cfg);
        assert_eq!(md.deploy.worker.as_deref(), Some("fulfillment"));
        let json = serde_json::to_value(&md).unwrap();
        assert_eq!(json["deploy"]["worker"], "fulfillment");
    }
}
