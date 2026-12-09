//! `Apps`: the apps on this machine and the checkouts of each.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use encore_daemon_api as v3;
use encore_platform::{
    AuthError, CredentialStore, PlatformClient, PlatformConfig, TokenSource, rollout,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::{Api, namespaces, workspace_at};
use crate::daemon::VERSION;
use crate::daemon::app_registry::{self, AppEntry, WorkspaceEntry};
use crate::daemon::appref;
use crate::daemon::checkouts;
use crate::daemon::pb;
use crate::daemon::run::namespace::{self, DEFAULT_WORKTREE, app_dir_name, check_namespace};
use crate::daemon::workspace::Workspace;
use v3::__buffa::oneof::workspace_ref::By;

/// How often a watched list is looked at again.
const WATCH_EVERY: Duration = Duration::from_secs(1);

#[allow(refining_impl_trait)]
impl v3::Apps for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, v3::ListAppsRequest>,
    ) -> ServiceResult<v3::ListAppsResponse> {
        Response::ok(v3::ListAppsResponse {
            apps: self.apps().await?,
            ..Default::default()
        })
    }

    async fn watch(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, v3::WatchAppsRequest>,
    ) -> ServiceResult<ServiceStream<v3::App>> {
        let (tx, rx) = mpsc::channel(16);
        let api = self.clone();
        tokio::spawn(async move {
            // What the client was last sent of each app, by id.
            let mut sent: BTreeMap<String, v3::App> = BTreeMap::new();
            let mut ticker = tokio::time::interval(WATCH_EVERY);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick() => {}
                    _ = tx.closed() => return,
                    _ = api.daemon.shutdown.cancelled() => return,
                }
                let apps = match api.apps().await {
                    Ok(apps) => apps,
                    Err(err) => {
                        let _ = tx.send(Err(err)).await;
                        return;
                    }
                };
                let mut gone = sent.clone();
                for app in apps {
                    gone.remove(&app.id);
                    if sent.get(&app.id) == Some(&app) {
                        continue;
                    }
                    sent.insert(app.id.clone(), app.clone());
                    if tx.send(Ok(app)).await.is_err() {
                        return;
                    }
                }
                // An app with no checkout left is said to be that, once.
                for (id, app) in gone {
                    sent.remove(&id);
                    let left = v3::App {
                        workspaces: Vec::new(),
                        ..app
                    };
                    if tx.send(Ok(left)).await.is_err() {
                        return;
                    }
                }
            }
        });
        Response::stream_ok(ReceiverStream::new(rx))
    }

    async fn track(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::TrackAppRequest>,
    ) -> ServiceResult<v3::TrackAppResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        if !encore_lib::paths::is_app_root(&target.app_root) {
            return Err(ConnectError::invalid_argument(format!(
                "{} is not an Encore app",
                target.app_root.display()
            )));
        }
        let root = target.app_root;
        let identity = match self.apps.clone() {
            Some(apps) => tokio::task::spawn_blocking(move || apps.track(&root))
                .await
                .map_err(|err| ConnectError::internal(err.to_string()))?,
            None => app_registry::Identity::derived(&root),
        };
        let app_id = identity.app_id().to_string();
        let dashboard_url = self
            .http
            .get()
            .map(|base| crate::daemon::dash::workspace_url(base, &identity.app_ref()))
            .unwrap_or_default();
        Response::ok(v3::TrackAppResponse {
            app_id,
            dashboard_url,
            ..Default::default()
        })
    }

    async fn forget(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ForgetWorkspaceRequest>,
    ) -> ServiceResult<v3::ForgetWorkspaceResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        // One that is open would only be recorded again by whatever next
        // looked at it, and be missing from the list meanwhile.
        if self.daemon.workspaces.get(&target.app_root).is_some() {
            return Err(ConnectError::failed_precondition(
                "workspace is open; stop it before forgetting it",
            ));
        }
        let Some(apps) = self.apps.clone() else {
            return Response::ok(v3::ForgetWorkspaceResponse::default());
        };
        let forgotten = tokio::task::spawn_blocking(move || apps.forget(&target.app_root))
            .await
            .map_err(|err| ConnectError::internal(err.to_string()))?
            .map_err(|err| ConnectError::internal(format!("failed to forget workspace: {err}")))?;
        Response::ok(v3::ForgetWorkspaceResponse {
            forgotten,
            ..Default::default()
        })
    }

    async fn create_workspace(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::CreateWorkspaceRequest>,
    ) -> ServiceResult<v3::CreateWorkspaceResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        check_app(&target.app_root)?;
        let copy_from = Some(request.copy_from.clone()).filter(|ns| !ns.is_empty());
        if copy_from.is_some() && request.empty {
            return Err(ConnectError::invalid_argument(
                "copy_from and empty are each a way to start; give one",
            ));
        }
        if let Some(parent) = &copy_from {
            check_namespace(parent).map_err(ConnectError::invalid_argument)?;
        }
        let Some(apps) = self.apps.clone() else {
            return Err(ConnectError::failed_precondition(
                "the daemon keeps no record of apps to add a workspace to",
            ));
        };

        // Made and recorded off the runtime: it runs version control.
        let (made, shared) = {
            let apps = apps.clone();
            let request = request.clone();
            blocking(move || {
                let from = apps.identify(&target.app_root);
                let taken = apps
                    .workspaces(&from.key)
                    .map_err(|err| ConnectError::internal(err.to_string()))?
                    .into_iter()
                    .any(|workspace| workspace.name == request.name);
                if taken {
                    return Err(ConnectError::already_exists(format!(
                        "the app has a workspace called {:?} already",
                        request.name
                    )));
                }
                let path = (!request.path.is_empty()).then(|| Path::new(&request.path));
                let root = checkouts::add(
                    &from.app_root,
                    &from.key,
                    &checkouts::New {
                        name: &request.name,
                        revision: &request.revision,
                        path,
                    },
                )
                .map_err(checkout_error)?;
                // A revision from before the app was there, or after it moved.
                if check_app(&root).is_err() {
                    if let Err(undo) = checkouts::remove(&root, true) {
                        tracing::warn!(error = %undo, app_root = %root.display(), "could not remove a checkout with no app in it");
                    }
                    return Err(ConnectError::failed_precondition(format!(
                        "there is no Encore app at {} in that revision",
                        root.display()
                    )));
                }
                let made = apps.track(&root);
                // Asked only when its data is to be changed, and then it must
                // be known: a namespace another workspace uses has that
                // workspace's data in it.
                let changes_data = !request.copy_from.is_empty() || request.empty;
                let shared = match changes_data {
                    true => shares_namespace(&apps, &made),
                    false => Ok(false),
                };
                match shared {
                    Ok(shared) => Ok((made, shared)),
                    Err(err) => {
                        if let Err(undo) = checkouts::remove(&made.app_root, true)
                            .map_err(|err| err.to_string())
                            .and_then(|()| apps.forget(&made.app_root).map_err(|err| err.to_string()))
                        {
                            tracing::warn!(error = %undo, app_root = %made.app_root.display(), "could not remove a workspace whose data could not be set up");
                        }
                        Err(err)
                    }
                }
            })
            .await?
        };

        // Its data, as asked. A checkout whose data could not be is no use,
        // and is removed again.
        let data = async {
            if copy_from.is_none() && !request.empty {
                return Ok(());
            }
            if shared {
                return Err(ConnectError::failed_precondition(format!(
                    "the new workspace's namespace {:?} is another workspace's too; \
                     its data is left as it is",
                    made.namespace
                )));
            }
            let workspace = workspace_at(&made.app_root);
            match &copy_from {
                Some(parent) if *parent != made.namespace => {
                    // What is there was left by a checkout that is gone: no
                    // other workspace uses it.
                    self.namespaces_fork(v3::ForkNamespaceRequest {
                        workspace,
                        parent: parent.clone(),
                        replace: true,
                        ..Default::default()
                    })
                    .await?;
                }
                Some(_) => {}
                None => {
                    self.namespaces_empty(v3::EmptyNamespaceRequest {
                        workspace,
                        ..Default::default()
                    })
                    .await?;
                }
            }
            Ok(())
        };
        if let Err(err) = data.await {
            let root = made.app_root.clone();
            let undone = blocking(move || {
                checkouts::remove(&root, true).map_err(checkout_error)?;
                apps.forget(&root)
                    .map_err(|err| ConnectError::internal(err.to_string()))
            })
            .await;
            if let Err(undo) = undone {
                tracing::warn!(error = %undo, app_root = %made.app_root.display(), "could not remove a workspace whose data could not be set up");
            }
            return Err(err);
        }

        let workspace = v3::Workspace {
            r#ref: made.app_ref(),
            name: made.workspace.clone(),
            app_root: made.app_root.to_string_lossy().into_owned(),
            vcs: namespace::current_worktree(&made.app_root)
                .vcs
                .as_str()
                .to_string(),
            namespace: made.namespace.clone(),
            mcp_url: self.mcp_url(),
            ..Default::default()
        };
        Response::ok(v3::CreateWorkspaceResponse {
            workspace: buffa::MessageField::some(workspace),
            ..Default::default()
        })
    }

    async fn list_revisions(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListRevisionsRequest>,
    ) -> ServiceResult<v3::ListRevisionsResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let (vcs, mut revisions) =
            blocking(move || checkouts::revisions(&target.app_root).map_err(checkout_error))
                .await?;
        if request.limit > 0 {
            revisions.truncate(request.limit as usize);
        }
        Response::ok(v3::ListRevisionsResponse {
            vcs: vcs.as_str().to_string(),
            revisions: revisions
                .into_iter()
                .map(|revision| v3::Revision {
                    name: revision.name,
                    remote: revision.remote,
                    commit: revision.commit,
                    summary: revision.summary,
                    committed_unix_ms: revision.committed_unix_ms,
                    current: revision.current,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    async fn remove_workspace(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::RemoveWorkspaceRequest>,
    ) -> ServiceResult<v3::RemoveWorkspaceResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        // A workspace named by its ref is one the registry recorded as the
        // app's, and stays removable with its `encore.app.json` deleted or
        // moved in a change not committed, as long as its folder is still
        // that checkout. One named by its directory has to be an app.
        let reference = match request.workspace.as_option().and_then(|w| w.by.as_ref()) {
            Some(By::Ref(reference)) if !reference.is_empty() => Some(reference.clone()),
            _ => None,
        };
        match reference {
            Some(reference) if !encore_lib::paths::is_app_root(&target.app_root) => {
                self.check_recorded(&reference, &target.app_root)?
            }
            _ => check_app(&target.app_root)?,
        }
        // Its test session runs out of the checkout as much as `encore run`'s
        // does.
        let workspaces = &self.daemon.workspaces;
        if workspaces.get(&target.app_root).is_some()
            || workspaces.test_session(&target.app_root).is_some()
        {
            return Err(ConnectError::failed_precondition(
                "workspace is open; stop it before removing it",
            ));
        }
        let apps = self.apps.clone();
        let root = target.app_root.clone();
        let wants_delete = request.delete_data;
        let (identity, shared) = blocking(move || {
            let identity = app_registry::identify(&root);
            // Without a record of the app's workspaces, any of them might.
            let shared = match (&apps, wants_delete) {
                (_, false) => false,
                (Some(apps), true) => shares_namespace(apps, &identity)?,
                (None, true) => true,
            };
            Ok((identity, shared))
        })
        .await?;
        let delete_data = request.delete_data && !shared && identity.namespace != DEFAULT_WORKTREE;
        // The app's settings say where its data is, and are read before the
        // checkout they are in goes.
        let infra = match delete_data {
            true => Some(namespaces::infra_for(&identity.app_root)?),
            false => None,
        };

        let (root, force) = (identity.app_root.clone(), request.force);
        blocking(move || checkouts::remove(&root, force).map_err(checkout_error)).await?;
        if let Some(infra) = infra {
            let ns = identity.cluster(crate::daemon::infra::postgres::ClusterType::Run);
            namespaces::installed()?
                .delete(&ns, &infra)
                .await
                .map_err(|err| {
                    ConnectError::internal(format!(
                        "the workspace was removed, but its namespace {:?} was not: {err}",
                        ns.namespace,
                    ))
                })?;
        }
        if let Some(apps) = self.apps.clone() {
            let root = identity.app_root.clone();
            blocking(move || {
                apps.forget(&root)
                    .map_err(|err| ConnectError::internal(err.to_string()))
            })
            .await?;
        }
        Response::ok(v3::RemoveWorkspaceResponse {
            data_deleted: delete_data,
            ..Default::default()
        })
    }

    async fn deployed(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::AppDeployedRequest>,
    ) -> ServiceResult<v3::AppDeployedResponse> {
        let request = request.to_owned_message();
        let unavailable = |err: &dyn std::fmt::Display| ConnectError::unavailable(err.to_string());
        let client = PlatformConfig::from_env(VERSION.as_str())
            .and_then(PlatformClient::new)
            .map_err(|err| unavailable(&err))?;
        // Read on every request, as `Host.Account` does: `encore auth login`
        // and `logout` change the file under a running daemon.
        let store = CredentialStore::from_env().map_err(|err| unavailable(&err))?;
        let token = TokenSource::new(store, client.clone())
            .access_token()
            .await
            .map_err(|err| match err {
                // Logged out, as `secrets::Missed::no_token` decides it: a
                // platform that could not be reached to refresh is not that.
                AuthError::NotLoggedIn | AuthError::SessionExpired => {
                    ConnectError::unauthenticated(err.to_string())
                }
                other => unavailable(&other),
            })?;
        let deployed = rollout::deployed(&client, &token, &request.app_id)
            .await
            .map_err(|err| unavailable(&err))?;
        Response::ok(v3::AppDeployedResponse {
            deployed,
            ..Default::default()
        })
    }
}

impl Api {
    /// Refuses a ref whose recorded folder is no longer the checkout it was:
    /// its app is gone from it, and so is the breadcrumb the registry left
    /// there, as when the folder was deleted and another checkout made at
    /// the same path.
    fn check_recorded(&self, reference: &str, root: &Path) -> Result<(), ConnectError> {
        let parsed = appref::parse(reference)
            .map_err(|err| ConnectError::invalid_argument(err.to_string()))?;
        let recorded = self
            .apps
            .as_ref()
            .and_then(|apps| apps.find(&parsed.app_id, &parsed.worktree).ok().flatten());
        match recorded {
            Some(entry) if app_registry::holds_breadcrumb(root, &entry.app_key, &entry.name) => {
                Ok(())
            }
            _ => Err(ConnectError::failed_precondition(format!(
                "{} is no longer the checkout recorded as {reference}: neither its app nor \
                 Encore's mark is in it",
                root.display()
            ))),
        }
    }

    /// Every app with a checkout that is still there, the most recently used
    /// first.
    async fn apps(&self) -> Result<Vec<v3::App>, ConnectError> {
        let Some(registry) = self.apps.clone() else {
            // Nothing is remembered, so the apps are the ones that are open.
            return Ok(self.open_apps());
        };
        // It looks at the disk for each checkout it knows.
        let entries = tokio::task::spawn_blocking(move || {
            let entries = registry.list()?;
            // The namespace is each checkout's own to set, so it is read
            // from there.
            let namespaces: BTreeMap<String, String> = entries
                .iter()
                .flat_map(|app| &app.workspaces)
                .map(|workspace| {
                    let identity = registry.identify(Path::new(&workspace.root));
                    (workspace.root.clone(), identity.namespace)
                })
                .collect();
            Ok::<_, crate::daemon::store::StoreError>((entries, namespaces))
        })
        .await
        .map_err(|err| ConnectError::internal(err.to_string()))?
        .map_err(|err| ConnectError::internal(format!("failed to list apps: {err}")))?;
        let (entries, namespaces) = entries;
        Ok(entries
            .into_iter()
            .map(|app| self.app(app, &namespaces))
            .collect())
    }

    fn app(&self, entry: AppEntry, namespaces: &BTreeMap<String, String>) -> v3::App {
        // Named for its main checkout, or failing one for whichever is first.
        let named_for = entry
            .workspaces
            .iter()
            .find(|workspace| workspace.name == DEFAULT_WORKTREE)
            .or(entry.workspaces.first());
        v3::App {
            id: entry.app_id().to_string(),
            name: named_for
                .map(|workspace| app_dir_name(Path::new(&workspace.root)))
                .unwrap_or_default(),
            linked: entry.cloud_id.is_some(),
            workspaces: entry
                .workspaces
                .iter()
                .map(|workspace| {
                    let namespace = namespaces.get(&workspace.root).cloned();
                    self.workspace(workspace, namespace.unwrap_or_default())
                })
                .collect(),
            ..Default::default()
        }
    }

    fn workspace(&self, entry: &WorkspaceEntry, namespace: String) -> v3::Workspace {
        let mut workspace = v3::Workspace {
            r#ref: workspace_ref(&entry.app_id, &entry.name),
            name: entry.name.clone(),
            app_root: entry.root.clone(),
            vcs: entry.vcs.clone(),
            namespace,
            last_seen_unix_ms: unix_ms(&entry.last_seen_at),
            mcp_url: self.mcp_url(),
            ..Default::default()
        };
        if let Some(open) = self.daemon.workspaces.get(Path::new(&entry.root)) {
            fill_open(&mut workspace, &open);
        }
        workspace
    }

    /// The open workspaces as a list of apps: what there is to list when the
    /// daemon has no record of apps.
    fn open_apps(&self) -> Vec<v3::App> {
        let mut apps: BTreeMap<String, v3::App> = BTreeMap::new();
        for open in self.daemon.workspaces.list() {
            let identity = app_registry::identify(&open.id.app_root);
            let mut workspace = v3::Workspace {
                r#ref: identity.app_ref(),
                mcp_url: self.mcp_url(),
                name: identity.workspace.clone(),
                app_root: identity.app_root.to_string_lossy().into_owned(),
                namespace: identity.namespace.clone(),
                ..Default::default()
            };
            fill_open(&mut workspace, &open);
            let app = apps
                .entry(identity.app_id().to_string())
                .or_insert_with(|| v3::App {
                    id: identity.app_id().to_string(),
                    name: app_dir_name(&identity.app_root),
                    linked: identity.cloud_id.is_some(),
                    ..Default::default()
                });
            app.workspaces.push(workspace);
        }
        apps.into_values().collect()
    }
}

/// Runs `f`, which runs version control or looks at the disk, off the async
/// runtime.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ConnectError> + Send + 'static,
) -> Result<T, ConnectError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|err| ConnectError::internal(err.to_string()))?
}

