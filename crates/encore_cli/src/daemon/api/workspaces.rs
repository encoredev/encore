//! `Workspaces`: what one workspace is doing, the stream that keeps a client
//! up to date with it, and what a client can ask of it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use encore_daemon_api as v3;
use prost::Message as _;
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::ReceiverStream;
use v3::__buffa::oneof::attach_message::Msg;
use v3::__buffa::oneof::call_grpc_message::Msg as GrpcMsg;
use v3::__buffa::oneof::event::Kind;

use super::apps::workspace_ref;
use super::{Api, Target, status, up};
use crate::daemon::pb::{self, RunMessage, run_command};
use crate::daemon::trace::LogQuery;
use crate::daemon::workspace::{self, ClientParams, Workspace, plain, query};
use crate::daemon::{app_registry, run, screenshot};

/// How many stored records are read and sent at a time.
const PAGE: u32 = 500;

/// What `Workspaces.Prepare` answers for the checkout at `app_root`: which app
/// it is, and what the developer should be told. The warnings are returned
/// rather than only logged, which is why the call exists.
async fn prepare(daemon: &crate::daemon::DaemonService, app_root: PathBuf) -> v3::PrepareResponse {
    // Which app this is, is the daemon's to say: the command is handed the
    // reference to open its orchestration stream with.
    let identity = app_registry::track(&app_root);
    let mut warnings: Vec<String> = app_registry::take_notice(&app_root).into_iter().collect();
    // Primed now, so that the orchestration stream the command opens afterwards
    // primes again with a validator check (which the platform answers with a
    // `304` once nothing has changed) rather than a second decrypt of every
    // value.
    let secrets = crate::daemon::secrets::SecretsForRun::new(app_root, daemon.secrets.clone());
    warnings.extend(secrets.prime().await);
    v3::PrepareResponse {
        warnings,
        r#ref: identity.app_ref(),
        ..Default::default()
    }
}

