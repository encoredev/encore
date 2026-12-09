use crate::TenantId;
use std::{collections::HashMap, sync::Mutex};

/// One entry per tenant with admitted, in-flight requests.
#[derive(Default)]
pub(super) struct Inflight(Mutex<HashMap<TenantId, usize>>);

impl Inflight {
    pub(super) fn enter(&self, tenant: TenantId, limit: usize) -> Option<Permit<'_>> {
        let mut counts = self.0.lock().expect("in-flight counts");
        if counts.get(&tenant).copied().unwrap_or(0) >= limit {
            return None;
        }
        *counts.entry(tenant.clone()).or_default() += 1;
        Some(Permit {
            counts: self,
            tenant,
        })
    }
}

pub(super) struct Permit<'a> {
    counts: &'a Inflight,
    tenant: TenantId,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut counts = self.counts.0.lock().expect("in-flight counts");
        let count = counts.get_mut(&self.tenant).expect("live permit");
        *count -= 1;
        if *count == 0 {
            counts.remove(&self.tenant);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturated_tenant_leaves_room_for_another_and_recovers() {
        let inflight = Inflight::default();
        let a = TenantId::new("a");
        let b = TenantId::new("b");
        let permit = inflight.enter(a.clone(), 1).unwrap();
        assert!(inflight.enter(a.clone(), 1).is_none());
        assert!(inflight.enter(b, 1).is_some());
        drop(permit);
        assert!(inflight.0.lock().unwrap().is_empty());
        assert!(inflight.enter(a, 1).is_some());
    }
}
