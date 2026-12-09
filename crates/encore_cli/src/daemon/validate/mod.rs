//! **Validation runs**: a one-off system test, written for the occasion (by
//! an agent, most often, to check that a change does what it should), run
//! against the whole app in its test session and reported on.
//!
//! A run is given a test file in one of the app's languages. The daemon
//! makes it a system test suite of the app without touching the app's
//! files: the suite is written into an *overlay*,
//! `<app>/.encore/validations/<id>`, a directory the app's parse takes in
//! while the run lasts but its walk never finds (parser
//! `ParseSession::set_overlays`). Its suite is hidden: it gets the clients
//! and the reads a suite's code gets, but `encore test` runs it only when it
//! is named, and what is wrong in it is the run's problem, not the app's.
//! [`scaffold`] writes what the file needs around it in each language.
//!
//! The run is then `encore test` of that suite, as a job, with every test's
//! browser recorded. What it reports ([`Report`]): whether the file was
//! accepted, each test's outcome and time and trace (the test's root span
//! in the test session's telemetry), the browser recording of each test
//! that drove one, and the runner's output. The report is kept in the
//! overlay (`result.json`), with the recordings, for [`KEEP`]: read after
//! the run, by a view that plays the recordings back, its overlay is no
//! longer in the parse.

pub(crate) mod scaffold;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use encore_parser::ir::{ServiceLang, SuiteData};

use super::jobs::{JobRegistry, TestSpec};
use super::workspace::{Registry, WorkspaceId};

/// Where the overlays are, in the app's `.encore`.
const DIR: &str = "validations";

/// How long a run's overlay is kept after it was made.
const KEEP: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// How many runs of an app are kept, the newest.
const KEEP_RUNS: usize = 20;

/// The report's file in the overlay.
const REPORT_FILE: &str = "result.json";

/// The most of the runner's output a report holds: its end.
const MAX_OUTPUT: usize = 256 * 1024;

/// How long, after the test command ended, the tests' spans and recordings
/// are waited for: each is sent as its test ends, and stored a moment
/// after.
const SETTLE: Duration = Duration::from_secs(8);
/// How long nothing new must arrive for them to be all there.
const QUIET: Duration = Duration::from_millis(1200);
const POLL: Duration = Duration::from_millis(200);

/// What a run is asked to do.
#[derive(Debug, Clone)]
pub struct Spec {
    /// The test file's language; `None` for the app's, if it has one.
    pub lang: Option<ServiceLang>,
    /// The test file.
    pub code: String,
    /// Whose data its tests run on.
    pub data: SuiteData,
    /// A TypeScript test's runner: `vitest`, `bun` or `node`.
    pub runner: Option<String>,
}

/// Where a run stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// The suite is being written and parsed.
    Preparing,
    /// Its tests are running.
    Running,
    /// They ran and passed.
    Passed,
    /// They ran, and one failed, or the runner did.
    Failed,
    /// The test file has problems the parse found: nothing ran.
    Invalid,
    /// It could not be run, as `problems` says.
    Error,
    /// It was stopped.
    Cancelled,
}

impl State {
    pub fn is_done(self) -> bool {
        !matches!(self, State::Preparing | State::Running)
    }
}

/// What a run did: its report, as it stands.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    /// The run's id, e.g. `v3k9x2ab`.
    pub id: String,
    /// The app's directory.
    pub app: String,
    pub lang: String,
    /// Its suite's name.
    pub suite: String,
    /// The test file, as written in the overlay.
    pub file: String,
    pub state: State,
    pub started_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_unix_ms: Option<u64>,
    /// The `encore test` job, for `job`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub job: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Why it is invalid or could not run, rendered.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub problems: String,
    /// What to know of how the test was run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Each test, in the order they began.
    pub tests: Vec<TestResult>,
    /// The end of what the runner wrote, without color.
    #[serde(default)]
    pub output: String,
}

