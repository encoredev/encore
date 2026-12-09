//! `encore logs --env` — streaming a deployed environment's logs to this
//! terminal.
//!
//! Thin by design: the platform decides what a log line is, and this renders it.
//! The one judgement made here is *which* lines get rendered rather than passed
//! through — a line is formatted only when it is JSON carrying both a `level`
//! and a `message`, which is the same test `encore run` applies to a local
//! service's output. Anything else is written exactly as it arrived, because a
//! log stream that quietly reformats what it does not understand is worse than
//! one that does nothing.
//!
//! The rendered shape matches `encore run`'s plain output — `HH:MM:SS LEVEL
//! message key=value` — so the two feeds read the same. It is not the *same
//! code*: the run TUI's `LogLine` carries a service name, which a cloud log line
//! has no equivalent of, and this one colours levels where that one does not.
//! Sharing would mean bending both to fit, for a dozen lines.

use std::path::Path;

use console::Style;
use encore_lib::manifest::ManifestError;
use encore_lib::paths::RootError;
use encore_platform::env::{self as cloud_env, StateKind};
use encore_platform::logs::{self as cloud_logs, LogStream, PRIMARY_ENV};
use encore_platform::{AuthError, PlatformError};

use crate::located::Located;
use crate::report::{Hint, Out, Streams, no_such_env};
use crate::session::Session;

/// What `encore logs --env` streams, and how.
#[derive(Debug, Default)]
pub struct Logs {
    /// The environment to stream from, defaulting to the app's primary one:
    /// its name or its id, as the Platform Dashboard shows it.
    pub env: Option<String>,

    /// Print every line exactly as the platform sent it, without formatting.
    pub json: bool,

    /// Do not print the notice that the stream is connected and waiting.
    pub quiet: bool,
}

/// What went wrong streaming logs.
#[derive(Debug, thiserror::Error)]
pub enum LogsError {
    #[error(transparent)]
    Root(#[from] RootError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error(transparent)]
    Auth(#[from] AuthError),

    #[error(transparent)]
    Platform(#[from] PlatformError),

    /// The directory is an Encore app, but not one on Encore Cloud — so there
    /// are no deployed environments and nothing to stream.
    #[error("this app is not linked to the Encore Platform")]
    NotLinked,

    /// The platform's `env_not_found`.
    #[error("{}", no_such_env(app, env, found))]
    NoSuchEnv {
        app: String,
        env: String,
        /// Named in the message; empty when they could not be fetched, which
        /// the wording accounts for.
        found: Vec<String>,
    },

    /// The platform's `no_primary_env`: no environment was asked for and the app
    /// has no default to fall back on.
    #[error("{app} has no primary environment")]
    NoPrimaryEnv { app: String },

    /// There is nothing running to produce logs.
    ///
    /// Arrived at rather than reported: the platform answers this with a bare
    /// `internal`, so it takes a second question to tell it apart from the
    /// platform being unwell. See [`refused`].
    #[error("{app}'s {env:?} environment {why}, so there are no logs")]
    NothingDeployed {
        app: String,
        env: String,
        /// The platform's own account of the state, so that a deploy in flight
        /// and one that failed do not claim to be the same thing.
        why: String,
    },

    /// Everything that is not this command's own failure — today only building
    /// the tokio runtime, which is `anyhow` all the way down.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Hint for LogsError {
    fn hint(&self) -> Option<&str> {
        match self {
            LogsError::NotLinked => {
                Some("run `encore platform link` to connect this app to the Encore Platform")
            }
            // The message already names them, so only `--env` is left to say.
            LogsError::NoSuchEnv { found, .. } if !found.is_empty() => {
                Some("specify one with --env")
            }
            LogsError::NoSuchEnv { .. } | LogsError::NoPrimaryEnv { .. } => Some(
                "specify an environment with --env, or check the Platform Dashboard for this app's environments",
            ),
            LogsError::NothingDeployed { .. } => Some(
                "deploy to this environment first by pushing to the `encore` remote \
                 or to the connected GitHub repository",
            ),
            LogsError::Root(err) => err.hint(),
            LogsError::Auth(err) => err.hint(),
            LogsError::Platform(err) => err.hint(),
            LogsError::Manifest(_) | LogsError::Other(_) => None,
        }
    }
}

/// Where the log stream comes from.
///
/// A trait so the command can be tested without a platform: the interesting
/// behaviour is what happens to the lines, not how they are fetched.
trait Platform {
    /// Opens the stream, or reports why the platform would not.
    fn open(&self, app: &str, env: &str) -> Result<Box<dyn Feed + '_>, PlatformError>;

    /// What the environment is doing. Asked only to explain a failure.
    fn env_state(&self, app: &str, env: &str) -> Result<StateKind, PlatformError>;

    /// Every environment the app has. Asked only to explain a failure, so a
    /// working stream never pays for it.
    fn envs(&self, app: &str) -> Result<Vec<String>, PlatformError>;
}

/// An open stream, read a line at a time. `None` ends it.
trait Feed {
    fn next(&mut self) -> Option<Result<String, PlatformError>>;
}

impl Platform for Session {
    fn open(&self, app: &str, env: &str) -> Result<Box<dyn Feed + '_>, PlatformError> {
        let stream =
            self.runtime
                .block_on(cloud_logs::stream(&self.client, &self.token, app, env))?;
        Ok(Box::new(Streaming {
            runtime: &self.runtime,
            stream,
        }))
    }

    fn env_state(&self, app: &str, env: &str) -> Result<StateKind, PlatformError> {
        self.runtime
            .block_on(cloud_env::get(&self.client, &self.token, app, env))
            .map(|env| env.state.kind)
    }

    fn envs(&self, app: &str) -> Result<Vec<String>, PlatformError> {
        self.runtime
            .block_on(cloud_env::names(&self.client, &self.token, app))
    }
}

/// An open [`LogStream`], read from the runtime that opened it.
///
/// The socket is registered with that runtime's reactor, so every read has to go
/// back through it — which is also what keeps the connection alive, since the
/// server's pings are answered by the act of reading.
struct Streaming<'a> {
    runtime: &'a tokio::runtime::Runtime,
    stream: LogStream,
}

impl Feed for Streaming<'_> {
    fn next(&mut self) -> Option<Result<String, PlatformError>> {
        self.runtime.block_on(self.stream.next_line())
    }
}

