//! `encore run`'s end of the daemon's API.
//!
//! What draws and prints a run reads a stream of `RunMessage`s and sends
//! `RunRequest`s back up it — the daemon's own messages, a stream each way. The API has no request stream — a browser could not send
//! one — so a client attaches with one server stream and asks for things
//! with separate calls. This is what stands between the two: it attaches,
//! turns what the daemon sends into the messages the renderers read, and
//! turns what they ask for into calls.
//!
//! It is also where the run is made this client's own to look at. The daemon
//! sends every client the same events, with the session's own URLs; whether
//! this client's terminal shows color is applied here.

use std::path::PathBuf;

use encore_daemon_api as v3;
use encore_run_tui::Exit;
use tokio::sync::mpsc;
use v3::__buffa::oneof::attach_message::Msg;
use v3::__buffa::oneof::event::Kind;

use crate::daemon::api;
use crate::daemon::pb::{
    RunExit, RunMessage, RunMigrateFailed, RunOutput, RunRequest, RunTrace, run_command,
    run_message,
};
use crate::daemon::workspace::plain;

/// What `encore run` asks for when it attaches.
pub struct Options {
    /// A service-set expression: the services to keep up. Empty is the app's
    /// default.
    pub services: String,
    /// `--watch`, if it was given.
    pub watch: Option<bool>,
    /// `--listen` and `--port`, as given: where a session this client opens
    /// has its app port.
    pub listen: Vec<String>,
    pub port: Vec<String>,
    /// Which session to attach to: the workspace's, opened if need be (`encore
    /// run`), only one that is open (`encore run attach`), or a new one
    /// (`encore run new`).
    pub session: v3::SessionChoice,
    /// `--redact`: redact Sensitive Values in local traces.
    pub redact: bool,
    /// Whether this terminal shows color.
    pub color: bool,
    /// A human at a terminal, or an explicit background run.
    pub interactive: bool,
}

/// A client's attachment to its app's run.
pub struct Attachment {
    /// The checkout the session is of.
    pub app_root: PathBuf,
    pub run: Run,
    /// What the run reports, as its renderers read it. Ends when the run
    /// does, or when this client has left; an `Err` is the stream failing.
    pub messages: mpsc::Receiver<Result<RunMessage, String>>,
    /// What this client asks of the run. Dropping every sender is leaving:
    /// what only this client kept up is stopped, and the run carries on.
    pub commands: mpsc::Sender<RunRequest>,
}

/// The exact run this terminal joined, even if another run replaces it.
pub struct Run {
    api: api::Client,
    session: String,
    client_id: u64,
    background_notes: Vec<String>,
    watch: bool,
    pub opened: bool,
    pub name: String,
}

impl Run {
    /// Finish while still attached. A second interrupt gives the terminal
    /// back immediately even if a service is slow to drain.
    pub async fn finish(&self, exit: Exit) -> anyhow::Result<i32> {
        use std::io::IsTerminal as _;
        if let Exit::Ended(code) = exit {
            return Ok(code);
        }
        let background = exit == Exit::Background;
        let request = v3::FinishRunRequest {
            session: self.session.clone(),
            client_id: self.client_id,
            background,
            ..Default::default()
        };
        let finish = self.api.workspaces.finish_run(request);
        tokio::pin!(finish);
        let mut progress = None;
        let interrupt = encore_os::signal::interrupt();
        tokio::pin!(interrupt);
        let response = loop {
            tokio::select! {
                result = &mut finish => break result,
                Ok(()) = &mut interrupt => return Ok(130),
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)),
                    if progress.is_none() && std::io::stderr().is_terminal() => {
                    let message = match exit {
                        Exit::Cancel => "Cancelling",
                        Exit::Background => "Moving to the background",
                        Exit::Leave => "Leaving",
                        _ => "Stopping",
                    };
                    progress = Some(crate::term::Spinner::start(format!(
                        "{message} {} · Ctrl+C again to exit immediately", self.name
                    )));
                }
            }
        };
        drop(progress);
        let reply = match response {
            Ok(reply) => reply.into_owned(),
            Err(err) if !background && err.code == connectrpc::ErrorCode::NotFound => return Ok(0),
            Err(err) => return Err(crate::said(err)),
        };
        if background {
            for note in &self.background_notes {
                eprintln!("{note}");
            }
        }
        if reply.stopped {
            if exit == Exit::Cancel {
                eprintln!("Cancelled");
            } else {
                eprintln!("✓ Stopped {}", self.name);
            }
        } else if !reply.parse_error.is_empty() {
            eprintln!("{}", reply.parse_error.trim_end());
            eprintln!(
                "{} is waiting for a fix. Stop it with `encore run stop`.",
                self.name
            );
        } else if background {
            eprintln!(
                "● {} is running in the background at {} · {}",
                self.name,
                reply.app_url,
                if self.watch {
                    "watching for changes"
                } else {
                    "watch off"
                }
            );
            eprintln!("\n  Resume   encore run\n  Stop     encore run stop");
        } else if self.opened {
            eprintln!(
                "● {} is still available at {} · shared with another client",
                self.name, reply.app_url
            );
        } else {
            eprintln!("● {} is still available at {}", self.name, reply.app_url);
        }
        Ok(0)
    }
}

