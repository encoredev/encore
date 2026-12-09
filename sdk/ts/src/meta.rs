use std::collections::HashMap;

use encore_sdk_core::meta;
use napi_derive::napi;

#[napi(object)]
#[derive(Debug, Clone)]
pub struct AppMeta {
    pub app_id: String,
    pub app_slug: String,
    pub environment: EnvironmentMeta,
    pub build: BuildMeta,
    pub deploy: DeployMeta,
}

impl From<meta::AppMeta> for AppMeta {
    fn from(rt: meta::AppMeta) -> Self {
        AppMeta {
            app_id: rt.app_id,
            app_slug: rt.app_slug,
            environment: rt.environment.into(),
            build: rt.build.into(),
            deploy: rt.deploy.into(),
        }
    }
}

/// The gateways and frontends the service is given, keyed by name: those its
/// code names, and the ones it hosts.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct Components {
    pub gateways: HashMap<String, GatewayMeta>,
    /// A frontend with no origins in this environment is left out.
    pub frontends: HashMap<String, FrontendMeta>,
}

impl From<&meta::Components> for Components {
    fn from(rt: &meta::Components) -> Self {
        Components {
            gateways: rt
                .gateways
                .iter()
                .map(|(name, gw)| (name.clone(), gw.clone().into()))
                .collect(),
            frontends: rt
                .frontends
                .iter()
                .map(|(name, fe)| (name.clone(), fe.clone().into()))
                .collect(),
        }
    }
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct GatewayMeta {
    pub name: String,
    pub url: String,
    pub origins: Vec<String>,
}

impl From<meta::GatewayMeta> for GatewayMeta {
    fn from(rt: meta::GatewayMeta) -> Self {
        GatewayMeta {
            name: rt.name,
            url: rt.url,
            origins: rt.origins,
        }
    }
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct FrontendMeta {
    pub name: String,
    pub url: String,
    pub origins: Vec<String>,
}

impl From<meta::FrontendMeta> for FrontendMeta {
    fn from(rt: meta::FrontendMeta) -> Self {
        FrontendMeta {
            name: rt.name,
            url: rt.url,
            origins: rt.origins,
        }
    }
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct EnvironmentMeta {
    pub name: String,
    pub r#type: EnvironmentType,
    pub cloud: CloudProvider,
}

impl From<meta::EnvironmentMeta> for EnvironmentMeta {
    fn from(rt: meta::EnvironmentMeta) -> Self {
        EnvironmentMeta {
            name: rt.name,
            r#type: rt.r#type.into(),
            cloud: rt.cloud.into(),
        }
    }
}

#[napi]
#[derive(Debug)]
pub enum EnvironmentType {
    Production,
    Development,
    Ephemeral,
    Test,
}

impl From<meta::EnvironmentType> for EnvironmentType {
    fn from(rt: meta::EnvironmentType) -> Self {
        match rt {
            meta::EnvironmentType::Production => Self::Production,
            meta::EnvironmentType::Development => Self::Development,
            meta::EnvironmentType::Ephemeral => Self::Ephemeral,
            meta::EnvironmentType::Test => Self::Test,
        }
    }
}

#[napi]
#[derive(Debug)]
#[allow(clippy::upper_case_acronyms)]
pub enum CloudProvider {
    AWS,
    GCP,
    Azure,
    Encore,
    Local,
}

impl From<meta::CloudProvider> for CloudProvider {
    fn from(rt: meta::CloudProvider) -> Self {
        match rt {
            meta::CloudProvider::AWS => Self::AWS,
            meta::CloudProvider::GCP => Self::GCP,
            meta::CloudProvider::Azure => Self::Azure,
            meta::CloudProvider::Encore => Self::Encore,
            meta::CloudProvider::Local => Self::Local,
        }
    }
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct BuildMeta {
    pub revision: String,
}

impl From<meta::BuildMeta> for BuildMeta {
    fn from(rt: meta::BuildMeta) -> Self {
        BuildMeta {
            revision: rt.revision,
        }
    }
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct HostedService {
    pub name: String,
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct DeployMeta {
    pub id: String,
    pub deploy_time: String,
    pub hosted_services: HashMap<String, HostedService>,
    /// The Worker of its service the process runs; none for its main process.
    pub worker: Option<String>,
}

impl From<meta::DeployMeta> for DeployMeta {
    fn from(rt: meta::DeployMeta) -> Self {
        DeployMeta {
            id: rt.id,
            deploy_time: rt.deploy_time.to_string(),
            hosted_services: rt
                .hosted_services
                .into_iter()
                .map(|svc| (svc.name.clone(), svc.into()))
                .collect(),
            worker: rt.worker,
        }
    }
}

impl From<meta::HostedService> for HostedService {
    fn from(rt: meta::HostedService) -> Self {
        HostedService { name: rt.name }
    }
}
