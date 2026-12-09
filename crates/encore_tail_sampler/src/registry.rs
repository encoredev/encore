//! Highest verified whole-policy revision per resident tenant.
use crate::{
    TenantId,
    auth::{Admission, Rejection},
    clock::now,
    destination::{Plan, Routes},
    policy::SamplingPolicy,
    sync::lock,
};
use encore_runtimecfg::pb::TelemetryDestination;
use prost::Message;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Concrete outbound configuration and sampling rules, versioned together.
/// Explicit outbound secrets may live here; incoming credentials must not.
#[derive(Clone, PartialEq)]
pub struct ExportPolicy {
    /// Tenant-local whole-policy revision (default 0); higher revisions replace atomically.
    pub revision: u64,
    /// Ordered sampling rules (default: keep all); independent of routing and operator limits.
    pub sampling: SamplingPolicy,
    /// Concrete routes (default empty). Empty is valid and produces no delivery copies.
    /// Unchanged values reuse clients across revisions, including resolved header secrets.
    pub destinations: Vec<TelemetryDestination>,
}
impl ExportPolicy {
    /// Checks concrete destinations against operator limits. Sampling rules are validated at construction.
    /// Destination indices in errors are zero-based; messages contain no configured values.
    /// Empty destinations are valid and produce no delivery copies, even at 100% sampling.
    ///
    /// Does not mutate registry state, bind, spawn, construct clients, or contact destinations.
    /// Host secret references may be resolved only when `allow_host_credentials` is enabled;
    /// success does not guarantee later construction, credentials, capacity, or delivery.
    /// This is a syntax/capability check, not endpoint authorization or an SSRF allowlist.
    pub fn validate(&self, config: &crate::SamplerConfig) -> Result<(), Rejection> {
        config
            .validate()
            .map_err(|error| Rejection::PermissionDenied(error.to_string()))?;
        self.validate_bounds(
            config.max_destinations_per_policy,
            config.max_destination_config_bytes,
        )?;
        for (index, destination) in self.destinations.iter().enumerate() {
            crate::destination::validate(destination, config.allow_host_credentials)
                .map_err(|error| crate::destination::indexed_error(index, error))?;
        }
        Ok(())
    }

    // Cheap checks precede registry equality/revision fast paths.
    fn validate_bounds(
        &self,
        max_destinations: usize,
        max_config_bytes: usize,
    ) -> Result<(), Rejection> {
        if self.destinations.len() > max_destinations {
            return Err(Rejection::PermissionDenied(format!(
                "destination {max_destinations}: destination count exceeds limit"
            )));
        }
        let mut bytes = 0usize;
        for (index, destination) in self.destinations.iter().enumerate() {
            bytes = bytes
                .checked_add(destination.encoded_len())
                .ok_or_else(|| {
                    Rejection::PermissionDenied(format!(
                        "destination {index}: encoded configuration exceeds limit"
                    ))
                })?;
            if bytes > max_config_bytes {
                return Err(Rejection::PermissionDenied(format!(
                    "destination {index}: encoded configuration exceeds limit"
                )));
            }
            if self.destinations[..index].contains(destination) {
                return Err(Rejection::PermissionDenied(format!(
                    "destination {index}: duplicate destination configuration"
                )));
            }
        }
        Ok(())
    }
}

impl Default for ExportPolicy {
    fn default() -> Self {
        Self {
            revision: 0,
            sampling: SamplingPolicy::keep_all(),
            destinations: vec![],
        }
    }
}
impl std::fmt::Debug for ExportPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportPolicy")
            .field("revision", &self.revision)
            .field("sampling", &"[redacted]")
            .field("destinations", &self.destinations.len())
            .finish()
    }
}
pub(crate) struct Registry {
    tenants: Mutex<HashMap<TenantId, Arc<Entry>>>,
    idle: Duration,
    capacity: usize,
    routes: Arc<Routes>,
    max_destinations: usize,
    max_config_bytes: usize,
}
#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) state: Mutex<State>,
    pub(crate) held: Arc<()>,
}
#[derive(Debug)]
pub(crate) struct State {
    policy: ExportPolicy,
    fallback: bool,
    bearer: Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
    pub(crate) snapshot: Arc<Snapshot>,
    used: Instant,
}
#[derive(Debug)]
pub(crate) struct Snapshot {
    pub(crate) sampling: SamplingPolicy,
    pub(crate) plan: Arc<Plan>,
    _held: Arc<()>,
}
impl Registry {
    pub(crate) fn new(
        idle: Duration,
        capacity: usize,
        routes: Arc<Routes>,
        max_destinations: usize,
        max_config_bytes: usize,
    ) -> Self {
        Self {
            tenants: Mutex::default(),
            idle,
            capacity,
            routes,
            max_destinations,
            max_config_bytes,
        }
    }
    #[cfg(test)]
    pub(crate) fn admit(&self, admission: &Admission) -> Result<Arc<Entry>, Rejection> {
        self.admit_with_bearer(admission, None, false)
    }