/// Attaches to the session of the workspace `workspace` names, as
/// `options.session` says: opening it if it is not open, unless told
/// otherwise. An error is what the daemon refused it for: no session open, or
/// one open with its app port elsewhere than `--port` or `--listen` say.
pub async fn attach(
    api: api::Client,
    workspace: buffa::MessageField<v3::WorkspaceRef>,
    options: Options,
    progress: mpsc::UnboundedSender<String>,
) -> Result<Attachment, connectrpc::ConnectError> {
    // Our environment, for the daemon to start services in. The daemon's own
    // is whatever shell started it, possibly days ago; the user's expectation
    // is that `encore run` launches services as if from *this* shell.
    let environ: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
    let mut stream = api
        .workspaces
        .attach(v3::AttachRequest {
            workspace: workspace.clone(),
            client: "encore run".to_string(),
            interactive: options.interactive,
            // The frontends are not kept up: each starts on the first
            // connection to its URL, as a service does on its first request.
            keep_up: buffa::MessageField::some(v3::KeepUp {
                services: options.services,
                ..Default::default()
            }),
            // Raw, unparsed: the daemon resolves them against the app's
            // `run.listen` config. Empty leaves the config in charge.
            ports: buffa::MessageField::some(v3::Ports {
                listen: options.listen,
                port: options.port,
                ..Default::default()
            }),
            environ: environ.clone(),
            redact: Some(options.redact),
            // `None` (no `--watch` flag) lets the daemon fall back to the
            // app's `run.watch` config; an explicit flag overrides it.
            watch: options.watch,
            session: options.session.into(),
            ..Default::default()
        })
        .await?;

    // The first message says how things stand, and which checkout the
    // session is of: what this client asks of it from here on names it.
    let mut view = View::new(options.color);
    let mut first = loop {
        let next = stream
            .message()
            .await?
            .ok_or_else(|| connectrpc::ConnectError::unavailable("the app closed during startup"))?
            .to_owned_message();
        if let Some(Msg::Progress(phase)) = next.msg {
            let _ = progress.send(phase);
        } else {
            break next;
        }
    };
    let Some(Msg::Attached(attached)) = &mut first.msg else {
        return Err(connectrpc::ConnectError::internal(
            "missing run information",
        ));
    };
    let state = attached
        .state
        .as_option()
        .ok_or_else(|| connectrpc::ConnectError::internal("missing app information"))?;
    let app_root = PathBuf::from(&state.app_root);
    let name = crate::daemon::run::namespace::app_dir_name(&app_root);
    let run = Run {
        api: api.clone(),
        session: state.session.clone(),
        client_id: attached.client_id,
        opened: attached.opened,
        background_notes: std::mem::take(&mut attached.background_notes),
        watch: attached.watch,
        name: crate::term::escape_controls(&name),
    };
    let standing = view.read(first);

    let (messages_tx, messages) = mpsc::channel(64);
    let (commands, mut asked) = mpsc::channel::<RunRequest>(4);
    let asker = Asker {
        api,
        workspace: match app_root.as_os_str().is_empty() {
            true => workspace,
            false => api::workspace_at(&app_root),
        },
        environ,
        redact: options.redact,
    };
    tokio::spawn(async move {
        for message in standing {
            if messages_tx.send(Ok(message)).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! {
                message = stream.message() => {
                    let out = match message {
                        Ok(Some(message)) => view.read(message.to_owned_message()),
                        // The run ended, and has said so.
                        Ok(None) => break,
                        Err(err) => {
                            let _ = messages_tx.send(Err(err.to_string())).await;
                            break;
                        }
                    };
                    for message in out {
                        if messages_tx.send(Ok(message)).await.is_err() {
                            return;
                        }
                    }
                }
                request = asked.recv() => match request.map(|request| request.command) {
                    Some(Some(command)) => {
                        // Never waited for: what comes of it arrives on the
                        // stream, and the stream is to keep being read.
                        tokio::spawn(asker.clone().ask(command, view.client_id, messages_tx.clone()));
                    }
                    Some(None) => {}
                    // This client is leaving. Ending the stream is what tells
                    // the daemon; the run carries on, so this is the end of
                    // the client's part in it and no more.
                    None => {
                        drop(stream);
                        let left = run_message::Msg::Exit(RunExit { code: 0 });
                        let _ = messages_tx.send(Ok(now(left))).await;
                        break;
                    }
                },
            }
        }
    });
    Ok(Attachment {
        app_root,
        run,
        messages,
        commands,
    })
}

