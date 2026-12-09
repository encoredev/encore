//! What each user of a cluster needs its services' roles to have.
//!
//! The roles of an app's services are granted what the app's parsed metadata
//! says each service uses (see [`roles`](super::roles)). Several parts of the
//! daemon use one cluster at once, and each has a parse of its own: an app's
//! run, each `encore exec` stream, each test run. They can parse different
//! revisions of the source: an exec stream started before a service was
//! added, beside a run that has since reloaded. Granting what any one of them
//! says takes away what the others still need, down to the login of a
//! service only another knows of.
//!
//! So each holds an [`AccessClaim`] on its cluster with what its parse says,
//! and the roles are granted the union of every claim on the cluster, one
//! grant at a time per cluster ([`AccessClaim::union`]). A claim that is
//! dropped takes nothing away by itself: the next grant on the cluster does,
//! which its holder may make at once ([`AccessClaims::union`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::ClusterId;
use super::roles::AppAccess;

/// Every claim on every cluster: see the module docs.
#[derive(Default)]
pub struct AccessClaims {
    clusters: Mutex<HashMap<ClusterId, Arc<Cluster>>>,
    next: AtomicU64,
}

#[derive(Default)]
struct Cluster {
    /// What each live claim says, by claim.
    claims: Mutex<BTreeMap<u64, AppAccess>>,
    /// Held from reading the union of the claims until it is granted, so a
    /// grant of an older union never lands after one of a newer.
    grant: Arc<tokio::sync::Mutex<()>>,
}

impl Cluster {
    fn union(&self) -> Option<AppAccess> {
        let claims = self.claims.lock().unwrap();
        let mut claims = claims.values();
        let mut union = claims.next()?.clone();
        for access in claims {
            union.merge(access);
        }
        Some(union)
    }
}

impl AccessClaims {
    /// The daemon's claims.
    pub fn global() -> &'static AccessClaims {
        static CLAIMS: OnceLock<AccessClaims> = OnceLock::new();
        CLAIMS.get_or_init(AccessClaims::default)
    }

    fn cluster(&self, id: &ClusterId) -> Arc<Cluster> {
        self.clusters
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_default()
            .clone()
    }

    /// Claims that `access` is needed of the roles of cluster `id`, for as
    /// long as the claim lives.
    pub fn claim(&self, id: &ClusterId, access: AppAccess) -> AccessClaim {
        let cluster = self.cluster(id);
        let claim = self.next.fetch_add(1, Ordering::Relaxed);
        cluster.claims.lock().unwrap().insert(claim, access);
        AccessClaim { claim, cluster }
    }

    /// What every live claim on cluster `id` says together, to be granted
    /// before the returned grant is dropped; `None` when nothing claims it.
    pub async fn union(&self, id: &ClusterId) -> Option<Grant> {
        let cluster = self.cluster(id);
        let guard = cluster.grant.clone().lock_owned().await;
        let access = cluster.union()?;
        Some(Grant {
            access,
            _guard: guard,
        })
    }
}

/// A claim on a cluster's roles: see the module docs.
pub struct AccessClaim {
    claim: u64,
    cluster: Arc<Cluster>,
}

impl std::fmt::Debug for AccessClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessClaim")
            .field("claim", &self.claim)
            .finish()
    }
}

impl AccessClaim {
    /// Claims `access` instead of what this claimed; returns whether that
    /// changed anything.
    pub fn set(&self, access: AppAccess) -> bool {
        let mut claims = self.cluster.claims.lock().unwrap();
        claims.insert(self.claim, access.clone()) != Some(access)
    }

    /// What every live claim on the cluster says together, this one among
    /// them, to be granted before the returned grant is dropped.
    pub async fn union(&self) -> Grant {
        let guard = self.cluster.grant.clone().lock_owned().await;
        let access = self.cluster.union().unwrap_or_default();
        Grant {
            access,
            _guard: guard,
        }
    }
}

impl Drop for AccessClaim {
    fn drop(&mut self) {
        self.cluster.claims.lock().unwrap().remove(&self.claim);
    }
}

/// The union of a cluster's claims, and the turn to grant it: no other union
/// of the cluster is read until this is dropped.
pub struct Grant {
    pub access: AppAccess,
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

#[cfg(test)]
mod tests {
    use super::super::ClusterType;
    use super::super::roles::Access;
    use super::*;

    fn access(services: &[(&str, &[(&str, Access)])], dbs: &[&str]) -> AppAccess {
        AppAccess {
            databases: dbs.iter().map(|db| db.to_string()).collect(),
            services: services
                .iter()
                .map(|(svc, uses)| {
                    let uses = uses.iter().map(|(db, a)| (db.to_string(), *a)).collect();
                    (svc.to_string(), uses)
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn the_roles_have_what_any_live_claim_needs() {
        let claims = AccessClaims::default();
        let id = ClusterId::new("claims-app", ClusterType::Run);
        // An exec stream that parsed before `billing` was added and `orders`
        // was made an admin of main.
        let old = claims.claim(
            &id,
            access(&[("orders", &[("main", Access::Write)])], &["main", "old"]),
        );
        let new = claims.claim(
            &id,
            access(
                &[
                    ("orders", &[("main", Access::Admin)]),
                    ("billing", &[("main", Access::Read)]),
                ],
                &["main"],
            ),
        );
        assert_eq!(
            new.union().await.access,
            access(
                &[
                    ("orders", &[("main", Access::Admin)]),
                    ("billing", &[("main", Access::Read)]),
                ],
                &["main", "old"],
            )
        );

        // Once the old one is gone, what only it needed is not claimed.
        drop(old);
        let union = claims.union(&id).await.unwrap().access;
        assert_eq!(union, new.union().await.access);
        assert!(!union.databases.contains("old"));

        // Another cluster's claims are its own; with none, there is nothing
        // to grant.
        let other = ClusterId::new("claims-other", ClusterType::Run);
        assert!(claims.union(&other).await.is_none());
        drop(new);
        assert!(claims.union(&id).await.is_none());
    }

    #[tokio::test]
    async fn a_claim_changes_with_its_parse() {
        let claims = AccessClaims::default();
        let id = ClusterId::new("claims-app", ClusterType::Run);
        let first = access(&[("orders", &[("main", Access::Write)])], &["main"]);
        let claim = claims.claim(&id, first.clone());
        assert!(!claim.set(first));
        let second = access(&[("orders", &[("main", Access::Read)])], &["main"]);
        assert!(claim.set(second.clone()));
        assert_eq!(claim.union().await.access, second);
    }

    #[tokio::test]
    async fn one_grant_at_a_time() {
        let claims = AccessClaims::default();
        let id = ClusterId::new("claims-app", ClusterType::Run);
        let claim = claims.claim(&id, AppAccess::default());
        let held = claim.union().await;
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(50), claim.union());
        assert!(waiting.await.is_err());
        drop(held);
        claim.union().await;
    }
}
