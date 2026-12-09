//! `Sessions`: the workspaces the daemon has open, each a session from its
//! being opened to its being closed.

use std::time::UNIX_EPOCH;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use v3::__buffa::oneof::stop_session_request::Target;

use super::Api;
use super::workspaces::state_of;
use crate::daemon::app_registry;
use crate::daemon::test::TestClusterDestroyed;
use crate::daemon::workspace::{ClusterTornDown, Workspace};

#[allow(refining_impl_trait)]
impl v3::Sessions for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, v3::ListSessionsRequest>,
    ) -> ServiceResult<v3::ListSessionsResponse> {
        let mut sessions: Vec<v3::Session> = self
            .daemon
            .workspaces
            .sessions()
            .iter()
            .map(|workspace| self.session_of(workspace))
            .collect();
        sessions.sort_by_key(|session| session.started_unix_ms);
        Response::ok(v3::ListSessionsResponse {
            sessions,
            ..Default::default()
        })
    }

    async fn stop(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::StopSessionRequest>,
    ) -> ServiceResult<v3::StopSessionResponse> {
        let request = request.to_owned_message();
        let workspaces = &self.daemon.workspaces;
        // The checkout to stop, and its session if that is what is to be
        // stopped: not when it is the checkout's test session that was
        // named, which goes with the checkout's tests below.
        let (app_root, workspace) = match request.target {
            Some(Target::Session(session)) => {
                let workspace = self.find(&session)?;
                let app_root = workspace.id.app_root.clone();
                (
                    app_root,
                    (!workspace.id.mode.is_test()).then_some(workspace),
                )
            }
            Some(Target::Workspace(workspace)) => {
                let target = self.target(&Some(*workspace).into())?;
                let workspace = workspaces.get(&target.app_root);
                (target.app_root, workspace)
            }
            None => {
                return Err(ConnectError::invalid_argument(
                    "specify the session to stop (by session ID or workspace)",
                ));
            }
        };
        let session = workspace.as_ref().map(|ws| self.session_of(ws));
        let test_session = workspaces
            .test_session(&app_root)
            .map(|ws| self.session_of(&ws));
        use v3::PostgresClusterStop as P;
        let postgres_cluster = match &workspace {
            None => P::POSTGRES_CLUSTER_STOP_NONE,
            Some(workspace) => match workspace.tear_down().await {
                Ok(ClusterTornDown::None) => P::POSTGRES_CLUSTER_STOP_NONE,
                Ok(ClusterTornDown::Stopped) => P::POSTGRES_CLUSTER_STOP_STOPPED,
                Ok(ClusterTornDown::InUse) => P::POSTGRES_CLUSTER_STOP_IN_USE,
                Ok(ClusterTornDown::External) => P::POSTGRES_CLUSTER_STOP_EXTERNAL,
                Err(err) => return Err(ConnectError::unavailable(err)),
            },
        };
        // What it runs for its tests, which would otherwise run on: the test
        // cluster `encore test` leaves running for its next run, above all.
        let test_postgres_cluster = match workspaces.tear_down_tests(&app_root).await {
            Ok(TestClusterDestroyed::None) => P::POSTGRES_CLUSTER_STOP_NONE,
            Ok(TestClusterDestroyed::Destroyed) => P::POSTGRES_CLUSTER_STOP_DESTROYED,
            Ok(TestClusterDestroyed::InUse) => P::POSTGRES_CLUSTER_STOP_IN_USE,
            Err(err) => return Err(ConnectError::unavailable(err)),
        };
        if session.is_none()
            && test_session.is_none()
            && test_postgres_cluster == P::POSTGRES_CLUSTER_STOP_NONE
        {
            return Err(ConnectError::not_found(format!(
                "{} has no session: it is not open",
                app_root.display()
            )));
        }
        Response::ok(v3::StopSessionResponse {
            session: session.into(),
            postgres_cluster: postgres_cluster.into(),
            test_session: test_session.into(),
            test_postgres_cluster: test_postgres_cluster.into(),
            ..Default::default()
        })
    }
}

impl Api {
    /// The open workspace whose session `session` names: by its id, or by
    /// its workspace's ref.
    fn find(&self, session: &str) -> Result<std::sync::Arc<Workspace>, ConnectError> {
        if let Some(workspace) = self.daemon.workspaces.session(session) {
            return Ok(workspace);
        }
        let not_found = || {
            ConnectError::not_found(format!(
                "session {session:?} not found; run `encore run list` to list active sessions"
            ))
        };
        let root = self.root_of(session).map_err(|_| not_found())?;
        self.daemon.workspaces.get(&root).ok_or_else(not_found)
    }

    /// An open workspace as the session it is.
    pub(super) fn session_of(&self, workspace: &Workspace) -> v3::Session {
        let identity = app_registry::identify(&workspace.id.app_root);
        let mut state = state_of(&workspace.state(), &identity);
        state.mcp_url = self.mcp_url();
        state.session = workspace.session.clone();
        v3::Session {
            id: workspace.session.clone(),
            started_unix_ms: workspace
                .started
                .duration_since(UNIX_EPOCH)
                .map(|since| since.as_millis() as u64)
                .unwrap_or_default(),
            state: Some(state).into(),
            test: workspace.id.mode.is_test(),
            app_url: workspace.app_url(),
            ..Default::default()
        }
    }
}
