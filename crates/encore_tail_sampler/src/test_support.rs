use crate::{
    Admission, AdmissionResolver, ExportPolicy, Rejection, SamplerConfig, SamplingPolicy, TenantId,
};
use encore_runtimecfg::pb::{self, telemetry_destination::Kind};
use encore_telemetry::otlp::export::{Destination, OtlpBatch};
use std::{sync::Arc, time::Duration};

pub(crate) fn destination(name: &str) -> pb::TelemetryDestination {
    pb::TelemetryDestination {
        rid: name.into(),
        kind: Some(Kind::OtlpGrpc(pb::OtlpGrpc {
            endpoint: "http://127.0.0.1:4317".into(),
            ..Default::default()
        })),
    }
}
pub(crate) fn admission(tenant: &str, revision: u64, sampling: SamplingPolicy) -> Admission {
    Admission {
        tenant: TenantId::new(tenant),
        policy: ExportPolicy {
            revision,
            sampling,
            destinations: vec![],
        },
    }
}
pub(crate) struct Fixed(pub(crate) Admission);
#[async_trait::async_trait]
impl AdmissionResolver for Fixed {
    async fn resolve(&self, _: &http::HeaderMap) -> Result<Admission, Rejection> {
        Ok(self.0.clone())
    }
}
pub(crate) struct Factory(pub(crate) Vec<Arc<dyn Destination<OtlpBatch>>>);
impl crate::DestinationFactory for Factory {
    fn build(
        &self,
        _tenant: &crate::TenantId,
        config: &pb::TelemetryDestination,
    ) -> Result<Arc<dyn Destination<OtlpBatch>>, Rejection> {
        Ok(self.0[config.rid.parse::<usize>().unwrap()].clone())
    }
}
pub(crate) fn registry() -> Arc<crate::registry::Registry> {
    registry_with(SamplerConfig::default(), None).0
}
pub(crate) fn registry_with(
    config: SamplerConfig,
    factory: Option<Arc<dyn crate::DestinationFactory>>,
) -> (
    Arc<crate::registry::Registry>,
    Arc<crate::destination::Routes>,
) {
    let routes = crate::destination::Routes::new(factory, &config);
    let registry = Arc::new(crate::registry::Registry::new(
        config.registry_idle,
        config.max_tenants,
        routes.clone(),
        config.max_destinations_per_policy,
        config.max_destination_config_bytes,
    ));
    (registry, routes)
}
pub(crate) fn sampler(limits: crate::Limits) -> crate::sampler::SamplingState {
    crate::sampler::SamplingState::new(
        limits,
        crate::runtime::DEFAULT_MAX_BUFFERED_BYTES,
        1_000_000,
        Default::default(),
    )
}
pub(crate) fn queued(
    entry: Arc<crate::registry::Entry>,
    tenant: TenantId,
    item: crate::Item,
) -> crate::item::QueuedItem {
    crate::item::QueuedItem::new(crate::item::TenantHandle { id: tenant, entry }, item)
}
pub(crate) fn config() -> SamplerConfig {
    SamplerConfig {
        not_serving_delay: Duration::ZERO,
        ..Default::default()
    }
}

pub(crate) fn errors_only() -> SamplingPolicy {
    use crate::{Comparison, Filter, Operator, SamplingRule, Value};
    SamplingPolicy::new(vec![
        SamplingRule::new(
            Some(Filter::Comparison(Comparison::new(
                "trace.is_error",
                Operator::Eq,
                Value::Bool(true),
            ))),
            1.0,
        ),
        SamplingRule::new(None, 0.0),
    ])
    .unwrap()
}