fn now(msg: run_message::Msg) -> RunMessage {
    let ts_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default();
    RunMessage {
        ts_unix_ms,
        msg: Some(msg),
    }
}

/// The run as this client sees it.
struct View {
    color: bool,
    /// Who the daemon says this client is.
    client_id: u64,
    /// Whether a change is followed by a rebuild, as the daemon resolved it.
    watch: bool,
}

impl View {
    fn new(color: bool) -> Self {
        Self {
            color,
            client_id: 0,
            watch: false,
        }
    }

    /// Turns a message of the attachment into the messages a renderer reads.
    fn read(&mut self, message: v3::AttachMessage) -> Vec<RunMessage> {
        match message.msg {
            Some(Msg::Attached(attached)) => {
                self.client_id = attached.client_id;
                self.watch = attached.watch;
                // How things stand, as the events a renderer makes a feed of.
                attached
                    .standing
                    .into_iter()
                    .map(|event| self.show(event))
                    .collect()
            }
            Some(Msg::Event(event) | Msg::Refresh(event)) => vec![self.show(*event)],
            // A line of the daemon's own, for this client alone.
            Some(Msg::Notice(notice)) => {
                let line = format!("{}\n", notice.text).into_bytes();
                let output = match notice.warning {
                    true => RunOutput {
                        stderr: line,
                        ..Default::default()
                    },
                    false => RunOutput {
                        stdout: line,
                        notice: true,
                        ..Default::default()
                    },
                };
                vec![now(run_message::Msg::Output(output))]
            }
            // The run's own exit was among its events; the stream ends next.
            Some(Msg::Closed(_) | Msg::Progress(_)) | None => Vec::new(),
        }
    }