/// A test of a run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestResult {
    /// As its runner names it.
    pub name: String,
    /// Its id: what the app's telemetry for it carries, as
    /// `encore.test.id`.
    pub test_id: String,
    /// `passed`, or `failed`.
    pub outcome: String,
    pub started_unix_ms: f64,
    pub duration_ms: f64,
    /// The trace its own span is the root of, in the test session's
    /// telemetry (`traces_get` with `test_session`).
    pub trace_id: String,
    /// What its browser recorded, if it drove one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording: Option<Recording>,
}

/// What a test's browser recorded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recording {
    /// The directory it is in: `recording.html` (opens in a browser),
    /// `recording.json` (its data), `timeline.json`, `page-N.png`.
    pub dir: String,
    /// The pages it recorded, by URL.
    pub pages: Vec<String>,
    /// How many of each kind of row its timeline has: `step`, `action`,
    /// `request`, `problem`, and the app's spans.
    pub rows: BTreeMap<String, u32>,
    /// The problems the browser saw: console errors, uncaught exceptions,
    /// failed requests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
    pub screenshots: u32,
    /// The size of its data, in bytes.
    pub bytes: u64,
}

/// A run under way, or lately done.
pub struct Run {
    dir: PathBuf,
    report: watch::Sender<Report>,
    cancel: tokio_util::sync::CancellationToken,
}

impl Run {
    /// Its report as it stands.
    pub fn report(&self) -> Report {
        self.report.borrow().clone()
    }

    /// Waits up to `timeout` for it to be done, and returns its report.
    pub async fn wait(&self, timeout: Duration) -> Report {
        let mut rx = self.report.subscribe();
        let _ = tokio::time::timeout(timeout, rx.wait_for(|r| r.state.is_done())).await;
        self.report()
    }

    fn update(&self, change: impl FnOnce(&mut Report)) {
        self.report.send_modify(change);
        let report = self.report();
        // Kept beside the run, so that it is read after the daemon has
        // forgotten it.
        if let Ok(json) = serde_json::to_vec_pretty(&report) {
            let _ = std::fs::write(self.dir.join(REPORT_FILE), json);
        }
    }
}

/// The daemon's validation runs.
#[derive(Default)]
pub struct Validations {
    runs: Mutex<BTreeMap<String, Arc<Run>>>,
}

impl Validations {
    /// Starts a run of `spec` against the app at `app_root`, and returns it
    /// at once, preparing.
    pub async fn start(
        self: &Arc<Self>,
        workspaces: &Arc<Registry>,
        jobs: &Arc<JobRegistry>,
        app_root: &Path,
        spec: Spec,
    ) -> Result<Arc<Run>, String> {
        let app_root = WorkspaceId::resolve(app_root).app_root;
        let revision = workspaces
            .revision(&app_root)
            .await
            .map_err(|status| status.message().to_string())?;
        if let Some(why) = revision.error_message() {
            return Err(format!(
                "cannot run validation test because the app has parse errors:\n{why}"
            ));
        }
        let meta = &revision.snapshot.output.metadata;
        let lang = match spec.lang {
            Some(lang) => lang,
            None => {
                let mut langs: Vec<ServiceLang> =
                    meta.services.iter().map(|svc| svc.lang).collect();
                langs.sort_by_key(|lang| lang.as_str());
                langs.dedup();
                match langs.as_slice() {
                    [lang] => *lang,
                    [] => {
                        return Err(
                            "the app has no services; specify `lang` for the validation test"
                                .to_string(),
                        );
                    }
                    several => {
                        let names: Vec<&str> = several.iter().map(|l| l.as_str()).collect();
                        return Err(format!(
                            "the app has services in multiple languages ({}); specify `lang` for the validation test",
                            names.join(", ")
                        ));
                    }
                }
            }
        };

        let id = new_id();
        let name = format!("validation-{id}");
        let root = runs_dir(&app_root);
        self.prune(&root);
        let dir = root.join(&id);
        let ask = scaffold::Ask {
            app_root: &app_root,
            dir: &dir,
            name: &name,
            lang,
            code: &spec.code,
            data: spec.data,
            runner: spec.runner.as_deref(),
            meta,
            go_modules: &revision.snapshot.go_modules,
        };
        let written = match scaffold::write(&ask) {
            Ok(written) => written,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(err);
            }
        };

