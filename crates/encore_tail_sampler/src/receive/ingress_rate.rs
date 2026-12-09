use crate::{Metrics, SamplerConfig, TenantId, metrics::IngressRefusal};
use std::{collections::HashMap, sync::Mutex, time::Duration};
use tokio::time::Instant;
use tonic::{Code, Status};

const WINDOW: Duration = Duration::from_secs(1);

/// Charges decoded input separately from the retained queue. Tenant state is
/// bounded by the configured tenant capacity and cleared at each window boundary.
pub(super) struct IngressRate {
    window: Mutex<Window>,
    tenants: usize,
    requests: usize,
    bytes: usize,
}

struct Window {
    ends_at: Instant,
    usage: HashMap<TenantId, Usage>,
}

#[derive(Default)]
struct Usage {
    requests: usize,
    bytes: usize,
}

impl IngressRate {
    pub(super) fn new(config: &SamplerConfig) -> Self {
        Self {
            window: Mutex::new(Window {
                ends_at: Instant::now() + WINDOW,
                usage: HashMap::new(),
            }),
            tenants: config.max_tenants,
            requests: config.max_tenant_ingress_requests_per_second,
            bytes: config.max_tenant_ingress_bytes_per_second,
        }
    }

    pub(super) fn charge(
        &self,
        tenant: &TenantId,
        bytes: usize,
        metrics: &Metrics,
    ) -> Result<(), (&'static str, Status)> {
        if bytes > self.bytes {
            return Err((
                "ingress_rate_request_too_large",
                Status::resource_exhausted("request exceeds tenant ingress byte limit"),
            ));
        }
        let mut window = self.window.lock().unwrap();
        let now = Instant::now();
        if now >= window.ends_at {
            window.usage.clear();
            window.ends_at = now + WINDOW;
        }
        let retry_at = window.ends_at;
        let saturated = |reason: IngressRefusal| {
            metrics.refuse_ingress(reason);
            (
                reason.label(),
                encore_telemetry::otlp::export::retry_status(
                    Code::ResourceExhausted,
                    "tenant ingress rate capacity exhausted",
                    retry_at - now,
                ),
            )
        };
        if window.usage.len() == self.tenants && !window.usage.contains_key(tenant) {
            return Err(saturated(IngressRefusal::RateTenantTableFull));
        }
        let usage = window.usage.entry(tenant.clone()).or_default();
        if usage.requests == self.requests {
            return Err(saturated(IngressRefusal::RateRequests));
        }
        if bytes > self.bytes - usage.bytes {
            return Err(saturated(IngressRefusal::RateBytes));
        }
        usage.requests += 1;
        usage.bytes += bytes;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_telemetry::otlp::export::ExportError;

    #[tokio::test(start_paused = true)]
    async fn byte_allowance_is_independent_for_each_tenant_and_renews() {
        let rate = IngressRate::new(&SamplerConfig {
            max_tenant_ingress_bytes_per_second: 10,
            ..Default::default()
        });
        let metrics = Metrics::default();
        let a = TenantId::new("a");
        let b = TenantId::new("b");
        rate.charge(&a, 8, &metrics).unwrap();
        assert!(ExportError::Grpc(rate.charge(&a, 3, &metrics).unwrap_err().1).is_retryable());
        rate.charge(&b, 10, &metrics).unwrap();
        assert!(!ExportError::Grpc(rate.charge(&b, 11, &metrics).unwrap_err().1).is_retryable());
        tokio::time::advance(WINDOW).await;
        rate.charge(&a, 10, &metrics).unwrap();
    }
}