#[allow(refining_impl_trait)]
impl v3::Workspaces for Api {
    async fn get_state(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetStateRequest>,
    ) -> ServiceResult<v3::State> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let mut state = match self.daemon.workspaces.get(&target.app_root) {
            Some(workspace) => {
                // What is running may be older than the source: say so, which
                // means knowing what the source is.
                workspace.sync().await;
                workspace.state()
            }
            // What the checkout's parse found, if it has one going: no
            // session is opened, nor a parse started, to say so.
            None => {
                self.daemon
                    .workspaces
                    .closed_state(&target.app_root, false)
                    .await
            }
        };
        // Jobs run whether or not the app is open: a test run brings its own
        // infrastructure.
        state.jobs = self.daemon.jobs.list(&target.app_root);
        let mut state = self.state_for(&state, &target.identity());
        if request.stats_history
            && state.open
            && let Some(open) = self.daemon.workspaces.get(&target.app_root)
        {
            state.stats_history = open.with_state(|doc| doc.stats_history().map(up).collect());
        }
        Response::ok(state)
    }

    async fn get_metadata(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetMetadataRequest>,
    ) -> ServiceResult<v3::Metadata> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let app = self.parsed(&target).await?;
        let (data, repo_info) = (app.data.encode_to_vec(), app.repo.encode_to_vec());
        let revision = revision(&data, &repo_info);
        if revision == request.have_revision {
            return Response::ok(v3::Metadata {
                revision,
                unchanged: true,
                ..Default::default()
            });
        }
        Response::ok(v3::Metadata {
            revision,
            data,
            repo_info,
            ..Default::default()
        })
    }

    async fn get_test_commands(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetTestCommandsRequest>,
    ) -> ServiceResult<v3::GetTestCommandsResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        // Note the app as used, best-effort (as `run`). Its services are
        // prepared from its root as its parse names it: canonical, so that
        // their directories are under it. The client's may be another name
        // for it, such as Windows' 8.3 one.
        let app_root = app_registry::track(&target.app_root).app_root;
        let service_set = match request.services.as_str() {
            "" => None,
            expr => Some(
                encore_lib::settings::ResolvedSettings::for_app(&app_root)
                    .map_err(|e| ConnectError::internal(format!("load app config: {e}")))?
                    .parse_service_set(expr)
                    .map_err(|e| {
                        ConnectError::invalid_argument(format!(
                            "invalid --services expression {expr:?}: {e}"
                        ))
                    })?,
            ),
        };
        let reporting = match request.reporting.as_option() {
            Some(r) => {
                let dir = PathBuf::from(&r.dir);
                if !dir.is_absolute() {
                    return Err(ConnectError::invalid_argument(format!(
                        "the report directory {:?} is not absolute",
                        r.dir
                    )));
                }
                Some(crate::daemon::test::strategy::ReportRequest {
                    dir,
                    coverage: r.coverage,
                })
            }
            None => None,
        };
        let env = crate::daemon::app_environment(&app_root, &request.environ);
        // The secrets the app's `.env` values read, as tests are given them.
        let resolver = crate::daemon::secrets::SecretsForRun::new(
            app_root.clone(),
            self.daemon.secrets.clone(),
        );
        let primed = resolver.prime().await;
        let secrets = resolver
            .for_tests()
            .map_err(|err| ConnectError::failed_precondition(err.to_string()))?;
        let (targets, mut notes) = crate::daemon::test::strategy::resolve_test_commands(
            &self.daemon.workspaces,
            &app_root,
            service_set,
            reporting,
            env,
            secrets,
        )
        .await
        .map_err(|e| ConnectError::failed_precondition(format!("{e:#}")))?;
        notes.extend(primed);
        let path = |p: Option<PathBuf>| {
            p.map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        Response::ok(v3::GetTestCommandsResponse {
            commands: targets
                .into_iter()
                .map(|t| v3::TestCommand {
                    service: t.service,
                    root_dir: t.root_dir.to_string_lossy().into_owned(),
                    argv: t.command,
                    env: t.env.into_iter().collect(),
                    language: t.language,
                    suite: t.suite,
                    outputs: match t.reports {
                        Some(r) => buffa::MessageField::some(v3::TestOutputs {
                            dir: path(Some(r.dir)),
                            runner: r.outputs.runner,
                            junit: path(r.outputs.junit),
                            lcov: path(r.outputs.lcov),
                            search: r.outputs.search,
                            ..Default::default()
                        }),
                        None => buffa::MessageField::none(),
                    },
                    before: test_hook(t.hooks.before),
                    after: test_hook(t.hooks.after),
                    failed: t.failed.unwrap_or_default(),
                    recursive: t.recursive.unwrap_or_default(),
                    ..Default::default()
                })
                .collect(),
            notes,
            ..Default::default()
        })
    }

    async fn attach(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::AttachRequest>,
    ) -> ServiceResult<ServiceStream<v3::AttachMessage>> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        // Resolved before the app is opened: a request that makes no sense is
        // refused without starting anything.
        let params = AttachParams::resolve(&target, &request)?;
        let choice = match request.session.as_known() {
            Some(v3::SessionChoice::SESSION_CHOICE_OPEN) => workspace::Choice::Open,
            Some(v3::SessionChoice::SESSION_CHOICE_NEW) => workspace::Choice::New,
            Some(v3::SessionChoice::SESSION_CHOICE_UNSPECIFIED) | None => workspace::Choice::Any,
        };
        let (workspace, opened) = self
            .daemon
            .workspaces
            .select_session(&target.app_root, &params.ports, choice)
            .await
            .map_err(status)?;
        let client = self.daemon.workspaces.client_id();
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(serve_attach(workspace, client, opened, params, tx));
        Response::stream_ok(ReceiverStream::new(rx))
    }

    async fn finish_run(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::FinishRunRequest>,
    ) -> ServiceResult<v3::FinishRunResponse> {
        let request = request.to_owned_message();
        let workspace = self
            .daemon
            .workspaces
            .session(&request.session)
            .ok_or_else(|| ConnectError::not_found("this run has ended"))?;
        let stopped = workspace
            .finish_run(request.client_id, request.background)
            .await
            .map_err(status)?;
        let mut reply = v3::FinishRunResponse {
            stopped,
            ..Default::default()
        };
        if !stopped {
            reply.app_url = workspace.app_url();
            reply.parse_error = workspace.unserved().await.unwrap_or_default();
        }
        Response::ok(reply)
    }

    async fn rebuild(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::RebuildRequest>,
    ) -> ServiceResult<v3::RebuildResponse> {
        let request = request.to_owned_message();
        let workspace = self
            .serving_workspace(&self.target(&request.workspace)?)
            .await?;
        let Some(rebuilding) = workspace.control().rebuild(request.services).await else {
            return Err(not_open());
        };
        let stale = match request.wait {
            // The run ending is no build failing: nothing is running, on any
            // build.
            true => rebuilding.outcome.await.unwrap_or_default(),
            false => Vec::new(),
        };
        Response::ok(v3::RebuildResponse {
            started: !rebuilding.started.is_empty(),
            stale,
            ..Default::default()
        })
    }

    async fn retry(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::RetryRequest>,
    ) -> ServiceResult<v3::RetryResponse> {
        let request = request.to_owned_message();
        let workspace = self
            .serving_workspace(&self.target(&request.workspace)?)
            .await?;
        let retry = run_command::Cmd::Retry(pb::RunRetry { unit: request.unit });
        workspace
            .control()
            .command(pb::RunCommand { cmd: Some(retry) })
            .await;
        Response::ok(v3::RetryResponse::default())
    }

    async fn warm(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::WarmRequest>,
    ) -> ServiceResult<v3::WarmResponse> {
        let request = request.to_owned_message();
        let workspace = self
            .serving_workspace(&self.target(&request.workspace)?)
            .await?;
        let warm = run_command::Cmd::Warm(pb::RunWarm {
            service: request.service,
        });
        workspace
            .control()
            .command(pb::RunCommand { cmd: Some(warm) })
            .await;
        Response::ok(v3::WarmResponse::default())
    }

    async fn stop(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::StopUnitRequest>,
    ) -> ServiceResult<v3::StopUnitResponse> {
        let request = request.to_owned_message();
        let workspace = self.open_workspace(&self.target(&request.workspace)?)?;
        declared_unit(&workspace, &request.unit).await?;
        let stop = run_command::Cmd::Stop(pb::RunStop { unit: request.unit });
        workspace
            .control()
            .command(pb::RunCommand { cmd: Some(stop) })
            .await;
        Response::ok(v3::StopUnitResponse::default())
    }

    async fn restart(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::RestartUnitRequest>,
    ) -> ServiceResult<v3::RestartUnitResponse> {
        let request = request.to_owned_message();
        let workspace = self
            .serving_workspace(&self.target(&request.workspace)?)
            .await?;
        declared_unit(&workspace, &request.unit).await?;
        let restart = run_command::Cmd::Restart(pb::RunRestart { unit: request.unit });
        workspace
            .control()
            .command(pb::RunCommand { cmd: Some(restart) })
            .await;
        Response::ok(v3::RestartUnitResponse::default())
    }

    async fn reset(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ResetWorkspaceRequest>,
    ) -> ServiceResult<v3::ResetWorkspaceResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let workspace = self.open_workspace(&target)?;
        let env = crate::daemon::app_environment(&target.app_root, &request.environ);
        workspace
            .reset(request.client_id, Some(Arc::new(env)), request.redact)
            .await;
        Response::ok(v3::ResetWorkspaceResponse::default())
    }

    async fn screenshot(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ScreenshotRequest>,
    ) -> ServiceResult<v3::ScreenshotResponse> {
        let request = request.to_owned_message();
        if request.frontend.is_empty() {
            return Err(ConnectError::invalid_argument(
                "missing frontend name in request",
            ));
        }
        let target = self.target(&request.workspace)?;
        let identity = target.identity();
        if request.latest {
            let shot = self
                .screenshots
                .latest(&identity.key, &identity.workspace, &request.frontend)
                .await
                .ok_or_else(|| {
                    ConnectError::not_found(format!(
                        "no screenshot of frontend {:?} has been taken",
                        request.frontend
                    ))
                })?;
            return Response::ok(screenshot_response(shot));
        }

        let workspace = self.serving_workspace(&target).await?;
        let url = self
            .frontend_url(&target, &workspace, &request.frontend)
            .await?;
        let Some(browser) = screenshot::find() else {
            return Response::ok(v3::ScreenshotResponse {
                url,
                missing: screenshot::NO_BROWSER.into(),
                ..Default::default()
            });
        };
        let page = screenshot::Page {
            app_root: &target.app_root,
            app_key: &identity.key,
            workspace: &identity.workspace,
            frontend: &request.frontend,
            url: &url,
        };
        let size = screenshot::Size::asked(request.width, request.height);
        let max_age = Duration::from_millis(request.max_age_ms.into());
        let shot = self
            .screenshots
            .take(&browser, &page, size, max_age)
            .await
            .map_err(|err| match err {
                screenshot::ShotError::TimedOut(_) => {
                    ConnectError::deadline_exceeded(err.to_string())
                }
                screenshot::ShotError::Failed(_) => ConnectError::internal(err.to_string()),
            })?;
        Response::ok(screenshot_response(shot))
    }

    async fn call(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::CallRequest>,
    ) -> ServiceResult<v3::CallResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let called = workspace::call::call(
            &self.daemon.workspaces,
            pb::CallRequest {
                app_root: target.root(),
                method: request.method,
                path: request.path,
                service: request.service,
                gateway: request.gateway,
                headers: request.headers.into_iter().collect(),
                body: request.body,
                rebuild: request.rebuild,
                environ: request.environ,
                timeout_seconds: request.timeout_seconds,
                client: request.client,
            },
        )
        .await
        .map_err(status)?;
        Response::ok(call_response(called))
    }

    async fn trigger_cron_job(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::TriggerCronJobRequest>,
    ) -> ServiceResult<v3::TriggerCronJobResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let triggered = workspace::cron::trigger(
            &self.daemon.workspaces,
            workspace::cron::Trigger {
                app_root: target.root(),
                job: request.job,
                execution_id: request.execution_id,
                rebuild: request.rebuild,
                environ: request.environ,
                timeout_seconds: request.timeout_seconds,
                client: request.client,
            },
        )
        .await
        .map_err(status)?;
        Response::ok(v3::TriggerCronJobResponse {
            schedule: triggered.schedule,
            service: triggered.service,
            path: triggered.path,
            execution_id: triggered.execution_id,
            call: buffa::MessageField::some(call_response(triggered.called)),
            ..Default::default()
        })
    }

    async fn list_cron_jobs(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListCronJobsRequest>,
    ) -> ServiceResult<v3::ListCronJobsResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let jobs = workspace::cron::list(&self.daemon.workspaces, Path::new(&target.root()))
            .await
            .map_err(status)?;
        Response::ok(v3::ListCronJobsResponse {
            jobs: jobs.into_iter().map(cron_job).collect(),
            ..Default::default()
        })
    }

    async fn set_cron_job_override(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SetCronJobOverrideRequest>,
    ) -> ServiceResult<v3::SetCronJobOverrideResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let job = workspace::cron::set_override(
            &self.daemon.workspaces,
            Path::new(&target.root()),
            &request.job,
            request.run_locally,
        )
        .await
        .map_err(status)?;
        Response::ok(v3::SetCronJobOverrideResponse {
            job: buffa::MessageField::some(cron_job(job)),
            ..Default::default()
        })
    }

    async fn call_grpc(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::CallGrpcRequest>,
    ) -> ServiceResult<ServiceStream<v3::CallGrpcMessage>> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let events = workspace::grpc::call(
            &self.daemon.workspaces,
            workspace::grpc::GrpcCall {
                app_root: target.app_root.clone(),
                service: request.service,
                method: request.method,
                messages: request.messages,
                metadata: request.metadata.into_iter().collect(),
                timeout: (request.timeout_ms > 0)
                    .then(|| Duration::from_millis(request.timeout_ms.into())),
                environ: request.environ,
                client: request.client,
            },
        )
        .await
        .map_err(status)?;
        Response::stream_ok(ReceiverStream::new(events).map(|event| Ok(grpc_message(event))))
    }

    /// Fetches what a command needs before it starts, and hands back anything
    /// the developer should be told. `encore test` and `encore exec` call this
    /// before they replace the CLI with the developer's command: anything the
    /// daemon finds out once that command opens its orchestration stream has
    /// no CLI left to tell.
    async fn prepare(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::PrepareRequest>,
    ) -> ServiceResult<v3::PrepareResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        Response::ok(prepare(&self.daemon, target.app_root).await)
    }
}