    /// An event as this client is to read it: diagnostics plain if its
    /// terminal has no color.
    fn show(&mut self, mut event: v3::Event) -> RunMessage {
        if !self.color {
            match &mut event.kind {
                Some(Kind::Diagnostic(diagnostic)) => {
                    diagnostic.rendered = std::mem::take(&mut diagnostic.plain);
                }
                Some(Kind::Problem(problem)) => {
                    problem.detail = std::mem::take(&mut problem.detail_plain);
                }
                Some(Kind::PolicyReport(report)) => {
                    for finding in &mut report.findings {
                        finding.rendered = std::mem::take(&mut finding.plain);
                    }
                }
                _ => {}
            }
        }
        // Read by what reads the daemon's own messages, which an event is on
        // the wire.
        let mut message: RunMessage = api::down(&event);
        match &mut message.msg {
            Some(run_message::Msg::Started(started)) => {
                started.watch = self.watch;
            }
            // The run's own narration may quote a rendered diagnostic.
            Some(run_message::Msg::Output(output)) if output.unit.is_empty() && !self.color => {
                for bytes in [&mut output.stdout, &mut output.stderr] {
                    if bytes.contains(&0x1b) {
                        *bytes = plain(&String::from_utf8_lossy(bytes)).into_bytes();
                    }
                }
            }
            _ => {}
        }
        message
    }
}

/// What asks the run for what this client wants of it.
#[derive(Clone)]
struct Asker {
    api: api::Client,
    /// The workspace whose session this client is attached to.
    workspace: buffa::MessageField<v3::WorkspaceRef>,
    environ: Vec<String>,
    /// `--redact`, which a reset applies again.
    redact: bool,
}

impl Asker {
    /// Carries out one command. What it comes to arrives on the stream, as
    /// events — but for a trace, which is an answer to this client alone and
    /// is put among its messages here.
    async fn ask(
        self,
        command: crate::daemon::pb::RunCommand,
        client_id: u64,
        messages: mpsc::Sender<Result<RunMessage, String>>,
    ) {
        let workspace = self.workspace.clone();
        // A command that comes to nothing has nothing to say: the run it was
        // for has ended, which the stream says for itself.
        match command.cmd {
            Some(run_command::Cmd::Retry(retry)) => {
                let _ = self
                    .api
                    .workspaces
                    .retry(v3::RetryRequest {
                        workspace,
                        unit: retry.unit,
                        ..Default::default()
                    })
                    .await;
            }
            Some(run_command::Cmd::Warm(warm)) => {
                let _ = self
                    .api
                    .workspaces
                    .warm(v3::WarmRequest {
                        workspace,
                        service: warm.service,
                        ..Default::default()
                    })
                    .await;
            }
            // The run applies them, and says how that went: a failure is a
            // problem with the database. A request it refuses, it says
            // nothing of on the stream, so that is said here: the client
            // waits to hear.
            Some(run_command::Cmd::Migrate(migrate)) => {
                use v3::migrate_postgres_database_request::Operation;
                for database in migrate.databases {
                    let migrated = self
                        .api
                        .databases
                        .migrate(v3::MigratePostgresDatabaseRequest {
                            workspace: workspace.clone(),
                            database: database.clone(),
                            operation: Operation::OPERATION_UP.into(),
                            ..Default::default()
                        })
                        .await;
                    if let Err(err) = migrated {
                        let failed = run_message::Msg::MigrateFailed(RunMigrateFailed {
                            database,
                            error: err.message.clone().unwrap_or_else(|| err.to_string()),
                            clickhouse: false,
                        });
                        let _ = messages.send(Ok(now(failed))).await;
                    }
                }
                for database in migrate.clickhouse_databases {
                    use v3::migrate_click_house_database_request::Operation;
                    let migrated = self
                        .api
                        .clickhouse
                        .migrate(v3::MigrateClickHouseDatabaseRequest {
                            workspace: workspace.clone(),
                            database: database.clone(),
                            operation: Operation::OPERATION_UP.into(),
                            ..Default::default()
                        })
                        .await;
                    if let Err(err) = migrated {
                        let failed = run_message::Msg::MigrateFailed(RunMigrateFailed {
                            database,
                            error: err.message.clone().unwrap_or_else(|| err.to_string()),
                            clickhouse: true,
                        });
                        let _ = messages.send(Ok(now(failed))).await;
                    }
                }
            }
            Some(run_command::Cmd::Stop(stop)) => {
                let _ = self
                    .api
                    .workspaces
                    .stop(v3::StopUnitRequest {
                        workspace,
                        unit: stop.unit,
                        ..Default::default()
                    })
                    .await;
            }
            Some(run_command::Cmd::Restart(restart)) => {
                let _ = self
                    .api
                    .workspaces
                    .restart(v3::RestartUnitRequest {
                        workspace,
                        unit: restart.unit,
                        ..Default::default()
                    })
                    .await;
            }
            Some(run_command::Cmd::Rebuild(rebuild)) => {
                let _ = self
                    .api
                    .workspaces
                    .rebuild(v3::RebuildRequest {
                        workspace,
                        services: rebuild.services,
                        ..Default::default()
                    })
                    .await;
            }
            Some(run_command::Cmd::Reset(_)) => {
                let _ = self
                    .api
                    .workspaces
                    .reset(v3::ResetWorkspaceRequest {
                        workspace,
                        environ: self.environ,
                        client_id,
                        redact: Some(self.redact),
                        ..Default::default()
                    })
                    .await;
            }
            Some(run_command::Cmd::FetchTrace(fetch)) => {
                let trace = self.trace(workspace, fetch.trace_id).await;
                let _ = messages.send(Ok(now(run_message::Msg::Trace(trace)))).await;
            }
            None => {}
        }
    }

