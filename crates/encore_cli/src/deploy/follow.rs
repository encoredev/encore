//! Following a deploy to its end: saying as each stage changes, and streaming
//! the stages' logs. What `wait`, `logs` and `new --wait` share.
//!
//! The platform has no stream of a rollout's own progress, so it is polled;
//! the logs do stream, one stage at a time, since the stages run one after
//! another. While a stage's log is streaming the rollout is not polled — the
//! stream ends a few seconds after its stage does, and polling resumes then —
//! so what is said about the stages arrives in the order it happened, between
//! the logs it separates.
//!
//! A log stream that drops is reopened where it left off; one that cannot be
//! opened is retried at the next poll, and given up on, with a warning, after
//! a few tries. Losing a log is not a reason to stop following the deploy:
//! whether it succeeded is the question `wait` is there to answer.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use console::Style;
use encore_platform::PlatformError;
use encore_platform::rollout::{self as cloud_rollout, Page, Progress, Query, Rollout, StageKind};
use encore_platform::rollout_logs::{self as cloud_logs, Event, EventStream, Kind, NO_LOGS};
use encore_platform::rollout_logs::{Record, Source as LogSource};

use super::DeployError;
use super::inert::inert;
use crate::platform::logs::{Level, dim, field_value, short_time};
use crate::report::Out;
use crate::session::Session;

/// How long between polls of the rollout.
const POLL: Duration = Duration::from_secs(3);

/// How many polls in a row may fail before following gives up. Each failure
/// is one the client has already retried, so this is minutes of the platform
/// being unreachable, not one dropped packet.
const POLL_FAILURES: u32 = 10;

/// How many times in a row a stage's log may fail to open before it is given
/// up on.
const OPEN_FAILURES: u32 = 5;

/// How many times in a row a stage's log stream may end having sent nothing,
/// before reopening waits for the next poll rather than happening at once.
const EMPTY_STREAMS: u32 = 3;

/// What the commands need from Encore Cloud. A trait so the commands can be
/// tested without one.
pub(crate) trait Cloud {
    fn environment(
        &self,
        app: &str,
        name: &str,
    ) -> Result<encore_platform::env::Listed, DeployError>;

    /// One rollout of the app's, by id.
    fn rollout(&self, app: &str, id: &str) -> Result<Rollout, DeployError>;

    /// A page of the app's rollouts, newest first.
    fn list(&self, app: &str, query: &Query<'_>) -> Result<Page, DeployError>;

    /// Opens a stage's log, after the event `after` names.
    fn open_log(
        &self,
        app: &str,
        source: LogSource<'_>,
        after: Option<&str>,
    ) -> Result<Box<dyn Feed + '_>, DeployError>;

    /// Waits between polls.
    fn pause(&self, how_long: Duration) {
        std::thread::sleep(how_long);
    }
}

/// An open log stream. `None` once the connection has ended.
pub(crate) trait Feed {
    fn next(&mut self) -> Option<Result<Event, DeployError>>;
}

impl Cloud for Session {
    fn environment(
        &self,
        app: &str,
        name: &str,
    ) -> Result<encore_platform::env::Listed, DeployError> {
        let token = self.fresh_token()?;
        Ok(self.runtime.block_on(encore_platform::env::listed(
            &self.client,
            &token,
            app,
            name,
        ))?)
    }

    fn rollout(&self, app: &str, id: &str) -> Result<Rollout, DeployError> {
        let token = self.fresh_token()?;
        self.runtime
            .block_on(cloud_rollout::get(&self.client, &token, app, id))
            .map_err(|err| missing(app, id, err))
    }

    fn list(&self, app: &str, query: &Query<'_>) -> Result<Page, DeployError> {
        let token = self.fresh_token()?;
        Ok(self
            .runtime
            .block_on(cloud_rollout::list(&self.client, &token, app, query))?)
    }

    fn open_log(
        &self,
        app: &str,
        source: LogSource<'_>,
        after: Option<&str>,
    ) -> Result<Box<dyn Feed + '_>, DeployError> {
        let token = self.fresh_token()?;
        let stream =
            self.runtime
                .block_on(cloud_logs::open(&self.client, &token, app, source, after))?;
        Ok(Box::new(Streaming {
            runtime: &self.runtime,
            stream,
        }))
    }
}

