use crate::{Item, TenantId};

pub(crate) const TARGET: &str = "encore_tail_sampler::discard";

pub(crate) fn enabled() -> bool {
    log::log_enabled!(target: TARGET, log::Level::Warn)
}

pub(crate) fn items(tenant: &TenantId, reason: &'static str, items: &[Item]) {
    if enabled() {
        let logs = items.iter().filter(|item| item.is_log()).count();
        discarded(tenant, reason, (items.len() - logs) as u64, logs as u64);
    }
}

pub(crate) fn discarded(tenant: &TenantId, reason: &'static str, spans: u64, logs: u64) {
    emit(log::Level::Warn, tenant, reason, spans, logs);
}

pub(crate) fn sampled_out(tenant: &TenantId, spans: u64, logs: u64) {
    emit(log::Level::Debug, tenant, "sampling_policy", spans, logs);
}

fn emit(level: log::Level, tenant: &TenantId, reason: &'static str, spans: u64, logs: u64) {
    if (spans == 0 && logs == 0) || !log::log_enabled!(target: TARGET, level) {
        return;
    }
    if let Some((app_id, env_id)) = tenant.app_env() {
        log::log!(target: TARGET, level, "discard: app_id={app_id} env_id={env_id} reason={reason} spans={spans} logs={logs}");
    } else {
        log::log!(target: TARGET, level, "discard: reason={reason} spans={spans} logs={logs}");
    }
}

/// Transient counts for work abandoned together, built only when logging is enabled.
#[derive(Default)]
pub(crate) struct Discards(std::collections::HashMap<TenantId, (u64, u64)>);

impl Discards {
    pub(crate) fn add(&mut self, tenant: &TenantId, spans: u64, logs: u64) {
        let entry = self.0.entry(tenant.clone()).or_default();
        entry.0 += spans;
        entry.1 += logs;
    }

    pub(crate) fn item(&mut self, tenant: &TenantId, item: &Item) {
        let log = u64::from(item.is_log());
        self.add(tenant, 1 - log, log);
    }

    pub(crate) fn emit(self, reason: &'static str) {
        for (tenant, (spans, logs)) in self.0 {
            discarded(&tenant, reason, spans, logs);
        }
    }
}