impl Api {
    /// The app of `target`, parsed: an open workspace has it parsed already,
    /// once it has caught up with the source; one that is not open is parsed
    /// for the asking.
    pub(super) async fn parsed(
        &self,
        target: &Target,
    ) -> Result<encore_parser::AppProto, ConnectError> {
        crate::daemon::app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)
    }

    /// Where a browser reaches the frontend called `name`: its front, which
    /// starts its dev server, or the service that hosts it, if it is not
    /// running. Made from the frontend's own address as the workspace's state
    /// reports it, so that a picture is only ever taken of the app's own
    /// page.
    async fn frontend_url(
        &self,
        target: &Target,
        workspace: &Workspace,
        name: &str,
    ) -> Result<String, ConnectError> {
        use encore_lib::metapb::frontend::Host;

        let frontend = workspace
            .control()
            .meta()
            .await
            .and_then(|app| app.data.resources)
            .ok_or_else(|| ConnectError::failed_precondition("the app has not been parsed yet"))?
            .frontends
            .remove(name)
            .ok_or_else(|| ConnectError::not_found(format!("frontend {name:?} not found")))?;
        let state = self.state_for(&workspace.state(), &target.identity());
        let unit = state.units.into_iter().find(|unit| match &frontend.host {
            Some(Host::Service(service)) => !unit.frontend && unit.name == *service,
            _ => unit.frontend && unit.name == name,
        });
        let url = unit.and_then(|unit| unit.url.filter(|url| !url.is_empty()));
        url.ok_or_else(|| {
            ConnectError::failed_precondition(format!("frontend {name:?} is not being served"))
        })
    }

    /// The workspace of `target`, which what is being asked needs open.
    fn open_workspace(&self, target: &Target) -> Result<Arc<Workspace>, ConnectError> {
        self.daemon
            .workspaces
            .get(&target.app_root)
            .ok_or_else(not_open)
    }

    /// The open workspace, for what takes the app being served: refused with
    /// the errors while its source does not parse, which nothing is served
    /// before.
    async fn serving_workspace(&self, target: &Target) -> Result<Arc<Workspace>, ConnectError> {
        let workspace = self.open_workspace(target)?;
        if let Some(why) = workspace.unserved().await {
            return Err(ConnectError::failed_precondition(why));
        }
        Ok(workspace)
    }
}