/// Runs `encore logs --env`.
pub fn run(args: Logs) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    match execute(&cwd, &args) {
        Ok(()) => Ok(()),
        Err(err) => crate::report::fail(&err),
    }
}

/// Resolves the app, connects, and streams.
fn execute(cwd: &Path, args: &Logs) -> Result<(), LogsError> {
    let app = Located::find::<LogsError>(cwd)?
        .app_id
        .ok_or(LogsError::NotLinked)?;

    let cloud = Session::connect::<LogsError>()?;
    execute_with(
        &app,
        args,
        &cloud,
        &mut Streams::detect(),
        crate::term::colors_enabled_stdout(),
    )
}

/// Streams `app`'s logs into `out`, given somewhere to stream from.
fn execute_with(
    app: &str,
    args: &Logs,
    platform: &dyn Platform,
    out: &mut dyn Out,
    styled: bool,
) -> Result<(), LogsError> {
    let env = args.env.as_deref().unwrap_or(PRIMARY_ENV);
    let mut feed = platform
        .open(app, env)
        .map_err(|err| refused(platform, app, env, err))?;

    if !args.quiet {
        // Said only once the stream is open, so it is also the confirmation that
        // the environment resolved and there was something to connect to.
        let opened = out.dimmed("Connected, waiting for logs…");
        out.notice(&opened);
    }

    while let Some(line) = feed.next() {
        out.line(&render(&line?, args.json, styled));
    }
    Ok(())
}

