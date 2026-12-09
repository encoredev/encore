//! The OTLP resource describing this process.

use crate::otlp::resource::v1 as otlp;

use opentelemetry::{KeyValue, Value};

use super::encode::kv_to_otlp;
use super::semconv::attr;

/// The service instance assigned by the launcher or one generated for this
/// process. Not taken from `OTEL_RESOURCE_ATTRIBUTES`.
pub fn process_instance_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        // Reserved by encore-procmgr; it overwrites the variable at spawn.
        std::env::var("ENCORE_SERVICE_INSTANCE_ID")
            .ok()
            .filter(|id| {
                id.len() == 32
                    && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    && id.bytes().any(|b| b != b'0')
            })
            .unwrap_or_else(|| crate::ids::random_trace_id().to_string())
    })
}

/// Resource attributes from runtime config. Empty values are omitted.
#[derive(Debug, Clone, Default)]
pub struct ResourceConfig {
    /// The hosted service; the app name for test and exec processes.
    pub service_name: String,
    /// The VCS revision.
    pub service_version: String,
    /// The app slug, recorded as `service.namespace`.
    pub app_slug: String,
    /// Recorded as `deployment.environment.name`.
    pub env_name: String,
    /// One of `semconv::value::encore_env_type`.
    pub env_type: String,
    pub deploy_id: String,
    /// Recorded as `service.instance.id`.
    pub instance_id: String,
    /// One of `semconv::value::encore_process_mode`, for processes hosting
    /// every service.
    pub process_mode: Option<&'static str>,
}

/// The resource attributes of this process.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resource {
    attrs: Vec<KeyValue>,
}

impl Resource {
    /// The resource from `cfg`, merged with `OTEL_RESOURCE_ATTRIBUTES`.
    pub fn new(cfg: &ResourceConfig) -> Self {
        let env = std::env::var("OTEL_RESOURCE_ATTRIBUTES").ok();
        Self::with_otel_resource_attributes(cfg, env.as_deref())
    }

    /// The resource from `cfg`, merged with an `OTEL_RESOURCE_ATTRIBUTES`
    /// value. Runtime config wins for the same key.
    pub fn with_otel_resource_attributes(cfg: &ResourceConfig, otel: Option<&str>) -> Self {
        let fields = [
            (attr::SERVICE_NAME, cfg.service_name.as_str()),
            (attr::SERVICE_VERSION, cfg.service_version.as_str()),
            (attr::SERVICE_NAMESPACE, cfg.app_slug.as_str()),
            (attr::DEPLOYMENT_ENVIRONMENT_NAME, cfg.env_name.as_str()),
            (attr::ENCORE_ENV_TYPE, cfg.env_type.as_str()),
            (attr::ENCORE_DEPLOY_ID, cfg.deploy_id.as_str()),
            (attr::SERVICE_INSTANCE_ID, cfg.instance_id.as_str()),
            (attr::ENCORE_PROCESS_MODE, cfg.process_mode.unwrap_or("")),
        ];
        let mut attrs: Vec<KeyValue> = fields
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| KeyValue::new(*k, v.to_string()))
            .collect();
        for (k, v) in parse_otel_resource_attributes(otel.unwrap_or("")) {
            if !attrs.iter().any(|a| a.key.as_str() == k) {
                attrs.push(KeyValue::new(k, v));
            }
        }
        Resource { attrs }
    }

    /// The resource with `key` set to `value`, replacing what it had for
    /// `key`.
    pub fn with_attribute(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.attrs.retain(|a| a.key.as_str() != key);
        self.attrs.push(KeyValue::new(key, value));
        self
    }

    pub fn attrs(&self) -> &[KeyValue] {
        &self.attrs
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.attrs
            .iter()
            .find(|a| a.key.as_str() == key)
            .map(|a| &a.value)
    }

    pub fn to_otlp(&self) -> otlp::Resource {
        otlp::Resource {
            attributes: self
                .attrs
                .iter()
                .map(|a| kv_to_otlp(a, usize::MAX))
                .collect(),
            ..Default::default()
        }
    }
}

/// Parses `OTEL_RESOURCE_ATTRIBUTES`: comma-separated `key=value` pairs with
/// percent-encoded values. Malformed pairs are skipped; a later duplicate
/// key replaces an earlier one.
fn parse_otel_resource_attributes(s: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for pair in s.split(',') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() {
            continue;
        }
        let Ok(v) = percent_encoding::percent_decode_str(v.trim()).decode_utf8() else {
            continue;
        };
        match out.iter_mut().find(|(ek, _)| ek == k) {
            Some(existing) => existing.1 = v.into_owned(),
            None => out.push((k.to_string(), v.into_owned())),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_maps_to_semconv_keys() {
        let cfg = ResourceConfig {
            service_name: "svc".into(),
            app_slug: "shop".into(),
            env_name: "prod".into(),
            instance_id: "i-1".into(),
            ..Default::default()
        };
        let r = Resource::with_otel_resource_attributes(
            &cfg,
            Some("service.namespace=other,service.instance.id=other,k=v,container.id=real%3Acontainer"),
        );
        let get = |k| r.get(k).map(|v| v.as_str().into_owned());
        assert_eq!(get(attr::SERVICE_NAME).as_deref(), Some("svc"));
        assert_eq!(get(attr::SERVICE_NAMESPACE).as_deref(), Some("shop"));
        assert_eq!(
            get(attr::DEPLOYMENT_ENVIRONMENT_NAME).as_deref(),
            Some("prod")
        );
        assert_eq!(get(attr::SERVICE_INSTANCE_ID).as_deref(), Some("i-1"));
        assert_eq!(get(attr::CONTAINER_ID).as_deref(), Some("real:container"));
        assert!(Resource::with_otel_resource_attributes(&cfg, None)
            .get(attr::CONTAINER_ID)
            .is_none());
        assert_eq!(get("k").as_deref(), Some("v"));
    }

    #[test]
    fn an_attribute_added_replaces_the_one_it_had() {
        let r = Resource::with_otel_resource_attributes(
            &ResourceConfig::default(),
            Some("encore.worker.name=other"),
        )
        .with_attribute(attr::ENCORE_WORKER_NAME, "fulfillment");
        let values: Vec<_> = r
            .attrs()
            .iter()
            .filter(|a| a.key.as_str() == attr::ENCORE_WORKER_NAME)
            .map(|a| a.value.as_str().into_owned())
            .collect();
        assert_eq!(values, ["fulfillment"]);
    }
}