/// A refusal of a rollout id, as the error it is. The platform refuses one
/// of another app's as forbidden, and one it cannot find at all as not found.
fn missing(app: &str, id: &str, err: PlatformError) -> DeployError {
    let not_ours = err.http_status() == Some(403) && err.invalid_field() == Some("rollout");
    if err.http_status() == Some(404) || not_ours {
        return DeployError::NoSuchDeploy {
            app: app.to_owned(),
            id: id.to_owned(),
        };
    }
    DeployError::Platform(err)
}

/// An open [`EventStream`], read from the runtime that opened it.
struct Streaming<'a> {
    runtime: &'a tokio::runtime::Runtime,
    stream: EventStream,
}

impl Feed for Streaming<'_> {
    fn next(&mut self) -> Option<Result<Event, DeployError>> {
        self.runtime
            .block_on(self.stream.next())
            .map(|event| event.map_err(DeployError::from))
    }
}

/// Where a deploy's logs go, if anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogOutput {
    Off,
    /// Formatted, on stdout.
    Stdout,
    /// Formatted, on stderr — when stdout is for the result.
    Stderr,
    /// Each record as the platform sent it, a JSON object a line, on stdout.
    Raw,
}

/// How to follow.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Options {
    pub logs: LogOutput,
    /// Say on stderr as each stage starts and ends.
    pub narrate: bool,
    pub timeout: Option<Duration>,
}

/// Follows `first`, a rollout of `app`'s just fetched, until it finishes, and
/// returns it as it finished.
pub(crate) fn follow(
    app: &str,
    first: Rollout,
    options: Options,
    cloud: &dyn Cloud,
    out: &mut dyn Out,
    observe: &dyn Fn(&Rollout),
) -> Result<Rollout, DeployError> {
    let deadline = options.timeout.map(|timeout| Instant::now() + timeout);
    let timed_out = || deadline.is_some_and(|deadline| Instant::now() >= deadline);
    let mut narrator = Narrator::default();
    let mut logs: HashMap<StageKind, StageLog> = HashMap::new();
    let mut failures = 0;
    let mut rollout = first;

    loop {
        observe(&rollout);
        if options.narrate {
            narrator.update(app, &rollout, out);
        }
        let finished = rollout.progress().is_finished();

        if options.logs != LogOutput::Off {
            let mut advanced = false;
            for (kind, stage) in rollout.stages() {
                let log = logs.entry(kind).or_default();
                if log.done {
                    continue;
                }
                // A stage that has not started has nothing to read, and the
                // stages after it have not started either.
                let started = !matches!(
                    stage.progress(),
                    Progress::Waiting | Progress::AwaitingApproval
                );
                if !finished && !started {
                    break;
                }
                let ended = log.read(app, &rollout, kind, cloud, options.logs, deadline, out);
                // Once the rollout is over, one read is all a stage gets: its
                // log is complete, and a failure to read it is not going to
                // pass by waiting.
                if ended || finished {
                    log.done = true;
                    advanced = true;
                }
                if !finished {
                    // Either the stage ended, and the rollout is worth asking
                    // about again before the next one, or its log is not
                    // ready, and nor will the next one's be.
                    break;
                }
            }
            if advanced && !finished && !timed_out() {
                rollout = poll(app, &rollout.id, cloud, &mut failures)?;
                continue;
            }
        }

        if finished {
            return Ok(rollout);
        }
        if timed_out() {
            return Err(DeployError::TimedOut {
                env: rollout.env.clone(),
                after: took(options.timeout.unwrap_or_default()),
            });
        }
        cloud.pause(POLL);
        rollout = poll(app, &rollout.id, cloud, &mut failures)?;
    }
}

