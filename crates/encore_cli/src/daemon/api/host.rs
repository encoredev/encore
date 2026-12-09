//! `Host`: what the daemon knows about the machine, rather than about an app.

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use encore_devdash::editors;
use encore_platform::{CredentialStore, Credentials, Identity};
use v3::__buffa::oneof::account_response::Identity as AccountIdentity;

use super::Api;
use crate::daemon::identity;
use crate::daemon::infra::postgres::usage::ClusterUsage;

#[allow(refining_impl_trait)]
impl v3::Host for Api {
    async fn version(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, v3::VersionRequest>,
    ) -> ServiceResult<v3::VersionResponse> {
        let mut response = identity::Identity::current().to_response();
        response.idle = self.idle();
        response.mcp_url = self.mcp_url();
        Response::ok(response)
    }

    async fn list_editors(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, v3::ListEditorsRequest>,
    ) -> ServiceResult<v3::ListEditorsResponse> {
        Response::ok(v3::ListEditorsResponse {
            editors: editors::list(),
            ..Default::default()
        })
    }

    async fn open_editor(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::OpenEditorRequest>,
    ) -> ServiceResult<v3::OpenEditorResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        // A file of the app's, and no other: the path is a browser's to give.
        let file = encore_devdash::local_path(&request.file).ok_or_else(|| {
            ConnectError::invalid_argument("file path must stay inside the app directory")
        })?;
        editors::open(
            &request.editor,
            &target.app_root.join(file),
            request.start_line,
            request.start_col,
        )
        .map_err(|err| ConnectError::failed_precondition(err.to_string()))?;
        Response::ok(v3::OpenEditorResponse::default())
    }

    async fn account(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, v3::AccountRequest>,
    ) -> ServiceResult<v3::AccountResponse> {
        // Read on every request rather than once: `encore auth login` and
        // `logout` change the file under a running daemon.
        let credentials = CredentialStore::from_env()
            .and_then(|store| store.load())
            .map_err(|err| ConnectError::failed_precondition(err.to_string()))?;
        Response::ok(account_of(credentials))
    }
}

impl Api {
    /// Whether a restart of the daemon would stop nothing: no request is in
    /// flight on the local socket but `Host.Version`, and nothing runs between
    /// requests. Test runs and `encore exec` sessions are each held open by
    /// streams, so they are requests.
    fn idle(&self) -> bool {
        self.requests.none()
            && !self.daemon.jobs.running()
            // A component downloading, which a restart would cut short.
            && crate::components::Installer::global().downloads().is_empty()
            && !self
                .migrations
                .as_ref()
                .is_some_and(|migrations| migrations.running())
            // A connection to Postgres, whoever has it open: a running app,
            // `encore postgres shell`, a database client.
            && !ClusterUsage::global().held()
            && !self.daemon.workspaces.sessions().iter().any(|workspace| {
                self.session_of(workspace)
                    .state
                    .as_option()
                    .is_some_and(runs_something)
            })
    }
}

/// Whether a session in `state` runs something a restart would stop: a
/// service or frontend, a client attached (`encore run`, an agent), or a job
/// such as a test run. A session with nothing running is only kept open, and
/// a restart loses nothing of it that isn't made again.
fn runs_something(state: &v3::State) -> bool {
    !state.clients.is_empty()
        || state.units.iter().any(crate::unit_running)
        || state.jobs.iter().any(|job| job.state == "running")
}

/// Who stored credentials authenticate as, or no one for none.
fn account_of(credentials: Option<Credentials>) -> v3::AccountResponse {
    let identity = credentials.map(|credentials| match credentials.identity() {
        Identity::User { email } => AccountIdentity::User(Box::new(v3::AccountUser {
            email,
            ..Default::default()
        })),
        Identity::App { slug } => AccountIdentity::App(Box::new(v3::AccountApp {
            slug,
            ..Default::default()
        })),
    });
    v3::AccountResponse {
        identity,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Credentials as the credential file holds them.
    fn stored(json: &str) -> Credentials {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_user_is_named_by_their_email() {
        let response = account_of(Some(stored(
            r#"{"access_token":"t","actor":"u1","email":"ada@example.com"}"#,
        )));
        match response.identity {
            Some(AccountIdentity::User(user)) => assert_eq!(user.email, "ada@example.com"),
            other => panic!("expected a user, got {other:?}"),
        }
    }

    #[test]
    fn an_app_key_is_named_by_its_app() {
        let response = account_of(Some(stored(
            r#"{"access_token":"t","actor":"a1","app_slug":"shop-ab12"}"#,
        )));
        match response.identity {
            Some(AccountIdentity::App(app)) => assert_eq!(app.slug, "shop-ab12"),
            other => panic!("expected an app, got {other:?}"),
        }
    }

    #[test]
    fn no_credentials_is_no_one() {
        assert!(account_of(None).identity.is_none());
    }

    #[test]
    fn a_session_only_kept_open_runs_nothing() {
        let idle = v3::State {
            units: vec![v3::UnitState {
                state: v3::UnitStatus::UNIT_STATUS_INACTIVE.into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(!runs_something(&idle));
        assert!(!runs_something(&v3::State::default()));
    }

    #[test]
    fn a_client_a_unit_or_a_job_is_something_running() {
        let client = v3::State {
            clients: vec![v3::Client::default()],
            ..Default::default()
        };
        let unit = v3::State {
            units: vec![v3::UnitState {
                state: v3::UnitStatus::UNIT_STATUS_ACTIVE.into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let job = v3::State {
            jobs: vec![v3::Job {
                state: "running".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        for state in [client, unit, job] {
            assert!(runs_something(&state), "{state:?}");
        }
    }
}