    /// Reads a stored trace and flattens it for the trace inspector. A
    /// failure is part of the answer rather than an error: the client asked,
    /// and is waiting.
    async fn trace(
        &self,
        workspace: buffa::MessageField<v3::WorkspaceRef>,
        trace_id: String,
    ) -> RunTrace {
        let fetched = self
            .api
            .telemetry
            .get_trace(v3::GetTraceRequest {
                workspace,
                trace_id: trace_id.clone(),
                ..Default::default()
            })
            .await;
        let failed = |error: String| RunTrace {
            trace_id: trace_id.clone(),
            spans: Vec::new(),
            error: Some(error),
            complete: false,
        };
        let trace = match fetched {
            Ok(trace) => trace.into_owned(),
            // A trace the store does not have is one with nothing in it.
            Err(err) if err.code == connectrpc::ErrorCode::NotFound => {
                return crate::daemon::run::trace_view(&trace_id, None);
            }
            Err(err) if err.code == connectrpc::ErrorCode::InvalidArgument => {
                return failed("invalid trace ID".to_string());
            }
            Err(err) => return failed(format!("could not read trace: {err}")),
        };
        let stored = crate::daemon::trace::StoredTrace {
            resource_spans: trace.resource_spans.iter().map(api::down).collect(),
            resource_logs: Vec::new(),
        };
        crate::daemon::run::trace_view(&trace_id, Some(stored))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pb;

    fn event(kind: Kind) -> v3::Event {
        v3::Event {
            kind: Some(kind),
            time_unix_ms: 42,
            seq: 7,
            ..Default::default()
        }
    }

    fn started(proxy: &str) -> v3::Event {
        event(Kind::Started(Box::new(v3::Started {
            app: "shop".into(),
            proxy_url: proxy.into(),
            watch: true,
            ..Default::default()
        })))
    }

    fn attach_message(msg: Msg) -> v3::AttachMessage {
        v3::AttachMessage {
            msg: Some(msg),
            ..Default::default()
        }
    }

    #[test]
    fn the_app_is_shown_at_the_sessions_own_urls() {
        let mut view = View::new(true);
        // Attaching says who the client is and what it follows; how things
        // stand is read as what happened.
        let out = view.read(attach_message(Msg::Attached(Box::new(v3::Attached {
            client_id: 3,
            watch: false,
            standing: vec![started("http://127.0.0.1:4000")],
            ..Default::default()
        }))));
        assert_eq!(view.client_id, 3);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].ts_unix_ms, 42);
        let Some(run_message::Msg::Started(shown)) = &out[0].msg else {
            panic!("expected the started message");
        };
        // The session's app port: every client reaches the app there.
        assert_eq!(shown.proxy_url, "http://127.0.0.1:4000");
        // Whether a change is followed is this client's, not the run's.
        assert!(!shown.watch);