/// Fails if the open app, as last parsed, declares no service or frontend
/// called `unit`. One not parsed yet is given the benefit of the doubt.
async fn declared_unit(workspace: &Workspace, unit: &str) -> Result<(), ConnectError> {
    let Some(resources) = workspace
        .control()
        .meta()
        .await
        .and_then(|app| app.data.resources)
    else {
        return Ok(());
    };
    if resources.services.contains_key(unit) || resources.frontends.contains_key(unit) {
        return Ok(());
    }
    // A Worker, by its `<service>.<worker>` name, as status shows it.
    let worker = unit.split_once('.').is_some_and(|(service, worker)| {
        resources
            .services
            .get(service)
            .and_then(|s| s.def.as_ref())
            .is_some_and(|def| def.workers.iter().any(|w| w.name == worker))
    });
    if worker {
        return Ok(());
    }
    Err(ConnectError::not_found(format!(
        "service, frontend, or worker {unit:?} not found"
    )))
}

fn screenshot_response(shot: screenshot::Shot) -> v3::ScreenshotResponse {
    v3::ScreenshotResponse {
        png: shot.png.to_vec(),
        browser: shot.browser,
        url: shot.url,
        width: shot.size.width,
        height: shot.size.height,
        taken_at_unix_ms: shot.taken_at_unix_ms,
        ..Default::default()
    }
}