/// Whether another of the app's workspaces keeps its data in `identity`'s
/// namespace. An error when the registry can't say, so that a namespace's
/// data is never changed on the guess that no one else uses it.
fn shares_namespace(
    apps: &app_registry::AppRegistry,
    identity: &app_registry::Identity,
) -> Result<bool, ConnectError> {
    let workspaces = apps.workspaces(&identity.key).map_err(|err| {
        ConnectError::unavailable(format!(
            "could not tell which workspaces use namespace {:?}: {err}",
            identity.namespace
        ))
    })?;
    Ok(workspaces
        .into_iter()
        .filter(|workspace| Path::new(&workspace.root) != identity.app_root)
        .any(|workspace| apps.identify(Path::new(&workspace.root)).namespace == identity.namespace))
}

/// Refuses a directory that is not an Encore app: workspaces are an app's
/// checkouts, and no other repository's are made or removed here.
fn check_app(app_root: &Path) -> Result<(), ConnectError> {
    if encore_lib::paths::is_app_root(app_root) {
        return Ok(());
    }
    Err(ConnectError::invalid_argument(format!(
        "{} is not an Encore app",
        app_root.display()
    )))
}

/// A checkout that could not be made or removed, as this API says it.
fn checkout_error(err: checkouts::Error) -> ConnectError {
    use checkouts::Error;
    match err {
        Error::Name(_) | Error::Invalid(_) => ConnectError::invalid_argument(err.to_string()),
        Error::Exists(_) => ConnectError::already_exists(err.to_string()),
        Error::NotVersioned(_) | Error::Main | Error::Changed(_) => {
            ConnectError::failed_precondition(err.to_string())
        }
        Error::Failed(_) => ConnectError::failed_precondition(err.to_string()),
    }
}

