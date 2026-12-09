//! `Namespaces`: an app's infra namespaces, and forking, emptying and deleting
//! one (see [`namespaces`](crate::daemon::namespaces)).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;

use super::{Api, Target};
use crate::daemon::infra::InfraManager;
use crate::daemon::infra::postgres::{ClusterId, ClusterType};
use crate::daemon::namespaces::{self, Error, Namespaces};
use crate::daemon::run::namespace::check_namespace;

#[allow(refining_impl_trait)]
impl v3::Namespaces for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListNamespacesRequest>,
    ) -> ServiceResult<v3::ListNamespacesResponse> {
        Response::ok(self.namespaces_list(request.to_owned_message())?)
    }

    async fn fork(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ForkNamespaceRequest>,
    ) -> ServiceResult<v3::ForkNamespaceResponse> {
        Response::ok(self.namespaces_fork(request.to_owned_message()).await?)
    }

    async fn empty(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::EmptyNamespaceRequest>,
    ) -> ServiceResult<v3::EmptyNamespaceResponse> {
        Response::ok(self.namespaces_empty(request.to_owned_message()).await?)
    }

    async fn delete(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::DeleteNamespaceRequest>,
    ) -> ServiceResult<v3::DeleteNamespaceResponse> {
        self.namespaces_delete(request.to_owned_message()).await?;
        Response::ok(v3::DeleteNamespaceResponse::default())
    }
}

/// What the handlers do, for the API over the wire and for the MCP server.
impl Api {
    pub(crate) async fn namespaces_delete(
        &self,
        request: v3::DeleteNamespaceRequest,
    ) -> Result<(), ConnectError> {
        let target = self.target(&request.workspace)?;
        if target.namespace.is_none() {
            return Err(ConnectError::invalid_argument(
                "specify the namespace to delete (the current workspace's namespace is never deleted by default)",
            ));
        }
        let ns = namespace_of(&target);
        let open = self.sessions_using(&ns);
        if !open.is_empty() {
            return Err(ConnectError::failed_precondition(format!(
                "namespace {:?} is in use by the open session{} {}; stop {} first",
                ns.namespace,
                if open.len() == 1 { "" } else { "s" },
                open.join(", "),
                if open.len() == 1 { "it" } else { "them" },
            )));
        }
        let infra = infra_for(&target.app_root)?;
        installed()?
            .delete(&ns, &infra)
            .await
            .map_err(connect_error)?;
        Ok(())
    }

    pub(crate) fn namespaces_list(
        &self,
        request: v3::ListNamespacesRequest,
    ) -> Result<v3::ListNamespacesResponse, ConnectError> {
        let identity = self.target(&request.workspace)?.identity();
        let recorded = installed()?
            .list(&identity.key)
            .map_err(|err| ConnectError::internal(format!("list the namespaces: {err}")))?;

        // Which of the app's workspaces use each namespace, and which of
        // those are open.
        let mut users: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        if let Some(apps) = &self.apps {
            for workspace in apps.workspaces(&identity.key).unwrap_or_default() {
                let namespace = apps.identify(Path::new(&workspace.root)).namespace;
                users.entry(namespace).or_default().insert(workspace.name);
            }
        }
        let open: BTreeSet<String> = self
            .daemon
            .workspaces
            .list()
            .into_iter()
            .filter(|ws| ws.id.cluster.name == identity.key)
            .map(|ws| ws.id.cluster.namespace.clone())
            .collect();

        let mut namespaces: BTreeMap<String, v3::Namespace> = recorded
            .into_iter()
            .map(|listed| {
                let namespace = v3::Namespace {
                    name: listed.name.clone(),
                    parent: listed.parent.unwrap_or_default(),
                    forked_unix_ms: listed.forked_at_ms.unwrap_or_default(),
                    recorded: listed.recorded,
                    ..Default::default()
                };
                (listed.name, namespace)
            })
            .collect();
        // A workspace's namespace that has neither data nor a record yet is
        // still one of the app's.
        for name in users.keys() {
            namespaces
                .entry(name.clone())
                .or_insert_with(|| v3::Namespace {
                    name: name.clone(),
                    ..Default::default()
                });
        }
        for (name, namespace) in &mut namespaces {
            namespace.workspaces = users
                .get(name)
                .map(|users| users.iter().cloned().collect())
                .unwrap_or_default();
            namespace.open = open.contains(name);
        }
        Ok(v3::ListNamespacesResponse {
            namespaces: namespaces.into_values().collect(),
            ..Default::default()
        })
    }