fn not_open() -> ConnectError {
    ConnectError::failed_precondition("no session is open for this workspace; start the app first")
}

/// What names a revision of an app's metadata: the same for the same
/// metadata, whenever and by whichever parse it was made.
fn revision(data: &[u8], repo_info: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update((data.len() as u64).to_be_bytes());
    hash.update(data);
    hash.update(repo_info);
    hex::encode(&hash.finalize()[..8])
}

impl Api {
    /// `state`, of the checkout `identity` is, as `Workspaces.GetState`
    /// answers with it.
    pub(crate) fn state_for(
        &self,
        state: &pb::WorkspaceState,
        identity: &app_registry::Identity,
    ) -> v3::State {
        let mut state = state_of(state, identity);
        state.mcp_url = self.mcp_url();
        if state.open
            && let Some(open) = self.daemon.workspaces.get(&identity.app_root)
        {
            state.session = open.session.clone();
        }
        state
    }
}

/// A workspace's state as this API reports it.
pub(super) fn state_of(state: &pb::WorkspaceState, identity: &app_registry::Identity) -> v3::State {
    let mut state: v3::State = up(state);
    for problem in &mut state.problems {
        unstyle(problem);
    }
    if let Some(report) = state.policy_report.as_option_mut() {
        unstyle_policy(report);
    }
    state.workspace = identity.workspace.clone();
    state.r#ref = workspace_ref(identity.app_id(), &identity.workspace);
    state
}

/// A problem as this API reports it.
fn problem(problem: &pb::RunProblem) -> v3::Problem {
    let mut problem: v3::Problem = up(problem);
    unstyle(&mut problem);
    problem
}

/// Gives a problem its unstyled text beside the styled: every client is sent
/// the same, and not every client is a terminal.
fn unstyle(problem: &mut v3::Problem) {
    problem.summary = plain(&problem.summary);
    problem.detail_plain = plain(&problem.detail);
}

/// Something a run reported, as the event of this API it is. `seq` and
/// `entry` are where it is in the store; a refresh has neither.
/// A call's answer, as `Workspaces.Call` gives it.
fn call_response(called: pb::CallResponse) -> v3::CallResponse {
    v3::CallResponse {
        status: called.status,
        headers: called.headers.into_iter().collect(),
        body: called.body,
        trace_id: called.trace_id,
        entry: called.entry,
        events: called.entries.iter().filter_map(stored).collect(),
        cursor: called.cursor,
        stale: called.stale,
        duration_ms: called.duration_ms,
        problems: called.problems.iter().map(problem).collect(),
        header_list: called.header_list.iter().map(up).collect(),
        ..Default::default()
    }
}

pub(super) fn event(message: &RunMessage, seq: u64, entry: &str) -> v3::Event {
    let mut event: v3::Event = up(message);
    event.seq = seq;
    event.entry = entry.to_string();
    match &mut event.kind {
        Some(Kind::Diagnostic(diagnostic)) => {
            diagnostic.summary = plain(&diagnostic.summary);
            diagnostic.plain = plain(&diagnostic.rendered);
        }
        Some(Kind::Problem(problem)) => unstyle(problem),
        Some(Kind::PolicyReport(report)) => unstyle_policy(report),
        _ => {}
    }
    event
}