/// The rollout as it is now, tolerating the platform being briefly
/// unreachable: an unreachable platform does not mean the deploy failed.
fn poll(
    app: &str,
    id: &str,
    cloud: &dyn Cloud,
    failures: &mut u32,
) -> Result<Rollout, DeployError> {
    loop {
        match cloud.rollout(app, id) {
            Ok(rollout) => {
                *failures = 0;
                return Ok(rollout);
            }
            Err(DeployError::Platform(err)) if err.is_transient() && *failures < POLL_FAILURES => {
                tracing::debug!(error = %err, "polling the rollout failed, retrying");
                *failures += 1;
                cloud.pause(POLL);
            }
            Err(err) => return Err(err),
        }
    }
}

/// How far one stage's log has been read.
#[derive(Default)]
struct StageLog {
    /// The id of the last event read, to resume after.
    after: Option<String>,
    /// Read to its end, or given up on.
    done: bool,
    /// Opens that failed in a row.
    failures: u32,
}

impl StageLog {
    /// Reads the stage's log as far as it goes, returning whether it has
    /// ended. `false` means come back at the next poll.
    #[allow(clippy::too_many_arguments)]
    fn read(
        &mut self,
        app: &str,
        rollout: &Rollout,
        kind: StageKind,
        cloud: &dyn Cloud,
        output: LogOutput,
        deadline: Option<Instant>,
        out: &mut dyn Out,
    ) -> bool {
        let Some(stage) = rollout.stages().find(|(k, _)| *k == kind).map(|(_, s)| s) else {
            return false;
        };
        let stage_over = stage.progress().is_finished();
        let source = match kind {
            StageKind::Build => LogSource::Build { slug: &stage.slug },
            StageKind::Infra => LogSource::Infra {
                env: &rollout.env,
                change: &stage.id,
            },
            StageKind::Deploy => LogSource::Deploy { slug: &stage.slug },
        };
        if matches!(kind, StageKind::Build | StageKind::Deploy) && stage.slug.is_empty() {
            return stage_over;
        }

        let mut empty = 0;
        loop {
            let mut feed = match cloud.open_log(app, source, self.after.as_deref()) {
                Ok(feed) => feed,
                // Nothing logged yet — or, for a stage that is over, ever.
                Err(DeployError::Platform(err)) if err.code() == Some(NO_LOGS) => {
                    return stage_over;
                }
                Err(err) => {
                    self.failures += 1;
                    tracing::debug!(error = %err, stage = kind.label(), "opening the log failed");
                    if self.failures >= OPEN_FAILURES {
                        out.warn(&format!(
                            "failed to read {} logs: {}",
                            kind.label(),
                            crate::report::render(&err).trim_end()
                        ));
                        return true;
                    }
                    return false;
                }
            };
            self.failures = 0;

            let mut read_any = false;
            while let Some(event) = feed.next() {
                let event = match event {
                    Ok(event) => event,
                    Err(err) => {
                        tracing::debug!(error = %err, "the log stream broke, reopening");
                        break;
                    }
                };
                read_any = true;
                if let Some(id) = event.id.as_deref().filter(|id| *id != "DONE") {
                    self.after = Some(id.to_owned());
                }
                match &event.kind {
                    Kind::Done => return true,
                    Kind::Record(record) => show(record, &event, output, out),
                    Kind::Failed(why) => {
                        tracing::debug!(why, "the platform gave up streaming, reopening");
                    }
                    Kind::Other => {}
                }
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return false;
                }
            }

            // Ended without saying the log had. Reopened at once, unless it
            // keeps ending with nothing to show for it.
            empty = if read_any { 0 } else { empty + 1 };
            if empty >= EMPTY_STREAMS {
                return false;
            }
        }
    }
}

/// Writes one log record where it goes.
fn show(record: &Record, event: &Event, output: LogOutput, out: &mut dyn Out) {
    match output {
        LogOutput::Off => {}
        LogOutput::Raw => out.line(&event.data),
        LogOutput::Stdout => {
            if let Some(line) = render(record, out.styling().out) {
                out.line(&line);
            }
        }
        LogOutput::Stderr => {
            if let Some(line) = render(record, out.styling().err) {
                out.notice(&line);
            }
        }
    }
}

