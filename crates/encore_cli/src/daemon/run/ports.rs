//! Stable local ports for frontends.
//!
//! A frontend's dev-server origin (`host:port`) is user-facing: browsers key
//! cookies/localStorage to it, and OAuth redirect URIs and bookmarks hardcode
//! it. Services get a fresh OS-allocated port per run (they sit behind the
//! reverse proxy, so it doesn't matter); frontends instead reuse a port
//! persisted in the daemon's management database, keyed by
//! `(app, namespace, frontend)` — the same key local infra is isolated by.
//!
//! [`FrontendPortStore`] is the seam the run orchestrator resolves ports
//! through: the daemon passes a [`StoreFrontendPorts`] bound to the app's
//! management-database rows, and tests (or a store-less daemon) use
//! [`NoopFrontendPorts`], which falls back to fresh allocation.

use crate::daemon::store::DaemonStore;

/// Persisted stable ports for the frontends of one `(app, namespace)`.
///
/// `lookup`/`record` are best-effort: the orchestrator treats a missing or
/// failing store as "no stable port" and falls back to fresh allocation, so a
/// port-persistence problem never blocks a run.
pub trait FrontendPortStore: Send + Sync {
    /// The port previously recorded for `frontend`, if any.
    fn lookup(&self, frontend: &str) -> Option<u16>;
    /// Record `port` as `frontend`'s stable port for future runs.
    fn record(&self, frontend: &str, port: u16);
}

/// A [`FrontendPortStore`] with no persistence: every run allocates fresh
/// ports. Used by tests and when the daemon has no management database.
pub struct NoopFrontendPorts;

impl FrontendPortStore for NoopFrontendPorts {
    fn lookup(&self, _frontend: &str) -> Option<u16> {
        None
    }
    fn record(&self, _frontend: &str, _port: u16) {}
}

/// The management-database-backed [`FrontendPortStore`], bound to one
/// `(app_id, namespace)`.
pub struct StoreFrontendPorts {
    store: DaemonStore,
    app_id: String,
    namespace: String,
}

impl StoreFrontendPorts {
    pub fn new(store: DaemonStore, app_id: String, namespace: String) -> Self {
        Self {
            store,
            app_id,
            namespace,
        }
    }
}

impl FrontendPortStore for StoreFrontendPorts {
    fn lookup(&self, frontend: &str) -> Option<u16> {
        match self
            .store
            .frontend_port(&self.app_id, &self.namespace, frontend)
        {
            Ok(port) => port,
            Err(err) => {
                tracing::warn!(error = %err, frontend, "failed to look up stable frontend port");
                None
            }
        }
    }

    fn record(&self, frontend: &str, port: u16) {
        if let Err(err) =
            self.store
                .record_frontend_port(&self.app_id, &self.namespace, frontend, port)
        {
            tracing::warn!(error = %err, frontend, port, "failed to record stable frontend port");
        }
    }
}