/// Gives each policy finding its unstyled text beside the styled, as a
/// problem has.
pub(super) fn unstyle_policy(report: &mut v3::PolicyReport) {
    for finding in &mut report.findings {
        finding.plain = plain(&finding.rendered);
    }
}

/// A stored record of a run as the event it is. `None` for one with nothing
/// in it.
pub(super) fn stored(entry: &pb::LogEntry) -> Option<v3::Event> {
    Some(event(entry.message.as_ref()?, entry.seq, &entry.entry))
}

/// A step of a gRPC call as this API reports it.
fn grpc_message(event: workspace::grpc::CallEvent) -> v3::CallGrpcMessage {
    use workspace::grpc::CallEvent;
    let headers = |pairs: Vec<(String, String)>| {
        pairs
            .into_iter()
            .map(|(name, value)| v3::HttpHeader {
                name,
                value,
                ..Default::default()
            })
            .collect()
    };
    let msg = match event {
        CallEvent::Headers {
            headers: pairs,
            trace_id,
        } => GrpcMsg::Headers(Box::new(v3::GrpcHeaders {
            headers: headers(pairs),
            trace_id,
            ..Default::default()
        })),
        CallEvent::Message(message) => GrpcMsg::Message(message),
        CallEvent::Status(status) => GrpcMsg::Status(Box::new(v3::GrpcStatus {
            code: status.code,
            message: status.message,
            trailers: headers(status.trailers),
            duration_ms: status.duration_ms,
            http_status: status.http_status,
            ..Default::default()
        })),
    };
    v3::CallGrpcMessage {
        msg: Some(msg),
        ..Default::default()
    }
}

/// What a client asked for when it attached, resolved against the app's
/// settings.
struct AttachParams {
    interactive: bool,
    name: String,
    /// Where to carry on from, for a client that has what came before.
    cursor: Option<u64>,
    /// The services the client keeps up, and whether the frontends too.
    service_set: Option<encore_lib::svcset::Expr>,
    frontends: bool,
    /// Where the client wants the app port of a session it opens.
    ports: workspace::port::Wanted,
    env: Option<Arc<BTreeMap<String, String>>>,
    reset: bool,
    watch: bool,
    /// Whether to redact Sensitive Values; none keeps the app's setting.
    redact: Option<bool>,
}

impl AttachParams {
    fn resolve(target: &Target, request: &v3::AttachRequest) -> Result<Self, ConnectError> {
        let keep_up = request.keep_up.as_option();
        let ports = request.ports.as_option();
        // The settings are the app's: read once, for every client, by
        // `ClientParams`.
        let params = ClientParams::resolve(&pb::RunRequest {
            app_root: target.root(),
            services: keep_up.map(|k| k.services.clone()).unwrap_or_default(),
            watch: request.watch,
            listen: ports.map(|p| p.listen.clone()).unwrap_or_default(),
            port: ports.map(|p| p.port.clone()).unwrap_or_default(),
            environ: request.environ.clone(),
            reset: request.reset,
            client: request.client.clone(),
            ..Default::default()
        })
        .map_err(status)?;
        Ok(Self {
            interactive: request.interactive,
            name: match request.client.as_str() {
                "" => "client".to_string(),
                name => name.to_string(),
            },
            cursor: request.cursor,
            service_set: keep_up.and(params.service_set.clone()),
            frontends: keep_up.is_some_and(|k| k.frontends),
            ports: params.ports.clone(),
            // A client that brings no environment and starts nothing has
            // none to compare with the one the app is running in.
            env: (keep_up.is_some() || !request.environ.is_empty()).then(|| params.env.clone()),
            reset: request.reset,
            watch: params.watch,
            redact: request.redact,
        })
    }
}

/// What a client of an `Attach` stream is sent.
type Outbox = mpsc::Sender<Result<v3::AttachMessage, ConnectError>>;

/// Sends one message, returning whether the client is still there.
async fn send(tx: &Outbox, msg: Msg) -> bool {
    let message = v3::AttachMessage {
        msg: Some(msg),
        ..Default::default()
    };
    tx.send(Ok(message)).await.is_ok()
}

/// Something the daemon has to say to the client alone.
fn notice(text: impl Into<String>, warning: bool) -> Msg {
    Msg::Notice(Box::new(v3::Notice {
        text: text.into(),
        warning,
        ..Default::default()
    }))
}

