//! `Migrations`: `encore migrate`, for every client. The daemon runs the
//! migration (see [`migrate`](crate::daemon::migrate)); these handlers are how
//! the terminal and the dashboard watch it and take part.

use std::sync::Arc;

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use encore_daemon_api as v3;
use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use v3::__buffa::oneof::migration_update::Update as Sent;

use super::Api;
use crate::daemon::migrate::record::{Answer, Phase, Plan};
use crate::daemon::migrate::runner::{Permission, Runner, State, Update, View};

impl Api {
    /// The runner of the checkout a request is about.
    fn runner(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
    ) -> Result<Arc<Runner>, ConnectError> {
        let target = self.target(workspace)?;
        let migrations = self.migrations().ok_or_else(|| {
            ConnectError::failed_precondition(
                "cannot store migration state: the daemon management database is unavailable",
            )
        })?;
        migrations
            .runner(&target.app_root)
            .map_err(ConnectError::invalid_argument)
    }
}

fn refused(err: String) -> ConnectError {
    ConnectError::failed_precondition(err)
}

fn state(state: &State, error: &Option<String>) -> v3::MigrationState {
    let (name, sessions, doing) = match state {
        State::Stopped => ("stopped", Vec::new(), None),
        State::Working { sessions, doing } => ("working", sessions.clone(), doing.clone()),
        State::Waiting => ("waiting", Vec::new(), None),
        State::Paused => ("paused", Vec::new(), None),
        State::Done => ("done", Vec::new(), None),
    };
    v3::MigrationState {
        state: name.to_string(),
        session: sessions.first().cloned().unwrap_or_default(),
        error: error.clone().unwrap_or_default(),
        sessions,
        doing: doing.unwrap_or_default(),
        ..Default::default()
    }
}

fn permission(p: &Permission) -> v3::MigrationPermission {
    let options = p
        .options
        .as_array()
        .map(|options| {
            options
                .iter()
                .map(|o| v3::MigrationPermissionOption {
                    id: o["optionId"].as_str().unwrap_or_default().to_string(),
                    name: o["name"].as_str().unwrap_or_default().to_string(),
                    kind: o["kind"].as_str().unwrap_or_default().to_string(),
                    ..Default::default()
                })
                .collect()
        })
        .unwrap_or_default();
    v3::MigrationPermission {
        id: p.id.clone(),
        session: p.session.clone(),
        tool_call_json: p.tool_call.to_string(),
        options,
        ..Default::default()
    }
}

fn migration(view: &View) -> v3::Migration {
    v3::Migration {
        app_root: view.app_root.clone(),
        started: view.started,
        state: buffa::MessageField::some(state(&view.state, &view.error)),
        record_json: serde_json::to_string(&view.record).unwrap_or_default(),
        permissions: view.permissions.iter().map(permission).collect(),
        agent_options_json: options_json(&view.agent_options),
        dashboard_url: view.dashboard_url.clone().unwrap_or_default(),
        ..Default::default()
    }
}

/// The agent's options, as JSON: empty when there are none yet.
fn options_json(options: &[Value]) -> String {
    match options.is_empty() {
        true => String::new(),
        false => serde_json::to_string(options).unwrap_or_default(),
    }
}

fn updated(runner: &Runner) -> ServiceResult<v3::Migration> {
    Response::ok(migration(&runner.view()))
}

fn sent(update: Update) -> Sent {
    match update {
        Update::Event { line } => Sent::EventJson(serde_json::to_string(&line).unwrap_or_default()),
        Update::State { state: s, error } => Sent::State(Box::new(state(&s, &error))),
        Update::Conversation { session, update } => {
            Sent::Conversation(Box::new(conversation(session, &update, 0)))
        }
        Update::PermissionAsked { permission: p } => {
            Sent::PermissionAsked(Box::new(permission(&p)))
        }
        Update::PermissionAnswered { id } => Sent::PermissionAnswered(id),
        Update::Notice { text } => Sent::Notice(text),
        Update::AgentOptions { options } => Sent::AgentOptionsJson(options_json(&options)),
    }
}

fn conversation(session: String, update: &Value, cursor: u64) -> v3::MigrationConversation {
    v3::MigrationConversation {
        session,
        update_json: update.to_string(),
        cursor,
        ..Default::default()
    }
}

/// Where it was done, when the client did not say.
fn from(from: String) -> String {
    match from.trim() {
        "" => "dashboard".to_string(),
        from => from.to_string(),
    }
}

/// Who did it, when the client did not say.
fn by(by: String) -> String {
    match by.trim() {
        "" => "developer".to_string(),
        by => by.to_string(),
    }
}