        let report = Report {
            id: id.clone(),
            app: app_root.to_string_lossy().into_owned(),
            lang: lang.as_str().to_string(),
            suite: name,
            file: written.file.to_string_lossy().into_owned(),
            state: State::Preparing,
            started_unix_ms: now_ms(),
            ended_unix_ms: None,
            job: String::new(),
            exit_code: None,
            problems: String::new(),
            notes: written.notes,
            tests: Vec::new(),
            output: String::new(),
        };
        let run = Arc::new(Run {
            dir: dir.clone(),
            report: watch::Sender::new(report),
            cancel: Default::default(),
        });
        run.update(|_| {});
        self.runs
            .lock()
            .expect("validations poisoned")
            .insert(id, run.clone());

        let (workspaces, jobs, task) = (workspaces.clone(), jobs.clone(), run.clone());
        tokio::spawn(async move {
            drive(&task, &workspaces, &jobs, &app_root, written.env).await;
            // Out of the parse whatever became of it: the suite is the
            // run's alone, and the run is over.
            workspaces.remove_overlay(&app_root, task.dir.clone()).await;
        });
        Ok(run)
    }

    /// The run `id` of the app at `app_root`: one the daemon has, or the
    /// report of one it ran before, read from its overlay.
    pub fn get(&self, app_root: &Path, id: &str) -> Option<Result<Arc<Run>, Report>> {
        if let Some(run) = self.of_app(app_root, id) {
            return Some(Ok(run));
        }
        let report = read_report(&run_dir(app_root, id)?)?;
        Some(Err(report))
    }

    /// Stops the run `id` of the app at `app_root`, if it is under way.
    pub fn cancel(&self, app_root: &Path, id: &str) -> bool {
        match self.of_app(app_root, id) {
            Some(run) if !run.report().state.is_done() => {
                run.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// The run `id` the daemon has, if it is the app at `app_root`'s: one
    /// whose overlay is in that app's directory. Ids are only unique to an
    /// app, as its directory of runs is.
    fn of_app(&self, app_root: &Path, id: &str) -> Option<Arc<Run>> {
        let dir = run_dir(app_root, id)?;
        self.runs
            .lock()
            .expect("validations poisoned")
            .get(id)
            .filter(|run| run.dir == dir)
            .cloned()
    }

    /// Removes the overlays older than [`KEEP`] and those past the
    /// [`KEEP_RUNS`] newest, but those of runs under way; and forgets the
    /// runs whose overlay is gone.
    fn prune(&self, root: &Path) {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        let mut dirs: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
            .map(|entry| {
                let made = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                (made, entry.path())
            })
            .collect();
        dirs.sort_by_key(|(made, _)| std::cmp::Reverse(*made));
        let mut runs = self.runs.lock().expect("validations poisoned");
        let now = SystemTime::now();
        for (i, (made, dir)) in dirs.iter().enumerate() {
            let old = now.duration_since(*made).unwrap_or_default() > KEEP;
            if !old && i < KEEP_RUNS {
                continue;
            }
            let id = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if runs
                .get(id)
                .is_some_and(|run| !run.report().state.is_done())
            {
                continue;
            }
            let _ = std::fs::remove_dir_all(dir);
            runs.remove(id);
        }
    }
}

/// The directory of an app's runs.
fn runs_dir(app_root: &Path) -> PathBuf {
    app_root.join(encore_parser::discover::ENCORE_DIR).join(DIR)
}

/// The overlay of run `id` of the app at `app_root`; `None` for an id that
/// names no directory of its own.
pub(crate) fn run_dir(app_root: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(runs_dir(&WorkspaceId::resolve(app_root).app_root).join(id))
}

fn read_report(dir: &Path) -> Option<Report> {
    serde_json::from_slice(&std::fs::read(dir.join(REPORT_FILE)).ok()?).ok()
}

/// The recording of the test `test_id` of run `id`, as it was written:
/// `recording.json`'s path.
pub(crate) fn recording_data(app_root: &Path, id: &str, test_id: &str) -> Option<PathBuf> {
    let dir = run_dir(app_root, id)?;
    let report = read_report(&dir)?;
    let test = report.tests.iter().find(|t| t.test_id == test_id)?;
    let path = Path::new(&test.recording.as_ref()?.dir).join("recording.json");
    // Only what is in the run's own directory.
    path.starts_with(&dir).then_some(path)
}

/// A new run's id: eight lowercase letters and digits, a letter first, as
/// a suite's name must start with one.
fn new_id() -> String {
    let uuid = uuid::Uuid::new_v4().simple().to_string();
    let mut id = String::from("v");
    id.push_str(&uuid[..7]);
    id
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Runs `run`'s suite and fills in its report.
async fn drive(
    run: &Arc<Run>,
    workspaces: &Arc<Registry>,
    jobs: &Arc<JobRegistry>,
    app_root: &Path,
    env: Vec<(String, String)>,
) {
    let suite = run.report().suite;
    let failed = |state: State, why: String| {
        run.update(|report| {
            report.state = state;
            report.problems = why;
            report.ended_unix_ms = Some(now_ms());
        })
    };

    // Into the parse: the suite gets its clients, and its problems are
    // found.
    let revision = match workspaces.add_overlay(app_root, run.dir.clone()).await {
        Ok(revision) => revision,
        Err(status) => return failed(State::Error, status.message().to_string()),
    };
    if let Some(why) = revision.error_message() {
        return failed(
            State::Error,
            format!("cannot run validation test because the app has parse errors:\n{why}"),
        );
    }
    if let Some(problems) = revision.plain.overlays.get(&run.dir)
        && problems.error_count > 0
    {
        return failed(State::Invalid, problems.error_message());
    }
    let known = revision
        .snapshot
        .output
        .metadata
        .suites
        .iter()
        .any(|s| s.hidden && s.name == suite);
    if !known {
        return failed(
            State::Error,
            "validation test suite was not found after parsing the app".to_string(),
        );
    }
    if run.cancel.is_cancelled() {
        return failed(State::Cancelled, String::new());
    }

    // The test session's tests, held while the run lasts: what its tests
    // are said to have done is kept with them (see `system::Tests`).
    let tests = match workspaces.open_test_session(app_root).await {
        Ok((session, _)) => workspaces.test_runs().tests_of(&session.session),
        Err(status) => return failed(State::Error, status.message().to_string()),
    };

    // Every test's browser is recorded: playing it back is half of what a
    // run is for.
    let mut env = env;
    env.push(("ENCORE_TEST_RECORD".to_string(), "all".to_string()));
    let started = SystemTime::now();
    let job = match jobs
        .start_test(
            app_root,
            TestSpec {
                services: suite.clone(),
                args: Vec::new(),
                environ: Vec::new(),
                env,
            },
        )
        .await
    {
        Ok(job) => job,
        Err(status) => return failed(State::Error, status.message().to_string()),
    };
    run.update(|report| {
        report.state = State::Running;
        report.job = job.id.clone();
    });

    // Until the job ends, or the run is stopped.
    let finished = loop {
        tokio::select! {
            _ = run.cancel.cancelled() => {
                jobs.cancel(&job.id);
            }
            done = jobs.wait(&job.id, Duration::from_secs(5)) => match done {
                Some(done) if done.state != "running" => break Some(done),
                Some(_) => {}
                None => break None,
            }
        }
    };
    let output = jobs
        .output(&job.id, None)
        .await
        .map(|(text, _)| tail(&super::workspace::plain(&text), MAX_OUTPUT))
        .unwrap_or_default();
    run.update(|report| report.output = output.clone());

    let mut tests = settled_tests(workspaces, app_root, &tests, &run.dir, &suite, started).await;
    if run.report().lang == ServiceLang::Go.as_str() {
        go_outcomes(&mut tests, &output);
    }
    let cancelled = run.cancel.is_cancelled();
    run.update(|report| {
        report.tests = tests;
        report.exit_code = finished.as_ref().and_then(|job| job.exit_code);
        report.ended_unix_ms = Some(now_ms());
        report.state = match (&finished, cancelled) {
            (_, true) => State::Cancelled,
            (Some(job), _) if job.exit_code == Some(0) => State::Passed,
            (Some(_), _) => State::Failed,
            (None, _) => State::Error,
        };
        // A runner that ran nothing passes: say so, as it is not what was
        // meant.
        if report.tests.is_empty() {
            match report.state {
                State::Passed => report.notes.push(
                    "no tests ran: the test runner found no tests in the file, or none reported \
                     starting (see output)"
                        .to_string(),
                ),
                State::Failed => report.notes.push(
                    "no tests ran: see output for details (for example, a build or syntax error)"
                        .to_string(),
                ),
                _ => {}
            }
        }
    });
}

/// The tests of `suite` that began since `since`, with their recordings,
/// once the last of them has ended: each process tells the session of its
/// tests' ends (`tests`), and its recording is written as the test ends.
/// The test session's telemetry adds how long each took, and whether one
/// whose runner did not say how it ended failed.
async fn settled_tests(
    workspaces: &Arc<Registry>,
    app_root: &Path,
    tests: &super::test::system::Tests,
    dir: &Path,
    suite: &str,
    since: SystemTime,
) -> Vec<TestResult> {
    // A moment before: the session is told of a test as it begins, a little
    // after the test's runner started it.
    let since = since.checked_sub(Duration::from_secs(1)).unwrap_or(since);
    let deadline = tokio::time::Instant::now() + SETTLE;
    let mut last = None;
    let mut quiet_since = tokio::time::Instant::now();
    let finished = loop {
        let finished = tests.finished_since(suite, since);
        let now = (finished.len(), tests.under_way_of(suite));
        if last != Some(now) {
            last = Some(now);
            quiet_since = tokio::time::Instant::now();
        }
        let at = tokio::time::Instant::now();
        if at >= deadline || (now.1 == 0 && at - quiet_since >= QUIET) {
            break finished;
        }
        tokio::time::sleep(POLL).await;
    };

    let spans = match workspaces.test_session(app_root) {
        Some(session) => {
            let (store, suite) = (session.store().clone(), suite.to_string());
            tokio::task::spawn_blocking(move || tests_of(&store, &suite, since))
                .await
                .unwrap_or_default()
        }
        None => Vec::new(),
    };
    let recordings = recorded(&dir.join(super::test::browser::HIDDEN_ARTIFACTS));
    let millis = |time: SystemTime| {
        time.duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or_default()
    };
    let mut results: Vec<TestResult> = finished
        .into_iter()
        .map(|test| {
            use super::pb::test_end::Outcome;
            let span = spans.iter().find(|s| s.test_id == test.id);
            let outcome = match test.outcome {
                Outcome::Passed => "passed",
                Outcome::Failed => "failed",
                Outcome::Skipped => "skipped",
                // Not said: its span says, whose status is an error when
                // the test failed.
                Outcome::Unspecified => span.map_or("unknown", |span| span.outcome.as_str()),
            };
            let prefix = test.id.get(..8).unwrap_or(&test.id).to_string();
            let recording = recordings
                .iter()
                .find(|dir| {
                    dir.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(&format!("-{prefix}")))
                })
                .and_then(|dir| recording_of(dir));
            TestResult {
                name: test.name,
                outcome: outcome.to_string(),
                started_unix_ms: span.map_or(millis(test.began), |s| s.started_unix_ms),
                duration_ms: span.map_or_else(
                    || millis(test.ended) - millis(test.began),
                    |s| s.duration_ms,
                ),
                trace_id: match test.trace_id.is_empty() {
                    true => span.map(|s| s.trace_id.clone()).unwrap_or_default(),
                    false => test.trace_id,
                },
                test_id: test.id,
                recording,
            }
        })
        .collect();
    results.sort_by(|a, b| a.started_unix_ms.total_cmp(&b.started_unix_ms));
    results
}

/// The outcomes of the Go tests that did not say how they ended, from what
/// `go test` wrote. A Go test process exits the moment its last test ends,
/// so what it says of that test may never be sent; but `go test` names each
/// test that fails (`--- FAIL: <name>`), `-v` or not, and each that is
/// skipped with `-v` only. A test that began and ended without being named
/// failing passed.
fn go_outcomes(tests: &mut [TestResult], output: &str) {
    for test in tests.iter_mut().filter(|t| t.outcome == "unknown") {
        let named = |status: &str| {
            output.lines().any(|line| {
                line.trim_start()
                    .strip_prefix(&format!("--- {status}: {} (", test.name))
                    .is_some()
            })
        };
        test.outcome = if named("FAIL") {
            "failed"
        } else if named("SKIP") {
            "skipped"
        } else {
            "passed"
        }
        .to_string();
    }
}

/// The directories of the recordings written whole in `artifacts`.
fn recorded(artifacts: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(artifacts) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        // The timeline is written after the data.
        .filter(|dir| dir.join("timeline.json").is_file())
        .collect()
}

/// What the recording in `dir` holds, from its timeline.
fn recording_of(dir: &Path) -> Option<Recording> {
    let timeline: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("timeline.json")).ok()?).ok()?;
    let mut rows: BTreeMap<String, u32> = BTreeMap::new();
    let mut problems = Vec::new();
    let mut pages = Vec::new();
    for row in timeline["timeline"].as_array().into_iter().flatten() {
        let kind = row["kind"].as_str().unwrap_or_default();
        *rows.entry(kind.to_string()).or_default() += 1;
        if row["service"] == "browser" {
            let error = row["error"].as_str().unwrap_or_default();
            if kind == "problem" {
                let name = row["name"].as_str().unwrap_or_default();
                problems.push(format!("{name}: {error}"));
            }
            if kind == "action"
                && row["name"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("navigate"))
            {
                // Its URL, where the action says it.
                if let Some(url) = row["attributes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|kv| kv[0] == "url.full")
                    .and_then(|kv| kv[1].as_str())
                    && !pages.iter().any(|p: &String| p == url)
                {
                    pages.push(url.to_string());
                }
            }
        }
    }
    let screenshots = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".png"))
                .count() as u32
        })
        .unwrap_or_default();
    let bytes = std::fs::metadata(dir.join("recording.json"))
        .map(|m| m.len())
        .unwrap_or_default();
    Some(Recording {
        dir: dir.to_string_lossy().into_owned(),
        pages,
        rows,
        problems,
        screenshots,
        bytes,
    })
}