        let frontend = event(Kind::Unit(Box::new(v3::UnitState {
            name: "web".into(),
            frontend: true,
            url: Some("http://web.localhost:4000".into()),
            fallback_url: Some("http://localhost:4001".into()),
            ..Default::default()
        })));
        let out = view.read(attach_message(Msg::Event(Box::new(frontend))));
        let Some(run_message::Msg::ServiceState(shown)) = &out[0].msg else {
            panic!("expected the unit's state");
        };
        assert_eq!(shown.url.as_deref(), Some("http://web.localhost:4000"));
        assert_eq!(shown.fallback_url.as_deref(), Some("http://localhost:4001"));
    }

    #[test]
    fn a_client_without_color_reads_the_plain_text() {
        let styled = "\u{1b}[31merror\u{1b}[0m: unknown resource";
        let diagnostic = || {
            event(Kind::Diagnostic(Box::new(v3::Diagnostic {
                summary: "error: unknown resource".into(),
                rendered: styled.into(),
                plain: "error: unknown resource".into(),
                ..Default::default()
            })))
        };
        let rendered = |color| {
            let shown = View::new(color).show(diagnostic());
            let Some(run_message::Msg::Diagnostic(shown)) = shown.msg else {
                panic!("expected the diagnostic");
            };
            shown.rendered
        };
        assert_eq!(rendered(false), "error: unknown resource");
        assert_eq!(rendered(true), styled);

        // The run's own narration may quote one.
        let narration = event(Kind::Output(Box::new(v3::Output {
            stderr: styled.as_bytes().to_vec(),
            ..Default::default()
        })));
        let Some(run_message::Msg::Output(shown)) = View::new(false).show(narration).msg else {
            panic!("expected the output");
        };
        assert_eq!(shown.stderr, b"error: unknown resource");
    }

    #[test]
    fn a_client_without_color_reads_policy_findings_plain() {
        let styled = "\u{1b}[33mwarning\u{1b}[0m: reports writes PCI data";
        let report = || {
            event(Kind::PolicyReport(Box::new(v3::PolicyReport {
                findings: vec![v3::PolicyFinding {
                    message: "reports writes PCI data".into(),
                    rendered: styled.into(),
                    plain: "warning: reports writes PCI data".into(),
                    ..Default::default()
                }],
                policies: 1,
                ..Default::default()
            })))
        };
        let rendered = |color| {
            let shown = View::new(color).show(report());
            let Some(run_message::Msg::PolicyReport(shown)) = shown.msg else {
                panic!("expected the policy report");
            };
            shown.findings[0].rendered.clone()
        };
        assert_eq!(rendered(false), "warning: reports writes PCI data");
        assert_eq!(rendered(true), styled);
    }

    #[test]
    fn what_the_daemon_says_to_the_client_is_a_line_of_the_run() {
        let said = |warning| {
            let notice = Msg::Notice(Box::new(v3::Notice {
                text: "the app is already running".into(),
                warning,
                ..Default::default()
            }));
            let mut out = View::new(true).read(attach_message(notice));
            let Some(run_message::Msg::Output(output)) = out.remove(0).msg else {
                panic!("expected a line of output");
            };
            output
        };
        let note = said(false);
        assert_eq!(note.stdout, b"the app is already running\n");
        assert!(note.notice && note.unit.is_empty());
        let warning = said(true);
        assert_eq!(warning.stderr, b"the app is already running\n");
        assert!(!warning.notice);
    }

    #[test]
    fn an_event_reads_as_the_message_it_was_reported_as() {
        let exit = event(Kind::Exit(Box::new(v3::Exit {
            code: 3,
            ..Default::default()
        })));
        let shown = View::new(true).show(exit);
        assert_eq!(
            shown,
            RunMessage {
                ts_unix_ms: 42,
                msg: Some(run_message::Msg::Exit(pb::RunExit { code: 3 })),
            }
        );
    }
}