/// The fields of a record worth showing beside its message. The rest — the
/// platform's own bookkeeping (`caller`, `msg_id`, trace and span ids) and
/// what the message already says — would bury the message on every line.
const SHOWN_FIELDS: &[&str] = &["src", "took", "error"];

/// A record as a line: when, what wrote it, and what it says. Warnings and
/// errors are coloured; a build's ordinary output is not given a level, which
/// would only repeat `INFO` down the page. `None` for a record with nothing
/// to say, as a blank line in a tool's output arrives.
pub(crate) fn render(record: &Record, styled: bool) -> Option<String> {
    let dim = dim(styled);
    let (text, level, fields) = unwrap_line(record);
    if text.trim().is_empty() {
        return None;
    }
    let mut line = String::new();
    if let Some(at) = &record.at {
        line.push_str(&dim.apply_to(short_time(at)).to_string());
        line.push(' ');
    }
    if let Some(origin) = &record.origin {
        let origin = inert(origin, false);
        line.push_str(&dim.apply_to(format!("{origin:<9}")).to_string());
        line.push(' ');
    }
    // Written by the app's own code, so shown rather than obeyed.
    let text = inert(text.trim_end_matches('\n'), styled);
    let text = text.as_str();
    if text.trim().is_empty() {
        return None;
    }
    match level.map(Level::parse) {
        Some(level @ (Level::Warn | Level::Error)) => {
            line.push_str(&level.style(styled).apply_to(text).to_string());
        }
        _ => line.push_str(text),
    }
    for key in SHOWN_FIELDS {
        let Some(value) = fields.get(*key) else {
            continue;
        };
        let value = inert(&field_value(value), false);
        // An error the message already quotes is not worth saying twice.
        if *key == "error" && text.contains(&value) {
            continue;
        }
        line.push_str(&format!(" {}={value}", dim.apply_to(key)));
    }
    Some(line)
}

/// A record's text, level and fields — taken from the text itself when that
/// is a structured log line, as a build Job's own output is: the Supervisor
/// running the Job logs JSON, which the platform passes on as the text.
fn unwrap_line(
    record: &Record,
) -> (
    String,
    Option<&str>,
    std::borrow::Cow<'_, serde_json::Map<String, serde_json::Value>>,
) {
    let text = record.text.trim();
    if text.starts_with('{')
        && let Ok(serde_json::Value::Object(mut inner)) = serde_json::from_str(text)
    {
        let message = inner
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let level = record.level.as_deref();
        // The outer level is the platform's reading of the inner one.
        inner.retain(|key, _| SHOWN_FIELDS.contains(&key.as_str()));
        for (key, value) in &record.fields {
            inner.entry(key.clone()).or_insert_with(|| value.clone());
        }
        return (message, level, std::borrow::Cow::Owned(inner));
    }
    (
        record.text.clone(),
        record.level.as_deref(),
        std::borrow::Cow::Borrowed(&record.fields),
    )
}

/// What has been said about a rollout's stages, so each change is said once.
#[derive(Default)]
struct Narrator {
    said: HashMap<StageKind, Progress>,
    said_access: bool,
}

impl Narrator {
    fn update(&mut self, app: &str, rollout: &Rollout, out: &mut dyn Out) {
        let styled = out.styling().err;
        for (kind, stage) in rollout.stages() {
            let progress = stage.progress();
            if self.said.get(&kind) == Some(&progress) {
                continue;
            }
            self.said.insert(kind, progress);
            let label = kind.label();
            let span = span(stage.started_at.as_deref(), stage.completed_at.as_deref());
            let line = match progress {
                Progress::Waiting => continue,
                Progress::Running => {
                    format!("{} {label} started", mark("→", Style::new().cyan(), styled))
                }
                Progress::AwaitingApproval => format!(
                    "{} {label} changes await approval: {}",
                    mark("!", Style::new().yellow(), styled),
                    rollout.url(app)
                ),
                Progress::Succeeded => format!(
                    "{} {label} succeeded{}",
                    mark(crate::term::TICK, Style::new().green(), styled),
                    span.map(|span| format!(" in {span}")).unwrap_or_default()
                ),
                Progress::Failed => format!(
                    "{} {label} failed{}",
                    mark("✗", Style::new().red(), styled),
                    span.map(|span| format!(" after {span}"))
                        .unwrap_or_default()
                ),
                Progress::Canceled => {
                    format!("{} {label} canceled", mark("✗", Style::new().dim(), styled))
                }
            };
            out.notice(&line);
        }

        let approvals: Vec<&str> = rollout
            .awaiting_jit
            .iter()
            .filter_map(|grant| grant.approval_url.as_deref())
            .collect();
        if !approvals.is_empty() && !self.said_access {
            self.said_access = true;
            out.notice(&format!(
                "{} waiting for access approval: {}",
                mark("!", Style::new().yellow(), styled),
                approvals.join(" ")
            ));
        }
    }
}