#[allow(refining_impl_trait)]
impl v3::Migrations for Api {
    async fn agents(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::MigrationAgentsRequest>,
    ) -> ServiceResult<v3::MigrationAgentsResponse> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let agents = runner.agents_in(&request.environ).await;
        Response::ok(v3::MigrationAgentsResponse {
            agents: agents
                .into_iter()
                .map(|a| v3::MigrationAgent {
                    id: a.id,
                    name: a.name,
                    version: a.version,
                    description: a.description,
                    found: a.found.unwrap_or_default(),
                    missing: a.missing.unwrap_or_default(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    async fn get(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetMigrationRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        updated(&runner)
    }

    async fn attach(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::AttachMigrationRequest>,
    ) -> ServiceResult<ServiceStream<v3::MigrationUpdate>> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        // Subscribed before the view is taken: nothing that happens in
        // between is missed (an event may come twice, never not at all).
        let (mut updates, attached) = runner.subscribe();
        let view = runner.view();
        let (tx, rx) = mpsc::channel(256);
        let shutdown = self.daemon.shutdown.clone();
        let after = Some(request.conversation_after).filter(|c| *c > 0);
        tokio::spawn(async move {
            let _attached = attached;
            let send = |update: Sent| {
                let tx = tx.clone();
                async move {
                    let message = v3::MigrationUpdate {
                        update: Some(update),
                        ..Default::default()
                    };
                    tx.send(Ok(message)).await.is_ok()
                }
            };
            if !send(Sent::Attached(Box::new(migration(&view)))).await {
                return;
            }
            let (stored, cursor) = runner.conversation(after).await;
            let count = stored.len();
            for (i, (session, update)) in stored.into_iter().enumerate() {
                // The cursor goes with the last: where to carry on from.
                let at = if i + 1 == count { cursor } else { 0 };
                let message = Sent::Conversation(Box::new(conversation(session, &update, at)));
                if !send(message).await {
                    return;
                }
            }
            loop {
                let update = tokio::select! {
                    update = updates.recv() => update,
                    _ = tx.closed() => return,
                    _ = shutdown.cancelled() => return,
                };
                match update {
                    Ok(update) => {
                        if !send(sent(update)).await {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        // Too far behind to be told each: told how things
                        // stand instead.
                        let notice =
                            format!("{missed} updates were skipped: this is how things stand");
                        if !send(Sent::Notice(notice)).await
                            || !send(Sent::Attached(Box::new(migration(&runner.view())))).await
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        Response::stream_ok(ReceiverStream::new(rx))
    }

    async fn open(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::OpenMigrationRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let environ = Some(request.environ).filter(|e| !e.is_empty());
        runner.open(environ.as_deref()).map_err(refused)?;
        updated(&runner)
    }

    async fn start(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::StartMigrationRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let agent = Some(request.agent).filter(|a| !a.is_empty());
        let environ = Some(request.environ).filter(|e| !e.is_empty());
        runner
            .start(agent, environ, &by(request.by))
            .await
            .map_err(refused)?;
        updated(&runner)
    }

    async fn answer(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::AnswerMigrationRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let answer = Answer {
            option: Some(request.option).filter(|o| !o.is_empty()),
            text: request.text,
            by: by(request.by),
            from: from(request.from),
        };
        runner.answer(&request.question, answer).map_err(refused)?;
        updated(&runner)
    }

    async fn change_answer(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ChangeMigrationAnswerRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let answer = Answer {
            option: Some(request.option).filter(|o| !o.is_empty()),
            text: request.text,
            by: by(request.by),
            from: from(request.from),
        };
        runner
            .change_answer(&request.question, answer)
            .map_err(refused)?;
        updated(&runner)
    }

    async fn set_agent_option(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SetMigrationAgentOptionRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let value: Value = serde_json::from_str(&request.value_json)
            .map_err(|e| ConnectError::invalid_argument(format!("value_json is not JSON: {e}")))?;
        runner
            .set_agent_option(&request.option, value, &by(request.by))
            .await
            .map_err(refused)?;
        updated(&runner)
    }

    async fn allow(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::AllowMigrationRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let option = Some(request.option.as_str()).filter(|o| !o.is_empty());
        runner.allow(&request.permission, option).map_err(refused)?;
        updated(&runner)
    }

    async fn say(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SayMigrationRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let session = Some(request.session.as_str()).filter(|s| !s.is_empty());
        runner
            .say(session, &request.text, &by(request.by))
            .map_err(refused)?;
        updated(&runner)
    }

    async fn set_plan(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SetMigrationPlanRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let plan = Plan {
            phases: request
                .phases
                .into_iter()
                .map(|p| Phase {
                    id: p.id,
                    services: p.services,
                    why: p.why,
                })
                .collect(),
            later: request.later,
            keep: request.keep,
            smoke: Default::default(),
        };
        runner.set_plan(plan, &by(request.by)).map_err(refused)?;
        updated(&runner)
    }

    async fn complete(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::CompleteMigrationRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        runner.complete(&by(request.by)).map_err(refused)?;
        updated(&runner)
    }

    async fn start_phase(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::StartMigrationPhaseRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        let phase = Some(request.phase.as_str()).filter(|p| !p.is_empty());
        runner
            .start_phase(phase, &by(request.by))
            .map_err(refused)?;
        updated(&runner)
    }

    async fn pause(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::PauseMigrationRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        runner.pause(&by(request.by)).map_err(refused)?;
        updated(&runner)
    }

    async fn resume(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ResumeMigrationRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        runner.resume(&by(request.by)).map_err(refused)?;
        updated(&runner)
    }

    async fn undo(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::UndoMigrationChangeRequest>,
    ) -> ServiceResult<v3::Migration> {
        let request = request.to_owned_message();
        let runner = self.runner(&request.workspace)?;
        runner.undo(&request.change).await.map_err(refused)?;
        updated(&runner)
    }
}