/// Serves one client of `workspace` until it leaves or the run ends. `opened`
/// says whether this client's request is what opened the workspace.
///
/// The client leaves by ending the stream. It is then detached: what only it
/// kept up is stopped, and the session goes on.
async fn serve_attach(
    workspace: Arc<Workspace>,
    client: u64,
    opened: bool,
    params: AttachParams,
    tx: Outbox,
) {
    let identity = app_registry::identify(&workspace.id.app_root);
    if params.interactive && opened {
        let _ = send(&tx, Msg::Progress("Starting infrastructure".into())).await;
    }
    workspace.serve().await;
    if params.interactive && workspace.is_serving() {
        let _ = send(&tx, Msg::Progress("Starting services".into())).await;
    }

    // Where the client starts reading, and how things stood there. The one
    // that opened the workspace reads the run from its start: what the run
    // said while it came up — a warning, why it failed — was said to it.
    // Anyone later is told how things stand, and reads on from there.
    let doc = workspace.hub().state();
    let (mut cursor, state, standing) = match (params.cursor, opened) {
        (Some(cursor), _) => (cursor, None, Vec::new()),
        (None, true) => {
            let mut state = pb::WorkspaceState {
                app_root: workspace.id.app_root.to_string_lossy().into_owned(),
                app_id: workspace.id.app_id.clone(),
                namespace: workspace.id.cluster.namespace.clone(),
                open: true,
                ..Default::default()
            };
            state.cursor = workspace.opened_cursor();
            (state.cursor, Some(state), Vec::new())
        }
        (None, false) => {
            let state = workspace.state_at(&doc);
            (state.cursor, Some(state), doc.replay())
        }
    };

    // Attach after the state was taken, so that what attaching sets off comes
    // through the stream rather than being missed between the two.
    let attached = workspace
        .attach(
            &params.name,
            run::Attach {
                client,
                service_set: params.service_set,
                frontends: params.frontends,
                env: params.env,
                reset: params.reset,
                redact: params.redact,
            },
        )
        .await;
    // If startup itself failed, the opener still needs the diagnostics
    // recorded since it started. A late joiner that lost a race with
    // shutdown must never receive an Attached message for a missing client.
    if attached.is_none() && !opened {
        let err = ConnectError::failed_precondition("the app is stopping or has stopped");
        let _ = tx.send(Err(err)).await;
        return;
    }
    if params.interactive && attached.is_some() {
        workspace.foreground(client, opened, params.watch);
    }
    let (differs, redaction_differs) = attached
        .map(|a| (a.env_differs, a.redaction_differs))
        .unwrap_or_default();

    let mut said = Vec::new();
    // Said once, to whoever is first there to hear it.
    if let Some(note) = app_registry::take_notice(&workspace.id.app_root) {
        said.push(note);
    }
    if !differs.is_empty() {
        said.push(workspace::environment_note(&differs));
    }
    if redaction_differs {
        said.push(workspace::redaction_note(params.redact == Some(true)));
    }
    let mut background_notes = Vec::new();
    if params.interactive {
        background_notes.clone_from(&said);
        background_notes.extend(workspace.app_addr().and_then(run::app_port_warning));
    }

    let first = Msg::Attached(Box::new(v3::Attached {
        client_id: client,
        opened,
        background_notes,
        state: state
            .as_ref()
            .map(|state| {
                let mut state = state_of(state, &identity);
                state.session = workspace.session.clone();
                state
            })
            .into(),
        environment_differs: differs,
        watch: params.watch,
        standing: standing
            .iter()
            .map(|message| event(message, 0, ""))
            .collect(),
        ..Default::default()
    }));
    let mut here = send(&tx, first).await;
    for text in said {
        here = here && send(&tx, notice(text, false)).await;
    }
    // Gone already: there is nobody to keep up to date.
    if !here {
        workspace.detach(client).await;
        return;
    }

    let mut committed = workspace.store().subscribe();
    let mut refreshes = workspace.hub().refreshes();
    let done = workspace.hub().done().clone();
    let mut ended = false;
    'serve: loop {
        // Everything stored since the cursor, a page at a time.
        loop {
            let store = workspace.store().clone();
            let query = LogQuery {
                workspace: Some(workspace.hub().workspace().to_string()),
                after: Some(cursor),
                limit: PAGE,
                ..Default::default()
            };
            let rows = match tokio::task::spawn_blocking(move || store.query_logs(&query)).await {
                Ok(Ok(rows)) => rows,
                Ok(Err(err)) => {
                    let failed = ConnectError::internal(format!("read the run's output: {err}"));
                    let _ = tx.send(Err(failed)).await;
                    break 'serve;
                }
                Err(_) => break 'serve,
            };
            let page = rows.len();
            for row in rows {
                cursor = row.seq;
                let Some(entry) = query::entry(&row) else {
                    continue;
                };
                let Some(message) = &entry.message else {
                    continue;
                };
                let msg = Msg::Event(Box::new(event(message, entry.seq, &entry.entry)));
                if !send(&tx, msg).await {
                    break 'serve;
                }
            }
            if page < PAGE as usize {
                break;
            }
        }
        if ended {
            let closed = Msg::Closed(Box::new(v3::Closed {
                exit_code: workspace.hub().state().exit,
                ..Default::default()
            }));
            let _ = send(&tx, closed).await;
            break;
        }

        tokio::select! {
            // Something was committed: go read it.
            changed = committed.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            refresh = refreshes.recv() => match refresh {
                Ok(message) => {
                    if !send(&tx, Msg::Refresh(Box::new(event(&message, 0, "")))).await {
                        break;
                    }
                }
                // Missed some: the next says the same thing more recently.
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => {}
            },
            // The run ended. Read what it said last, then go.
            _ = done.cancelled() => ended = true,
            // The client ended the stream: it is leaving.
            _ = tx.closed() => break,
        }
    }

    workspace.detach(client).await;
}