/// Turns a refusal into something the user can act on.
///
/// Two of these the platform names outright. The third it does not: a stream it
/// cannot open for a reason it has no code for — an environment with no deploy
/// targets, most often — comes back as `internal` with no detail, which reads as
/// "the platform is having trouble" when usually the platform is fine and the
/// environment is simply empty. Rather than guess either way, ask: an
/// environment with nothing running explains itself, and one that *is* running
/// means the original error was the truth after all.
///
/// The question is asked only on this path, so a working stream never pays for
/// it, and its own failure is discarded — a diagnosis that goes wrong must not
/// replace the error it was sent to explain.
fn refused(platform: &dyn Platform, app: &str, env: &str, err: PlatformError) -> LogsError {
    match err.code() {
        Some("env_not_found") => LogsError::NoSuchEnv {
            app: app.to_owned(),
            env: env.to_owned(),
            // Discarded on failure, like the state question below: a
            // suggestion that cannot be built must not replace the error.
            found: platform.envs(app).unwrap_or_default(),
        },
        Some("no_primary_env") => LogsError::NoPrimaryEnv {
            app: app.to_owned(),
        },
        Some("internal") => match platform.env_state(app, env) {
            Ok(state) => match state.describe() {
                Some(why) => LogsError::NothingDeployed {
                    app: app.to_owned(),
                    env: env.to_owned(),
                    why: why.to_owned(),
                },
                None => LogsError::Platform(err),
            },
            Err(_) => LogsError::Platform(err),
        },
        _ => LogsError::Platform(err),
    }
}

/// How a line is shown: formatted when it is a structured log line, and
/// untouched otherwise or when `raw` was asked for.
fn render(line: &str, raw: bool, styled: bool) -> String {
    if raw {
        return line.to_owned();
    }
    match Entry::parse(line) {
        Some(entry) => entry.render(styled),
        None => line.to_owned(),
    }
}

/// A structured log line, in the shape every environment log provider emits.
///
/// The `severity`/`timestamp` spellings are accepted as well as `level`/`time`.
/// No env log stream sends them today — the platform applies those overrides to
/// build and deploy logs only — but they cost a fallback each, and not reading
/// them would mean showing a raw JSON blob instead of a log line.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    ts: String,
    level: Level,
    message: String,
    fields: Vec<(String, String)>,
}

impl Entry {
    /// Reads a line, or `None` if it is not a structured log line.
    ///
    /// Both a level and a message are required. Requiring the pair is what keeps
    /// an application's own JSON output — which may well have a `message` — from
    /// being taken apart and reassembled as though it were a log line.
    fn parse(line: &str) -> Option<Self> {
        let serde_json::Value::Object(map) = serde_json::from_str(line.trim()).ok()? else {
            return None;
        };
        let text = |keys: &[&str]| {
            keys.iter()
                .find_map(|key| map.get(*key).and_then(serde_json::Value::as_str))
        };

        let level = Level::parse(text(&["level", "severity"])?);
        // The one field the overrides never rename, in either shape.
        let message = text(&["message"])?.to_owned();
        let ts = text(&["time", "timestamp"])
            .map(short_time)
            .unwrap_or_default();
        let fields = map
            .iter()
            .filter(|(key, _)| {
                !matches!(
                    key.as_str(),
                    "level" | "severity" | "message" | "time" | "timestamp"
                )
            })
            .map(|(key, value)| (key.clone(), field_value(value)))
            .collect();
        // Note this is the order the fields were *logged* in, not alphabetical:
        // `serde_json` is built with `preserve_order` workspace-wide (see
        // `encore_goparser`), so its maps are insertion-ordered. That is the
        // same order `encore run` shows a local service's fields in, which is
        // why it is worth depending on rather than sorting here.

        Some(Entry {
            ts,
            level,
            message,
            fields,
        })
    }

    /// The line as it is shown.
    fn render(&self, styled: bool) -> String {
        let dim = dim(styled);
        let mut out = String::new();
        if !self.ts.is_empty() {
            out.push_str(&dim.apply_to(&self.ts).to_string());
            out.push(' ');
        }
        out.push_str(
            &self
                .level
                .style(styled)
                .apply_to(format!("{:<5}", self.level.label()))
                .to_string(),
        );
        out.push(' ');
        out.push_str(&self.message);
        for (key, value) in &self.fields {
            out.push_str(&format!(" {}={value}", dim.apply_to(key)));
        }
        out
    }
}