/// What names the workspace `name` of the app `app_id`.
pub(super) fn workspace_ref(app_id: &str, name: &str) -> String {
    if name == DEFAULT_WORKTREE {
        app_id.to_string()
    } else {
        format!("{app_id}#{name}")
    }
}

/// Fills in what is known of a workspace only while it is open.
fn fill_open(workspace: &mut v3::Workspace, open: &Workspace) {
    let state = open.state();
    workspace.open = state.open;
    workspace.session = open.session.clone();
    workspace.running = state
        .services
        .iter()
        .filter(|unit| {
            !matches!(
                pb::RunUnitState::try_from(unit.state),
                Ok(pb::RunUnitState::Inactive
                    | pb::RunUnitState::Failed
                    | pb::RunUnitState::Unspecified)
            )
        })
        .count() as u32;
    workspace.problems = state.problems.len() as u32;
    workspace.clients = state.clients.len() as u32;
}

/// The management database's `datetime('now')` — UTC, to the second — as
/// milliseconds since the Unix epoch. 0 for one that does not read as that.
fn unix_ms(datetime: &str) -> u64 {
    chrono::NaiveDateTime::parse_from_str(datetime, "%Y-%m-%d %H:%M:%S")
        .map(|at| at.and_utc().timestamp_millis().max(0) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_time_reads_as_milliseconds() {
        assert_eq!(unix_ms("1970-01-01 00:00:01"), 1_000);
        assert_eq!(unix_ms("2026-10-06 20:49:35"), 1_791_319_775_000);
        assert_eq!(unix_ms("not a time"), 0);
    }

    #[test]
    fn the_default_workspace_is_named_by_its_app_alone() {
        assert_eq!(workspace_ref("shop-ab12", "default"), "shop-ab12");
        assert_eq!(workspace_ref("shop-ab12", "feature"), "shop-ab12#feature");
    }
}