/// The tests of `suite` that began since `since`, from the test session's
/// telemetry: each test's own span, the root of a trace of its own, carries
/// the suite's name, its own and its id, and fails when the test does.
fn tests_of(store: &super::trace::TraceStore, suite: &str, since: SystemTime) -> Vec<TestResult> {
    use super::trace::{TraceFilter, TraceQuery};
    use encore_telemetry::semconv::attr::{ENCORE_TEST_ID, ENCORE_TEST_NAME, ENCORE_TEST_SUITE};

    let since_nanos = since
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    let Ok(page) = store.list_traces(&TraceQuery {
        limit: 500,
        workspace: None,
        filter: TraceFilter {
            attributes: vec![(ENCORE_TEST_SUITE.to_string(), suite.to_string())],
            since_unix_nanos: Some(since_nanos),
            ..Default::default()
        },
        before: None,
    }) else {
        return Vec::new();
    };
    let mut tests = Vec::new();
    // Oldest first.
    for row in page.traces.iter().rev() {
        let Ok(Some(trace)) = store.get_trace(&row.trace_id) else {
            continue;
        };
        let spans = trace
            .resource_spans
            .iter()
            .flat_map(|r| &r.scope_spans)
            .flat_map(|s| &s.spans);
        for span in spans {
            let attr = |key: &str| {
                span.attributes
                    .iter()
                    .find(|kv| kv.key == key)
                    .and_then(|kv| kv.value.as_ref())
                    .and_then(|v| match &v.value {
                        Some(
                            encore_telemetry::otlp::common::v1::any_value::Value::StringValue(s),
                        ) => Some(s.clone()),
                        _ => None,
                    })
            };
            if attr(ENCORE_TEST_SUITE).as_deref() != Some(suite) {
                continue;
            }
            let Some(test_id) = attr(ENCORE_TEST_ID) else {
                continue;
            };
            let failed = span.status.as_ref().is_some_and(|status| status.code == 2);
            tests.push(TestResult {
                name: attr(ENCORE_TEST_NAME).unwrap_or_else(|| span.name.clone()),
                test_id,
                outcome: if failed { "failed" } else { "passed" }.to_string(),
                started_unix_ms: span.start_time_unix_nano as f64 / 1e6,
                duration_ms: span
                    .end_time_unix_nano
                    .saturating_sub(span.start_time_unix_nano) as f64
                    / 1e6,
                trace_id: row.trace_id.to_string(),
                recording: None,
            });
        }
    }
    tests.sort_by(|a, b| a.started_unix_ms.total_cmp(&b.started_unix_ms));
    tests
}