/// How serious a log line says it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    /// Maps the spellings the runtimes use, matching the daemon's reading of a
    /// local run's output so the same line reads the same either way.
    pub(crate) fn parse(level: &str) -> Self {
        match level {
            "trace" => Level::Trace,
            "debug" => Level::Debug,
            "warn" | "warning" => Level::Warn,
            "error" | "fatal" | "panic" => Level::Error,
            _ => Level::Info,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Level::Trace => "TRACE",
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }

    pub(crate) fn style(self, styled: bool) -> Style {
        let base = match self {
            Level::Trace | Level::Debug => Style::new().dim(),
            Level::Info => Style::new().green(),
            Level::Warn => Style::new().yellow(),
            Level::Error => Style::new().red(),
        };
        base.force_styling(styled)
    }
}

/// The style for everything that frames the message rather than being it.
pub(crate) fn dim(styled: bool) -> Style {
    Style::new().dim().force_styling(styled)
}

/// A field value as text: strings unquoted, everything else as JSON.
pub(crate) fn field_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `HH:MM:SS` from an RFC 3339 timestamp, or the timestamp unchanged.
///
/// The date is dropped because a stream is watched live and every line carries
/// the same one; `--json` keeps the full value for anything that needs it.
pub(crate) fn short_time(ts: &str) -> String {
    match (ts.find('T'), ts.find('.')) {
        (Some(t), Some(dot)) if dot > t => ts[t + 1..dot].to_owned(),
        (Some(t), None) => ts[t + 1..].trim_end_matches('Z').to_owned(),
        _ => ts.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::report::Collected;

    /// A canned stream: what the platform would have answered.
    struct Scripted {
        /// The lines to hand out, or the refusal to open with.
        feed: RefCell<Option<Vec<Result<String, PlatformError>>>>,
        refusal: Option<PlatformError>,
        /// The (app, env) `open` was called with.
        opened: RefCell<Option<(String, String)>>,
        /// What the environment would say it is doing, or an error if asking
        /// fails. `Ready` unless a test says otherwise, so no test that is not
        /// about the diagnosis accidentally depends on it.
        state: Result<StateKind, ()>,
        /// Whether the state was in fact asked for.
        asked_state: std::cell::Cell<bool>,
        /// The app's environments, or an error if listing them fails.
        envs: Result<Vec<String>, ()>,
    }

    impl Scripted {
        fn of(lines: Vec<&str>) -> Self {
            Scripted {
                feed: RefCell::new(Some(
                    lines.into_iter().map(|line| Ok(line.to_owned())).collect(),
                )),
                refusal: None,
                opened: RefCell::new(None),
                state: Ok(StateKind::Ready),
                asked_state: std::cell::Cell::new(false),
                envs: Ok(Vec::new()),
            }
        }

        fn refusing(err: PlatformError) -> Self {
            Scripted {
                feed: RefCell::new(Some(Vec::new())),
                refusal: Some(err),
                opened: RefCell::new(None),
                state: Ok(StateKind::Ready),
                asked_state: std::cell::Cell::new(false),
                envs: Ok(Vec::new()),
            }
        }

        /// The same, for an app with these environments to suggest from.
        fn refusing_with_envs(err: PlatformError, names: &[&str]) -> Self {
            Scripted {
                envs: Ok(names.iter().map(|n| (*n).to_owned()).collect()),
                ..Scripted::refusing(err)
            }
        }

        /// The same, for an environment in some other state.
        fn refusing_while(err: PlatformError, state: Result<StateKind, ()>) -> Self {
            Scripted {
                state,
                ..Scripted::refusing(err)
            }
        }

        /// The environment this was asked to stream.
        fn env(&self) -> String {
            self.opened.borrow().as_ref().unwrap().1.clone()
        }
    }

    impl Platform for Scripted {
        fn envs(&self, _: &str) -> Result<Vec<String>, PlatformError> {
            self.envs.clone().map_err(|()| refusal(503, "internal"))
        }

        fn open(&self, app: &str, env: &str) -> Result<Box<dyn Feed + '_>, PlatformError> {
            *self.opened.borrow_mut() = Some((app.to_owned(), env.to_owned()));
            match &self.refusal {
                // Cloned rather than taken: `open` is called once, and a clone
                // keeps this shared reference honest.
                Some(err) => Err(clone_error(err)),
                None => Ok(Box::new(Canned {
                    lines: self.feed.borrow_mut().take().unwrap_or_default().into(),
                })),
            }
        }

        fn env_state(&self, _app: &str, _env: &str) -> Result<StateKind, PlatformError> {
            self.asked_state.set(true);
            self.state.map_err(|()| refusal(503, "unavailable"))
        }
    }

    /// A stream that never opens, standing in for one the command never reached.
    struct Canned {
        lines: std::collections::VecDeque<Result<String, PlatformError>>,
    }

    impl Feed for Canned {
        fn next(&mut self) -> Option<Result<String, PlatformError>> {
            self.lines.pop_front()
        }
    }

    /// The two failures the tests need to hand back more than once.
    fn clone_error(err: &PlatformError) -> PlatformError {
        match err {
            PlatformError::Api(api) => PlatformError::Api(api.clone()),
            other => panic!("cannot clone {other:?}"),
        }
    }

    fn refusal(status: u16, code: &str) -> PlatformError {
        PlatformError::Api(encore_platform::ApiError {
            status,
            code: code.to_owned(),
            detailed_error: String::new(),
            detail: None,
        })
    }

    /// Collects what would have been printed, keeping the two streams apart.
    /// Streams with colour off, which is what a pipe or a test gets.
    fn stream_into(platform: &dyn Platform, args: &Logs) -> (Collected, Result<(), LogsError>) {
        let mut out = Collected::default();
        let result = execute_with("shop-a4b2", args, platform, &mut out, false);
        (out, result)
    }

    const HELLO: &str =
        r#"{"level":"info","time":"2026-08-31T09:41:07.123Z","message":"listening"}"#;

    #[test]
    fn formats_a_structured_line() {
        assert_eq!(render(HELLO, false, false), "09:41:07 INFO  listening");
    }

    /// `--json` is a promise that what is printed is what arrived, so nothing —
    /// not even a line this could format — is touched.
    #[test]
    fn passes_every_line_through_untouched_for_json() {
        assert_eq!(render(HELLO, true, false), HELLO);
    }

    /// Whatever a service writes to stdout ends up here too, and it is not all
    /// JSON.
    #[test]
    fn leaves_a_line_that_is_not_json_alone() {
        let line = "panic: runtime error: index out of range [3]";
        assert_eq!(render(line, false, false), line);
    }

    /// An application's own JSON output may well have a `message`. Without a
    /// level it is not a log line, and taking it apart would be a liberty.
    #[test]
    fn leaves_json_that_is_not_a_log_line_alone() {
        let line = r#"{"message":"a payload","to":"someone"}"#;
        assert_eq!(render(line, false, false), line);
    }

    #[test]
    fn accepts_the_gcp_spellings_of_level_and_time() {
        let line = r#"{"severity":"error","timestamp":"2026-08-31T09:41:07.9Z","message":"boom"}"#;
        assert_eq!(render(line, false, false), "09:41:07 ERROR boom");
    }

    /// Extra keys are the whole point of structured logging, so they are shown —
    /// with non-strings as the JSON they were, and in the order they were
    /// logged. That order rests on `serde_json`'s `preserve_order`, which the
    /// workspace enables; this test is the tripwire if that ever goes away.
    #[test]
    fn shows_the_remaining_fields_in_the_order_they_were_logged() {
        let line = r#"{"level":"warn","message":"slow","route":"/pay","ms":812,"retry":true}"#;
        assert_eq!(
            render(line, false, false),
            "WARN  slow route=/pay ms=812 retry=true"
        );
    }

    /// A line with no timestamp is still a line; it just starts at the level.
    #[test]
    fn renders_a_line_that_carries_no_timestamp() {
        assert_eq!(
            render(r#"{"level":"debug","message":"tick"}"#, false, false),
            "DEBUG tick"
        );
    }

    #[test]
    fn shortens_timestamps_to_the_time_of_day() {
        assert_eq!(short_time("2026-08-31T09:41:07.123456Z"), "09:41:07");
        assert_eq!(short_time("2026-08-31T09:41:07Z"), "09:41:07");
        // Anything that is not RFC 3339 is shown as it came.
        assert_eq!(short_time("just now"), "just now");
    }

    #[test]
    fn streams_every_line_the_platform_sends() {
        let platform = Scripted::of(vec![HELLO, "raw output"]);
        let (out, result) = stream_into(&platform, &Logs::default());

        assert!(result.is_ok());
        assert_eq!(out.lines, ["09:41:07 INFO  listening", "raw output"]);
    }

    /// The notice is a word from the CLI, not a log line: a redirect that
    /// captures logs must not capture it.
    #[test]
    fn announces_the_connection_on_the_other_stream() {
        let platform = Scripted::of(vec![HELLO]);
        let (out, _) = stream_into(&platform, &Logs::default());

        assert_eq!(out.notices, ["Connected, waiting for logs…"]);
        assert_eq!(out.lines.len(), 1);
    }

    #[test]
    fn says_nothing_of_its_own_when_quiet() {
        let platform = Scripted::of(vec![HELLO]);
        let args = Logs {
            quiet: true,
            ..Logs::default()
        };
        let (out, _) = stream_into(&platform, &args);

        assert!(out.notices.is_empty());
        assert_eq!(out.lines.len(), 1);
    }

    /// Naming no environment asks for the app's default, which the platform
    /// resolves — the CLI does not go looking for it first.
    #[test]
    fn streams_the_primary_environment_by_default() {
        let platform = Scripted::of(vec![]);
        stream_into(&platform, &Logs::default()).1.unwrap();
        assert_eq!(platform.env(), "@primary");
    }

    #[test]
    fn streams_the_named_environment_when_given_one() {
        let platform = Scripted::of(vec![]);
        let args = Logs {
            env: Some("prod".to_owned()),
            ..Logs::default()
        };
        stream_into(&platform, &args).1.unwrap();
        assert_eq!(platform.env(), "prod");
    }

    /// The app id comes from `encore.app.json`, so an unknown environment is worth
    /// naming both halves of.
    #[test]
    fn names_the_app_and_the_environment_that_was_not_found() {
        let platform = Scripted::refusing(refusal(404, "env_not_found"));
        let args = Logs {
            env: Some("prod".to_owned()),
            ..Logs::default()
        };
        let err = stream_into(&platform, &args).1.unwrap_err();

        assert!(
            matches!(&err, LogsError::NoSuchEnv { app, env, .. } if app == "shop-a4b2" && env == "prod"),
            "got {err:?}"
        );
        assert!(err.hint().unwrap().contains("--env"));
    }

    /// A mistyped `--env` gets the same answer here as it does from
    /// `encore secret set` and `encore deploy new`.
    #[test]
    fn a_mistyped_environment_is_answered_with_the_name_it_probably_meant() {
        let platform =
            Scripted::refusing_with_envs(refusal(404, "env_not_found"), &["prod", "staging"]);
        let args = Logs {
            env: Some("stging".to_owned()),
            ..Logs::default()
        };
        let err = stream_into(&platform, &args).1.unwrap_err();

        assert!(
            err.to_string().contains(r#"did you mean "staging"?"#),
            "{err}"
        );
        // The message names it, so the hint has only the flag left to give.
        assert_eq!(err.hint(), Some("specify one with --env"));
    }

    /// The listing is one more request that can fail, and a suggestion that
    /// cannot be built must not replace the error it was there to improve.
    #[test]
    fn an_unfetchable_listing_still_reports_the_missing_environment() {
        let mut platform = Scripted::refusing(refusal(404, "env_not_found"));
        platform.envs = Err(());
        let args = Logs {
            env: Some("stging".to_owned()),
            ..Logs::default()
        };
        let err = stream_into(&platform, &args).1.unwrap_err();

        assert!(err.to_string().contains("no environment named"), "{err}");
        // With nothing to name, the dashboard is worth a trip after all.
        assert!(err.hint().unwrap().contains("Dashboard"), "{err:?}");
    }

    /// A different sentence from the one above: the environment asked for was
    /// the app's default, and it has none — so there is nothing to correct.
    #[test]
    fn reports_an_app_with_no_default_environment_separately() {
        let platform = Scripted::refusing(refusal(404, "no_primary_env"));
        let err = stream_into(&platform, &Logs::default()).1.unwrap_err();

        assert!(
            matches!(&err, LogsError::NoPrimaryEnv { app } if app == "shop-a4b2"),
            "got {err:?}"
        );
    }

    /// Every other refusal is the platform's to explain.
    #[test]
    fn passes_an_unrecognised_refusal_through() {
        let platform = Scripted::refusing(refusal(403, "permission_denied"));
        let err = stream_into(&platform, &Logs::default()).1.unwrap_err();

        assert!(matches!(err, LogsError::Platform(_)), "got {err:?}");
    }

    /// A stream that breaks partway keeps what it already printed and reports
    /// why it stopped — it does not reconnect, because there is nothing to
    /// resume from and the gap would be invisible.
    #[test]
    fn stops_at_a_broken_stream_and_keeps_what_arrived() {
        let platform = Scripted {
            feed: RefCell::new(Some(vec![
                Ok(HELLO.to_owned()),
                Err(refusal(500, "internal")),
                Ok("never reached".to_owned()),
            ])),
            ..Scripted::of(vec![])
        };
        let (out, result) = stream_into(&platform, &Logs::default());

        assert_eq!(out.lines, ["09:41:07 INFO  listening"]);
        assert!(matches!(result, Err(LogsError::Platform(_))));
    }

    /// The platform reports "nothing is deployed here" as a bare `internal`, so
    /// the difference is found by asking, not by reading the refusal.
    #[test]
    fn tells_an_empty_environment_apart_from_an_unwell_platform() {
        let platform = Scripted::refusing_while(refusal(500, "internal"), Ok(StateKind::Inactive));
        let err = stream_into(&platform, &Logs::default()).1.unwrap_err();

        assert!(
            matches!(&err, LogsError::NothingDeployed { app, env, why }
                if app == "shop-a4b2" && env == "@primary"
                    && why == "has never been deployed to"),
            "got {err:?}"
        );
        assert!(err.hint().unwrap().contains("deploy"));
    }

    /// The other half of that: an environment that *is* running means the 500
    /// was the truth, and the platform's own account of it stands.
    #[test]
    fn keeps_the_platform_error_when_the_environment_is_running() {
        let platform = Scripted::refusing_while(refusal(500, "internal"), Ok(StateKind::Ready));
        let err = stream_into(&platform, &Logs::default()).1.unwrap_err();

        assert!(matches!(err, LogsError::Platform(_)), "got {err:?}");
    }

    /// A diagnosis that cannot be made must leave the original error alone
    /// rather than replace it with a failure to investigate it.
    #[test]
    fn keeps_the_platform_error_when_the_state_cannot_be_read() {
        let platform = Scripted::refusing_while(refusal(500, "internal"), Err(()));
        let err = stream_into(&platform, &Logs::default()).1.unwrap_err();

        assert!(matches!(err, LogsError::Platform(_)), "got {err:?}");
    }

    /// The extra request belongs to the failure path only; a stream that opens
    /// must not pay for it.
    #[test]
    fn does_not_ask_about_the_environment_when_the_stream_opens() {
        let platform = Scripted::of(vec![HELLO]);
        stream_into(&platform, &Logs::default()).1.unwrap();
        assert!(!platform.asked_state.get());
    }

    /// Nor when the platform already said what was wrong.
    #[test]
    fn does_not_ask_about_the_environment_for_a_refusal_that_names_itself() {
        let platform = Scripted::refusing(refusal(404, "env_not_found"));
        stream_into(&platform, &Logs::default()).1.unwrap_err();
        assert!(!platform.asked_state.get());
    }

    /// Colour is the only difference styling makes; the text is the same.
    #[test]
    fn styles_only_the_frame_around_the_message() {
        let styled = render(HELLO, false, true);
        assert!(styled.contains("listening"));
        assert!(styled.contains('\u{1b}'), "expected colour in {styled:?}");
        assert_eq!(
            console::strip_ansi_codes(&styled),
            "09:41:07 INFO  listening"
        );
    }
}