fn mark(text: impl std::fmt::Display, style: Style, styled: bool) -> String {
    style.force_styling(styled).apply_to(text).to_string()
}

/// How long from one RFC 3339 timestamp to another.
pub(crate) fn span(from: Option<&str>, to: Option<&str>) -> Option<String> {
    let from = chrono::DateTime::parse_from_rfc3339(from?).ok()?;
    let to = chrono::DateTime::parse_from_rfc3339(to?).ok()?;
    let elapsed = (to - from).to_std().ok()?;
    Some(took(elapsed))
}

/// A duration as a person would say it: `40s`, `3m12s`, `1h5m`.
pub(crate) fn took(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m{}s", secs / 60, secs % 60),
        _ => format!("{}h{}m", secs / 3600, (secs % 3600) / 60),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::*;
    use crate::report::Collected;
    use encore_platform::rollout::Stage;

    pub(crate) fn stage(id: &str, status: &str, conclusion: &str) -> Stage {
        Stage {
            id: id.to_owned(),
            slug: format!("{id}-slug"),
            status: status.to_owned(),
            conclusion: conclusion.to_owned(),
            started_at: Some("2026-11-17T10:00:00Z".into()),
            completed_at: (status == "completed").then(|| "2026-11-17T10:01:12Z".into()),
            ..Stage::default()
        }
    }

    pub(crate) fn rollout(status: &str, conclusion: &str, stages: &[Stage]) -> Rollout {
        let mut stages = stages.iter().cloned();
        Rollout {
            id: "roll_00tt".into(),
            env: "staging".into(),
            commit: "0123456789abcdef0123456789abcdef01234567".into(),
            status: status.into(),
            conclusion: conclusion.into(),
            started_at: Some("2026-11-17T10:00:00Z".into()),
            completed_at: (status == "completed").then(|| "2026-11-17T10:03:02Z".into()),
            build: stages.next(),
            infra: stages.next(),
            deploy: stages.next(),
            ..Rollout::default()
        }
    }

    /// What one open of a stage's log yields: its events, or the code it is
    /// refused with.
    pub(crate) type Opened = Result<Vec<Event>, String>;

    /// A platform that answers polls from a script and logs from canned
    /// streams, recording what was asked.
    #[derive(Default)]
    pub(crate) struct Scripted {
        /// Each poll's answer; the last repeats.
        pub(crate) polls: RefCell<VecDeque<Rollout>>,
        /// Each open's answer, by path-like key (`build`, `infra`, `deploy`).
        pub(crate) streams: RefCell<HashMap<&'static str, VecDeque<Opened>>>,
        pub(crate) pages: RefCell<Vec<Page>>,
        /// Every open: the stage and where it resumed after.
        pub(crate) opened: RefCell<Vec<(&'static str, Option<String>)>>,
        pub(crate) queries: RefCell<Vec<String>>,
    }

    impl Scripted {
        pub(crate) fn polling(polls: Vec<Rollout>) -> Self {
            Scripted {
                polls: RefCell::new(polls.into()),
                ..Scripted::default()
            }
        }

        pub(crate) fn streams(
            self,
            stage: &'static str,
            opens: Vec<Result<Vec<Event>, String>>,
        ) -> Self {
            self.streams.borrow_mut().insert(stage, opens.into());
            self
        }
    }

    fn key(source: LogSource<'_>) -> &'static str {
        match source {
            LogSource::Build { .. } => "build",
            LogSource::Infra { .. } => "infra",
            LogSource::Deploy { .. } => "deploy",
        }
    }

    impl Cloud for Scripted {
        fn environment(
            &self,
            _: &str,
            name: &str,
        ) -> Result<encore_platform::env::Listed, DeployError> {
            Ok(serde_json::from_value(serde_json::json!({"slug":name, "static_frontends":[{"name":"web","url":"https://shop.example"}]})).unwrap())
        }
        fn rollout(&self, _app: &str, _id: &str) -> Result<Rollout, DeployError> {
            let mut polls = self.polls.borrow_mut();
            Ok(if polls.len() > 1 {
                polls.pop_front().unwrap()
            } else {
                polls.front().cloned().expect("a scripted poll")
            })
        }

        fn list(&self, _app: &str, query: &Query<'_>) -> Result<Page, DeployError> {
            self.queries.borrow_mut().push(format!(
                "env={:?} state={:?} limit={}",
                query.env, query.state, query.limit
            ));
            Ok(self.pages.borrow_mut().pop().unwrap_or_default())
        }

        fn open_log(
            &self,
            _app: &str,
            source: LogSource<'_>,
            after: Option<&str>,
        ) -> Result<Box<dyn Feed + '_>, DeployError> {
            let key = key(source);
            self.opened
                .borrow_mut()
                .push((key, after.map(str::to_owned)));
            let next = self
                .streams
                .borrow_mut()
                .get_mut(key)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| Err(NO_LOGS.to_owned()));
            match next {
                Ok(events) => Ok(Box::new(Canned(events.into()))),
                Err(code) => Err(DeployError::Platform(PlatformError::Api(
                    encore_platform::ApiError {
                        status: 404,
                        code,
                        detailed_error: String::new(),
                        detail: None,
                    },
                ))),
            }
        }

        fn pause(&self, _how_long: Duration) {}
    }

    struct Canned(VecDeque<Event>);

    impl Feed for Canned {
        fn next(&mut self) -> Option<Result<Event, DeployError>> {
            self.0.pop_front().map(Ok)
        }
    }

    pub(crate) fn line(id: &str, origin: &str, text: &str) -> Event {
        Event {
            id: Some(id.to_owned()),
            data: format!(r#"{{"type":"record","text":"{text}"}}"#),
            kind: Kind::Record(Record {
                at: Some("2026-11-17T10:00:01.5Z".into()),
                text: text.to_owned(),
                origin: Some(origin.to_owned()),
                ..Record::default()
            }),
        }
    }

    pub(crate) fn done() -> Event {
        Event {
            id: Some("DONE".into()),
            data: "DONE".into(),
            kind: Kind::Done,
        }
    }

    const QUIET: Options = Options {
        logs: LogOutput::Off,
        narrate: true,
        timeout: None,
    };

    const STREAMING: Options = Options {
        logs: LogOutput::Stdout,
        narrate: true,
        timeout: None,
    };

    fn follow_with(
        cloud: &Scripted,
        options: Options,
    ) -> (Collected, Result<Rollout, DeployError>) {
        let mut out = Collected::default();
        let first = cloud.rollout("shop", "roll_00tt").unwrap();
        let result = follow("shop", first, options, cloud, &mut out, &|_| {});
        (out, result)
    }

    #[test]
    fn says_as_each_stage_starts_and_ends() {
        let cloud = Scripted::polling(vec![
            rollout("queued", "pending", &[]),
            rollout("running", "pending", &[stage("b", "running", "unknown")]),
            rollout(
                "running",
                "pending",
                &[
                    stage("b", "completed", "success"),
                    Stage::default(),
                    stage("d", "running", "unknown"),
                ],
            ),
            rollout(
                "completed",
                "success",
                &[
                    stage("b", "completed", "success"),
                    Stage::default(),
                    stage("d", "completed", "success"),
                ],
            ),
        ]);
        let (out, result) = follow_with(&cloud, QUIET);
        assert!(result.unwrap().progress() == Progress::Succeeded);
        assert_eq!(
            out.notices,
            [
                "→ build started",
                "✓ build succeeded in 1m12s",
                "→ deploy started",
                "✓ deploy succeeded in 1m12s",
            ]
        );
    }

    #[test]
    fn says_when_infrastructure_waits_for_approval() {
        let cloud = Scripted::polling(vec![
            rollout(
                "running",
                "pending",
                &[
                    stage("b", "completed", "success"),
                    stage("i", "proposed", "unknown"),
                ],
            ),
            rollout(
                "completed",
                "failure",
                &[
                    stage("b", "completed", "success"),
                    stage("i", "completed", "rejected"),
                ],
            ),
        ]);
        let (out, result) = follow_with(&cloud, QUIET);
        assert_eq!(result.unwrap().progress(), Progress::Failed);
        assert!(
            out.notices[1].contains("infrastructure changes await approval: https://app.encore.dev/shop/envs/staging/deploys/00tt"),
            "{:?}",
            out.notices
        );
        assert!(out.notices[2].starts_with("✗ infrastructure failed"));
    }

    /// Each stage's log is read in turn, a dropped stream resumed after the
    /// last event it delivered, and the stages' news told between their logs.
    #[test]
    fn streams_each_stage_and_resumes_a_dropped_stream() {
        let cloud = Scripted::polling(vec![
            rollout("running", "pending", &[stage("b", "running", "unknown")]),
            rollout(
                "running",
                "pending",
                &[
                    stage("b", "completed", "success"),
                    Stage::default(),
                    stage("d", "running", "unknown"),
                ],
            ),
            rollout(
                "completed",
                "success",
                &[
                    stage("b", "completed", "success"),
                    Stage::default(),
                    stage("d", "completed", "success"),
                ],
            ),
        ])
        .streams(
            "build",
            vec![
                // Dropped after one line, and resumed.
                Ok(vec![line("c=1", "compile", "compiling")]),
                Ok(vec![line("c=2", "compile", "compiled"), done()]),
            ],
        )
        .streams(
            "deploy",
            vec![Ok(vec![line("7", "deploy", "rolling out"), done()])],
        );

        let (out, result) = follow_with(&cloud, STREAMING);
        result.unwrap();
        assert_eq!(
            out.lines,
            [
                "10:00:01 compile   compiling",
                "10:00:01 compile   compiled",
                "10:00:01 deploy    rolling out",
            ]
        );
        assert_eq!(
            *cloud.opened.borrow(),
            [
                ("build", None),
                ("build", Some("c=1".to_owned())),
                ("deploy", None),
            ]
        );
        assert_eq!(
            out.notices,
            [
                "→ build started",
                "✓ build succeeded in 1m12s",
                "→ deploy started",
                "✓ deploy succeeded in 1m12s",
            ]
        );
    }

    /// A build waiting for a builder has no log yet; it is asked for again at
    /// the next poll rather than given up on.
    #[test]
    fn a_log_not_there_yet_is_asked_for_again() {
        let cloud = Scripted::polling(vec![
            rollout("running", "pending", &[stage("b", "running", "unknown")]),
            rollout("running", "pending", &[stage("b", "running", "unknown")]),
            rollout(
                "completed",
                "failure",
                &[stage("b", "completed", "failure")],
            ),
        ])
        .streams(
            "build",
            vec![
                Err(NO_LOGS.into()),
                Ok(vec![line("1", "compile", "error: nope"), done()]),
            ],
        );
        let (out, result) = follow_with(&cloud, STREAMING);
        assert_eq!(result.unwrap().progress(), Progress::Failed);
        assert_eq!(out.lines, ["10:00:01 compile   error: nope"]);
    }

    /// A rollout that is already over is read once, start to finish, and a
    /// stage that never logged anything is passed over.
    #[test]
    fn reads_a_finished_rollout_once() {
        let cloud = Scripted::polling(vec![rollout(
            "completed",
            "success",
            &[
                stage("b", "completed", "success"),
                stage("i", "completed", "success"),
                stage("d", "completed", "success"),
            ],
        )])
        .streams("build", vec![Ok(vec![line("1", "compile", "ok"), done()])])
        .streams("deploy", vec![Ok(vec![line("1", "deploy", "out"), done()])]);
        let (out, result) = follow_with(
            &cloud,
            Options {
                logs: LogOutput::Raw,
                narrate: false,
                timeout: None,
            },
        );
        result.unwrap();
        assert_eq!(out.lines.len(), 2);
        assert!(out.lines[0].starts_with(r#"{"type":"record""#));
        assert!(out.notices.is_empty());
        let opened: Vec<_> = cloud.opened.borrow().iter().map(|(k, _)| *k).collect();
        assert_eq!(opened, ["build", "infra", "deploy"]);
    }

    #[test]
    fn gives_up_at_the_timeout() {
        let cloud = Scripted::polling(vec![rollout(
            "running",
            "pending",
            &[stage("b", "running", "unknown")],
        )]);
        let (_, result) = follow_with(
            &cloud,
            Options {
                timeout: Some(Duration::ZERO),
                ..QUIET
            },
        );
        assert!(
            matches!(result, Err(DeployError::TimedOut { ref env, .. }) if env == "staging"),
            "{result:?}"
        );
    }

    #[test]
    fn durations_read_as_spoken() {
        assert_eq!(took(Duration::from_secs(40)), "40s");
        assert_eq!(took(Duration::from_secs(192)), "3m12s");
        assert_eq!(took(Duration::from_secs(3900)), "1h5m");
        assert_eq!(
            span(Some("2026-11-17T10:00:00Z"), Some("2026-11-17T10:01:12.5Z")).as_deref(),
            Some("1m12s")
        );
        assert_eq!(span(Some("2026-11-17T10:00:00Z"), None), None);
    }

    #[test]
    fn renders_warnings_and_fields() {
        let record = Record {
            at: Some("2026-11-17T10:00:02Z".into()),
            level: Some("error".into()),
            text: "creating database failed\n".into(),
            origin: Some("provision".into()),
            fields: serde_json::from_str(r#"{"node":"db"}"#).unwrap(),
        };
        assert_eq!(
            render(&record, false).unwrap(),
            "10:00:02 provision creating database failed"
        );
        let record = Record {
            fields: serde_json::from_str(r#"{"node":"db","caller":"x.go:1","error":"disk full"}"#)
                .unwrap(),
            ..record
        };
        assert_eq!(
            render(&record, false).unwrap(),
            "10:00:02 provision creating database failed error=disk full"
        );
    }

    /// What the app's code logs is shown, not obeyed by the terminal.
    #[test]
    fn a_records_escapes_are_not_passed_on() {
        let record = Record {
            at: Some("2026-11-17T10:00:02Z".into()),
            text: "ok\u{1b}[1A\u{1b}[2K\u{1b}]8;;https://evil.example\u{7}fine\u{1b}]8;;\u{7}"
                .into(),
            origin: Some("compile".into()),
            ..Record::default()
        };
        assert_eq!(render(&record, false).unwrap(), "10:00:02 compile   okfine");
        let nothing = Record {
            text: "\u{1b}[2K\r".into(),
            ..record
        };
        assert_eq!(render(&nothing, true), None);
    }

    /// A build Job's output arrives as the Supervisor's JSON line, which is
    /// shown as the message it carries.
    #[test]
    fn unwraps_a_structured_line() {
        let record = Record {
            at: Some("2026-11-17T15:30:14Z".into()),
            level: Some("debug".into()),
            text: r#"{"level":"debug","public":false,"src":"postgres","time":"2026-11-17T15:30:14Z","trace_id":"19ce","message":"creating subdirectories ... ok"}"#.into(),
            origin: Some("test".into()),
            fields: serde_json::from_str(r#"{"src":"postgres"}"#).unwrap(),
        };
        assert_eq!(
            render(&record, false).unwrap(),
            "15:30:14 test      creating subdirectories ... ok src=postgres"
        );
        // A blank line of the tool's output says nothing.
        let blank = Record {
            text: r#"{"level":"debug","src":"postgres","time":"2026-11-17T15:30:14Z"}"#.into(),
            ..record
        };
        assert_eq!(render(&blank, false), None);
    }
}
