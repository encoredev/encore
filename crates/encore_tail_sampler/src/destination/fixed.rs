//! One operator-owned exporter and gRPC transport, independent of JWTs and policies.
use super::{Attempt, Budget, Delivery, Output, spawn_exporter, validate};
use crate::{Metrics, Rejection, SamplerConfig};
use async_trait::async_trait;
use encore_runtimecfg::pb::{OtlpGrpc, TelemetryDestination, telemetry_destination::Kind};
use encore_telemetry::otlp::export::{
    Destination, ExportControl, ExportError, ExportLoss, Exporter, OtlpGrpcDestination,
};
use std::sync::Arc;
use tonic::metadata::{Ascii, MetadataValue};

pub(super) struct Fixed {
    exporters: Vec<Arc<Exporter<Delivery>>>,
    hash: std::collections::hash_map::RandomState,
    batch_items: usize,
}

impl Fixed {
    pub(super) fn config(endpoint: &str) -> Result<TelemetryDestination, Rejection> {
        let invalid = || Rejection::PermissionDenied("invalid fixed collector endpoint".into());
        let url = url::Url::parse(endpoint).map_err(|_| invalid())?;
        let loopback = match url.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if !(url.scheme() == "https" || url.scheme() == "http" && loopback) || url.path() != "/" {
            return Err(invalid());
        }
        let config = TelemetryDestination {
            rid: "fixed-collector".into(),
            kind: Some(Kind::OtlpGrpc(OtlpGrpc {
                endpoint: endpoint.into(),
                ..Default::default()
            })),
        };
        validate(&config, false)?;
        Ok(config)
    }

    pub(super) fn new(
        endpoint: &str,
        config: &SamplerConfig,
        metrics: Arc<Metrics>,
    ) -> Result<Self, Rejection> {
        Self::config(endpoint)?;
        let destination = OtlpGrpcDestination::new(
            url::Url::parse(endpoint)
                .map_err(|_| {
                    Rejection::PermissionDenied("invalid fixed collector endpoint".into())
                })?
                .as_str(),
            [],
        )
        .map_err(|_| Rejection::Unavailable("fixed collector preparation failed".into()))?;
        let transport = Arc::new(Transport {
            destination,
            metrics: metrics.clone(),
        });
        Ok(Self {
            exporters: (0..config
                .max_active_destinations
                .min(config.fixed_collector_workers))
                .map(|_| {
                    Arc::new(spawn_exporter(
                        transport.clone(),
                        config.export(),
                        metrics.clone(),
                    ))
                })
                .collect(),
            hash: std::collections::hash_map::RandomState::new(),
            batch_items: config.batch_items,
        })
    }

    pub(super) fn controls(&self) -> impl Iterator<Item = ExportControl<Delivery>> + '_ {
        self.exporters.iter().map(|exporter| exporter.control())
    }

    pub(super) fn plan(
        &self,
        budget: Arc<Budget>,
        tenant_budget: Arc<Budget>,
        bearer: MetadataValue<Ascii>,
        tenant: &crate::TenantId,
    ) -> FixedPlan {
        use std::hash::BuildHasher;
        let lane = (self.hash.hash_one(tenant) % self.exporters.len() as u64) as usize;
        FixedPlan {
            exporter: self.exporters[lane].clone(),
            budget,
            tenant_budget,
            batch_items: self.batch_items,
            bearer,
        }
    }
}

pub(super) struct FixedPlan {
    exporter: Arc<Exporter<Delivery>>,
    budget: Arc<Budget>,
    tenant_budget: Arc<Budget>,
    batch_items: usize,
    bearer: MetadataValue<Ascii>,
}

impl FixedPlan {
    pub(super) fn output(&self) -> Output<'_> {
        Output {
            exporter: &self.exporter,
            budget: &self.budget,
            tenant_budget: &self.tenant_budget,
            batch_items: self.batch_items,
            bearer: Some(&self.bearer),
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn fixed_collector_respects_worker_cap() {
    for (cap, workers) in [(1, 1), (3, 3), (4, 4), (8, 4)] {
        let fixed = Fixed::new(
            "http://127.0.0.1:4317",
            &SamplerConfig {
                max_active_destinations: cap,
                ..Default::default()
            },
            Default::default(),
        )
        .unwrap();
        assert_eq!(fixed.controls().count(), workers);
    }
}

struct Transport {
    destination: OtlpGrpcDestination,
    metrics: Arc<Metrics>,
}

#[async_trait]
impl Destination<Delivery> for Transport {
    fn name(&self) -> &str {
        "fixed-collector"
    }

    async fn export(&self, batch: &mut Delivery) -> Result<(), ExportError> {
        self.export_with_loss(batch, &mut ExportLoss::default())
            .await
    }

    async fn export_with_loss(
        &self,
        batch: &mut Delivery,
        loss: &mut ExportLoss,
    ) -> Result<(), ExportError> {
        let attempt = Attempt::new(&mut batch.remaining, loss, &self.metrics);
        let result = self
            .destination
            .export_with_bearer(
                attempt.batch,
                attempt.loss,
                batch.bearer.as_ref().expect("fixed collector bearer"),
            )
            .await;
        attempt.finish(result)
    }
}