/// A service's test hook, as `GetTestCommands` answers with it.
fn test_hook(hook: Option<encore_parser::ir::Hook>) -> buffa::MessageField<v3::TestHook> {
    match hook {
        Some(hook) => buffa::MessageField::some(v3::TestHook {
            command: hook.command,
            env: hook.env.into_iter().collect(),
            ..Default::default()
        }),
        None => buffa::MessageField::none(),
    }
}

/// A cron job and whether it runs on schedule, as the API has it.
fn cron_job(job: workspace::cron::JobState) -> v3::CronJob {
    v3::CronJob {
        name: job.name,
        title: job.title,
        schedule: job.schedule,
        service: job.service,
        path: job.path,
        declared_local: job.declared_local,
        override_local: job.override_local,
        run_locally: job.run_locally,
        next_run_unix_ms: job
            .next_run
            .map_or(0, |at| at.timestamp_millis().max(0) as u64),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An app directory whose `encore.app.json` says what it says.
    fn app_with_manifest(tag: &str, manifest: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("encore_prepare_{}_{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("encore.app.json"), manifest).unwrap();
        dir
    }

    async fn warnings(app_root: PathBuf) -> Vec<String> {
        // Offline by default, so this reaches no network: what is under test
        // is that the answer *carries* what was learned rather than it only
        // being logged.
        prepare(&crate::daemon::DaemonService::new(), app_root)
            .await
            .warnings
    }

    /// `encore test` and `encore exec` replace the CLI with the developer's
    /// command, so a warning the daemon only logged would never be seen. It
    /// has to come back over the wire.
    #[tokio::test]
    async fn preparing_a_linked_app_returns_what_to_tell_the_developer() {
        let dir = app_with_manifest("linked", r#"{"id": "shop-a4b2"}"#);
        let warnings = warnings(dir).await;
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("Encore Platform"), "{warnings:?}");
    }

    /// An unlinked app has nothing to fetch, and saying so every time would be
    /// noise: it is the normal state of a local-only app.
    #[tokio::test]
    async fn preparing_an_unlinked_app_says_nothing() {
        let dir = app_with_manifest("unlinked", "{}");
        assert!(warnings(dir).await.is_empty());
    }

    /// A directory that is not an app must not make the call fail — the
    /// command that follows will report that far better.
    #[tokio::test]
    async fn preparing_something_that_is_not_an_app_is_not_an_error() {
        let dir = std::env::temp_dir().join(format!("encore_prepare_none_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(warnings(dir).await.is_empty());
    }

    #[test]
    fn a_revision_names_the_metadata_and_nothing_else() {
        assert_eq!(revision(b"data", b"repo"), revision(b"data", b"repo"));
        assert_ne!(revision(b"data", b"repo"), revision(b"data2", b"repo"));
        assert_ne!(revision(b"data", b"repo"), revision(b"data", b"repo2"));
        // Where one ends and the other begins is part of it.
        assert_ne!(revision(b"ab", b"c"), revision(b"a", b"bc"));
        assert_eq!(revision(b"", b"").len(), 16);
    }

    #[test]
    fn an_event_carries_its_text_styled_and_plain() {
        let rendered = "\u{1b}[31merror\u{1b}[0m: unknown resource";
        let message = RunMessage {
            ts_unix_ms: 42,
            msg: Some(pb::run_message::Msg::Diagnostic(pb::RunDiagnostic {
                summary: rendered.into(),
                rendered: rendered.into(),
                ..Default::default()
            })),
        };
        let event = event(&message, 7, "req/1");
        assert_eq!((event.seq, event.time_unix_ms), (7, 42));
        assert_eq!(event.entry, "req/1");
        let Some(Kind::Diagnostic(diagnostic)) = event.kind else {
            panic!("expected the diagnostic");
        };
        assert_eq!(diagnostic.rendered, rendered);
        assert_eq!(diagnostic.plain, "error: unknown resource");
        assert_eq!(diagnostic.summary, "error: unknown resource");
    }
}