    pub(crate) async fn namespaces_fork(
        &self,
        request: v3::ForkNamespaceRequest,
    ) -> Result<v3::ForkNamespaceResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let (parent, replace) = (request.parent.as_str(), request.replace);
        check_namespace(parent).map_err(ConnectError::invalid_argument)?;
        let ns = namespace_of(&target);
        let infra = infra_for(&target.app_root)?;
        let namespaces = installed()?;
        // Refused before anything is stopped for it.
        namespaces
            .check_fork(parent, &ns, &infra, replace)
            .await
            .map_err(connect_error)?;
        let stopped_sessions = self.stop_sessions_using(&ns).await;
        let forked = namespaces
            .fork(parent, &ns, &infra, replace)
            .await
            .map_err(connect_error)?;
        Ok(v3::ForkNamespaceResponse {
            namespace: ns.namespace,
            parent: forked.parent,
            postgres: forked.postgres,
            clickhouse: forked.clickhouse,
            redis: forked.redis,
            buckets: forked.buckets as u32,
            took_ms: forked.took.as_millis() as u64,
            stopped_sessions,
            ..Default::default()
        })
    }

    pub(crate) async fn namespaces_empty(
        &self,
        request: v3::EmptyNamespaceRequest,
    ) -> Result<v3::EmptyNamespaceResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let ns = namespace_of(&target);
        let infra = infra_for(&target.app_root)?;
        let namespaces = installed()?;
        let stopped_sessions = self.stop_sessions_using(&ns).await;
        namespaces.empty(&ns, &infra).await.map_err(connect_error)?;
        Ok(v3::EmptyNamespaceResponse {
            namespace: ns.namespace,
            stopped_sessions,
            ..Default::default()
        })
    }

    /// The open sessions of the workspaces that use the namespace `ns`, by id.
    fn sessions_using(&self, ns: &ClusterId) -> Vec<String> {
        self.daemon
            .workspaces
            .list()
            .into_iter()
            .filter(|ws| ws.id.cluster == *ns)
            .map(|ws| ws.session.clone())
            .collect()
    }

    /// Stops the open sessions of the workspaces that use the namespace `ns`,
    /// returning their ids.
    async fn stop_sessions_using(&self, ns: &ClusterId) -> Vec<String> {
        let using: Vec<_> = self
            .daemon
            .workspaces
            .list()
            .into_iter()
            .filter(|ws| ws.id.cluster == *ns)
            .collect();
        let mut stopped = Vec::new();
        for workspace in using {
            tracing::info!(session = %workspace.session, namespace = %ns.namespace, "stopping a session to change its namespace's data");
            workspace.stop().await;
            stopped.push(workspace.session.clone());
        }
        stopped
    }
}

/// The namespace a request is about: the one it names, else the workspace's.
fn namespace_of(target: &Target) -> ClusterId {
    let identity = target.identity();
    let namespace = target.namespace.clone().unwrap_or(identity.namespace);
    ClusterId::with_namespace(identity.key, namespace, ClusterType::Run)
}

/// The daemon's namespaces.
pub(super) fn installed() -> Result<&'static Arc<Namespaces>, ConnectError> {
    namespaces::installed().ok_or_else(|| {
        ConnectError::failed_precondition(
            "cannot access namespaces: the daemon management database is unavailable",
        )
    })
}

/// The infrastructure the app's settings say to use.
pub(super) fn infra_for(app_root: &Path) -> Result<InfraManager, ConnectError> {
    namespaces::infra_for(app_root)
        .map(|(infra, _)| infra)
        .map_err(ConnectError::invalid_argument)
}

fn connect_error(err: Error) -> ConnectError {
    match err {
        Error::Itself => ConnectError::invalid_argument(err.to_string()),
        Error::NothingToFork(_) => ConnectError::not_found(err.to_string()),
        Error::HasData(_) | Error::Unsupported | Error::InUse { .. } => {
            ConnectError::failed_precondition(err.to_string())
        }
        Error::Store(_) | Error::Failed(_) | Error::NotRemoved { .. } => {
            ConnectError::internal(err.to_string())
        }
    }
}
