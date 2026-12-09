use std::collections::HashMap;

use napi_derive::napi;

#[napi(object)]
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// The service hosted by this process, if any.
    pub current_service: Option<String>,
    /// The Worker of that service this process runs; none for its main
    /// process.
    pub current_worker: Option<String>,
    /// Base URLs of the services this process can reach, keyed by service
    /// name.
    pub services: HashMap<String, String>,
}

impl From<encore_sdk_core::runtime_config::RuntimeConfig> for RuntimeConfig {
    fn from(config: encore_sdk_core::runtime_config::RuntimeConfig) -> Self {
        Self {
            current_service: config.current_service,
            current_worker: config.current_worker,
            services: config.services,
        }
    }
}