/// The end of `text`, at most `max` bytes of it, from a line's start.
fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let start = text[start..].find('\n').map_or(start, |i| start + i + 1);
    text[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_is_a_name_s_tail_and_a_directory_s_name() {
        let id = new_id();
        assert_eq!(id.len(), 8);
        assert!(id.starts_with('v'));
        assert!(id.chars().all(|c| c.is_ascii_alphanumeric()));
        assert!(run_dir(Path::new("/app"), &id).is_some());
        assert!(run_dir(Path::new("/app"), "../x").is_none());
        assert!(run_dir(Path::new("/app"), "").is_none());
    }

    #[test]
    fn a_go_test_that_did_not_say_how_it_ended_is_read_from_the_output() {
        let test = |name: &str, outcome: &str| TestResult {
            name: name.to_string(),
            test_id: String::new(),
            outcome: outcome.to_string(),
            started_unix_ms: 0.0,
            duration_ms: 0.0,
            trace_id: String::new(),
            recording: None,
        };
        let mut tests = vec![
            test("TestA", "unknown"),
            test("TestB", "unknown"),
            test("TestC", "passed"),
            test("TestAB", "unknown"),
        ];
        let output =
            "--- FAIL: TestB (0.24s)\n    x_test.go:3: no\n    --- FAIL: TestC/sub (0.00s)\nFAIL\n";
        go_outcomes(&mut tests, output);
        let got: Vec<&str> = tests.iter().map(|t| t.outcome.as_str()).collect();
        assert_eq!(got, ["passed", "failed", "passed", "passed"]);
    }

    #[tokio::test]
    async fn a_run_is_found_and_stopped_only_as_its_own_app_s() {
        let dir = tempfile::tempdir().unwrap();
        let (shop, other) = (dir.path().join("shop"), dir.path().join("other"));
        for app in [&shop, &other] {
            std::fs::create_dir_all(app).unwrap();
        }
        let id = "vabc1234";
        let run_of_shop = run_dir(&shop, id).unwrap();
        std::fs::create_dir_all(&run_of_shop).unwrap();
        let report = Report {
            id: id.to_string(),
            app: shop.to_string_lossy().into_owned(),
            lang: "go".to_string(),
            suite: format!("validation-{id}"),
            file: String::new(),
            state: State::Running,
            started_unix_ms: 0,
            ended_unix_ms: None,
            job: String::new(),
            exit_code: None,
            problems: String::new(),
            notes: Vec::new(),
            tests: Vec::new(),
            output: String::new(),
        };
        let validations = Validations::default();
        validations.runs.lock().unwrap().insert(
            id.to_string(),
            Arc::new(Run {
                dir: run_of_shop,
                report: watch::Sender::new(report),
                cancel: Default::default(),
            }),
        );
        // Another app's: neither found nor stopped.
        assert!(validations.get(&other, id).is_none());
        assert!(!validations.cancel(&other, id));
        assert!(matches!(validations.get(&shop, id), Some(Ok(_))));
        assert!(validations.cancel(&shop, id));
    }

    #[test]
    fn the_output_kept_is_its_end_from_a_line_s_start() {
        assert_eq!(tail("one\ntwo\nthree\n", 100), "one\ntwo\nthree\n");
        assert_eq!(tail("one\ntwo\nthree\n", 8), "three\n");
    }
}