    pub(crate) fn admit_with_bearer(
        &self,
        admission: &Admission,
        bearer: Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
        fallback: bool,
    ) -> Result<Arc<Entry>, Rejection> {
        let incoming = &admission.policy;
        let revision = (!fallback).then_some(incoming.revision);
        incoming.validate_bounds(self.max_destinations, self.max_config_bytes)?;
        let existing = lock(&self.tenants).get(&admission.tenant).cloned();
        if let Some(entry) = &existing {
            let mut state = lock(&entry.state);
            let resident = (!state.fallback).then_some(state.policy.revision);
            if incoming == &state.policy && bearer == state.bearer && revision == resident {
                state.used = now();
                return Ok(entry.clone());
            }
            if revision.is_some() && revision == resident {
                return Err(Rejection::PermissionDenied(
                    "conflicting export policy revision".into(),
                ));
            }
        }
        // Validation and source lookup hold neither registry nor route locks.
        for (index, config) in incoming.destinations.iter().enumerate() {
            self.routes
                .validate(config)
                .map_err(|error| crate::destination::indexed_error(index, error))?;
        }
        // Stale configurations are validated too, but never consume route slots.
        if let Some(entry) = &existing {
            let state = lock(&entry.state);
            if revision < (!state.fallback).then_some(state.policy.revision) {
                drop(state);
                lock(&entry.state).used = now();
                return Ok(entry.clone());
            }
        }
        if existing.is_none() {
            // Invalid admissions cannot evict resident revisions.
            let at = now();
            let retired = {
                let mut tenants = lock(&self.tenants);
                let keys: Vec<_> = tenants
                    .iter()
                    .filter_map(|(key, entry)| {
                        let state = lock(&entry.state);
                        (Arc::strong_count(entry) == 1
                            && Arc::strong_count(&entry.held) == 2
                            && Arc::strong_count(&state.snapshot) == 1
                            && at.saturating_duration_since(state.used) >= self.idle)
                            .then(|| key.clone())
                    })
                    .collect();
                keys.into_iter()
                    .filter_map(|key| tenants.remove(&key))
                    .collect::<Vec<_>>()
            };
            drop(retired);
            let tenants = lock(&self.tenants);
            if !tenants.contains_key(&admission.tenant) && tenants.len() >= self.capacity {
                return Err(Rejection::Unavailable("policy registry full".into()));
            }
        }
        let plan = self.routes.prepare_admission(
            &admission.tenant,
            &incoming.destinations,
            bearer.as_ref(),
        )?;
        // Installation rechecks revision after client preparation.
        let at = now();
        let mut tenants = lock(&self.tenants);
        if let Some(entry) = tenants.get(&admission.tenant) {
            let mut state = lock(&entry.state);
            let resident = (!state.fallback).then_some(state.policy.revision);
            if revision.is_some()
                && revision == resident
                && (incoming != &state.policy || bearer != state.bearer)
            {
                return Err(Rejection::PermissionDenied(
                    "conflicting export policy revision".into(),
                ));
            }
            if revision > resident || (revision.is_none() && resident.is_none()) {
                let sampling = if incoming.sampling == state.policy.sampling {
                    state.snapshot.sampling.clone()
                } else {
                    incoming.sampling.clone()
                };
                state.snapshot = Arc::new(Snapshot {
                    sampling: sampling.clone(),
                    plan,
                    _held: entry.held.clone(),
                });
                state.policy = ExportPolicy {
                    sampling,
                    ..incoming.clone()
                };
                state.fallback = fallback;
                state.bearer = bearer;
            }
            state.used = at;
            return Ok(entry.clone());
        }
        tenants.retain(|_, entry| {
            let state = lock(&entry.state);
            Arc::strong_count(entry) > 1
                || Arc::strong_count(&entry.held) > 2
                || Arc::strong_count(&state.snapshot) > 1
                || at.saturating_duration_since(state.used) < self.idle
        });
        if tenants.len() >= self.capacity {
            return Err(Rejection::Unavailable("policy registry full".into()));
        }
        let held = Arc::new(());
        let entry = Arc::new(Entry {
            state: Mutex::new(State {
                policy: incoming.clone(),
                fallback,
                bearer,
                snapshot: Arc::new(Snapshot {
                    sampling: incoming.sampling.clone(),
                    plan,
                    _held: held.clone(),
                }),
                used: at,
            }),
            held,
        });
        tenants.insert(admission.tenant.clone(), entry.clone());
        Ok(entry)
    }
}

#[cfg(test)]
#[path = "registry_tests.rs"]
mod tests;
