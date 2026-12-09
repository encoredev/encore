//! A run's logs: its processes' output, read back as log records.
//!
//! The run's process manager writes each unit's output to a
//! [process log file](encore_procmgr::process_logs) in a directory of the
//! run's own, `<cache>/encore/runs/<daemon pid>.<random>/run.<random>`,
//! removed when the run ends. A daemon holds a lock on its directory's
//! `.lock` while it runs; when it starts ([`sweep_stale`]), it removes the
//! directories whose lock it can take. A [`LogCollector`] reads the files,
//! printing nothing, into the run's output: an Encore record becomes a
//! [`RunLog`], its stack trace [`RunOutput`] lines after it; any other line a
//! [`RunOutput`] as printed, on the stream it was printed on. The workspace's
//! hub stores the run's output in the telemetry store (see
//! [`crate::daemon::workspace`]), where a record in a trace is read back with
//! it. What each unit printed last is kept in [`Tails`], to explain a failure.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use encore_log_collector::{
    Drained, Entry, LogCollector, LogCollectorConfig, LogCollectorHandle, Sink, Syncer,
};
use encore_log_files::Stream;
use encore_procmgr::{Manager, ProcessLogs};
use encore_telemetry::log_format::{
    CODE_FILE_PATH, CODE_FUNCTION_NAME, CODE_LINE_NUMBER, EXCEPTION_MESSAGE, EXCEPTION_STACKTRACE,
    EXCEPTION_TYPE, Severity,
};
use tempfile::TempDir;

use super::proc::OutputTx;
use super::state::{classify_worker, service_label, unit_label};
use crate::daemon::pb::{RunLog, RunLogField, RunLogLevel, RunMessage, RunOutput, run_message};
use encore_telemetry::semconv::attr::ENCORE_WORKER_NAME;

/// How long a stopping run waits for its last records to be stored and
/// shown.
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a lifecycle message waits for the unit's last lines.
const SYNC_TIMEOUT: Duration = Duration::from_secs(1);

/// How often the run's files are read: within the time a finished request's
/// entry still takes stragglers (`encore_run_model`'s serializer settles one
/// for 50 ms), so a line printed after its response still lands in it.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// How many of a unit's most recent output lines are kept as the evidence for
/// a failure.
const TAIL_LINES: usize = 200;

/// The directory of every run's process log files, one directory per daemon
/// process.
fn runs_dir() -> PathBuf {
    encore_lib::paths::cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("encore"))
        .join("runs")
}

/// Lock file name: in the runs directory, held while a daemon creates its
/// directory or sweeps; in a daemon's directory, held for its lifetime.
const LOCK: &str = ".lock";

/// This daemon's directory of run directories, `<runs>/<pid>.<random>`.
struct DaemonDir {
    path: PathBuf,
    /// Its [`LOCK`], held until the process exits.
    _lock: File,
}

impl DaemonDir {
    /// Creates a directory in `root` and locks it, then removes the
    /// directories of daemons no longer running: those whose lock can be
    /// taken, and those without one. Both happen under `root`'s lock, so a
    /// directory is never seen before its lock exists.
    fn create(root: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(root)?;
        let guard = open_lock(&root.join(LOCK))?;
        guard.lock()?;
        let path = tempfile::Builder::new()
            .prefix(&format!("{}.", std::process::id()))
            .tempdir_in(root)?
            .keep();
        let lock = open_lock(&path.join(LOCK))?;
        lock.try_lock().map_err(io::Error::from)?;
        sweep(root, &path);
        Ok(DaemonDir { path, _lock: lock })
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

/// Removes the daemon directories in `root` other than `own` whose lock is
/// free or missing.
fn sweep(root: &Path, own: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == own || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let stale = match File::options().write(true).open(path.join(LOCK)) {
            Ok(lock) => match lock.try_lock() {
                Ok(()) => true,
                Err(std::fs::TryLockError::WouldBlock) => false,
                Err(std::fs::TryLockError::Error(err)) => {
                    tracing::warn!(path = %path.display(), %err, "lock run logs");
                    false
                }
            },
            Err(err) => err.kind() == io::ErrorKind::NotFound,
        };
        if stale && let Err(err) = std::fs::remove_dir_all(&path) {
            tracing::warn!(path = %path.display(), %err, "remove stale run logs");
        }
    }
}

static DAEMON_DIR: OnceLock<Result<DaemonDir, String>> = OnceLock::new();

/// This daemon's directory, created (and stale ones swept) on first use.
fn daemon_dir() -> io::Result<&'static Path> {
    DAEMON_DIR
        .get_or_init(|| DaemonDir::create(&runs_dir()).map_err(|err| err.to_string()))
        .as_ref()
        .map(|dir| dir.path.as_path())
        .map_err(|err| io::Error::other(err.clone()))
}

/// Creates this daemon's directory, removing those of daemons no longer
/// running.
pub(crate) fn sweep_stale() {
    if let Err(err) = daemon_dir() {
        tracing::warn!(%err, "create the run logs directory");
    }
}

/// A run's process log directory and the collector reading it.
pub(super) struct RunLogs {
    collector: LogCollectorHandle,
    /// Removed on drop.
    dir: TempDir,
}

impl RunLogs {
    /// Creates the run's directory and starts collecting it into `out`,
    /// keeping what each unit printed last in `tails`.
    pub(super) fn start(out: OutputTx, tails: Tails) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("run.")
            .tempdir_in(daemon_dir()?)?;
        let mut config = LogCollectorConfig::new(dir.path());
        config.poll_interval = POLL_INTERVAL;
        // Clients see a record within a poll of its line.
        config.flush_interval = config.poll_interval;
        let sinks: Vec<Box<dyn Sink>> = vec![Box::new(OutputSink { out, tails })];
        let (collector, _) = LogCollector::spawn(config, sinks);
        Ok(RunLogs { collector, dir })
    }

    pub(super) fn sync(&self) -> LogSync {
        LogSync(Some(self.collector.syncer()))
    }

    /// Where the process manager writes the files.
    pub(super) fn process_logs(&self) -> ProcessLogs {
        ProcessLogs::new(self.dir.path())
    }

    /// Once `manager`'s processes have stopped, waits for their output to be
    /// written to the files, then reads them to their end and waits for the
    /// sinks, sharing [`DRAIN_TIMEOUT`]
    /// ([`LogCollectorHandle::drain`]), then removes the directory. Returns
    /// what the run's logs lost, each logged.
    pub(super) async fn drain(self, manager: &Manager) -> Vec<String> {
        let drained = self
            .collector
            .drain(DRAIN_TIMEOUT, |share| async move {
                let _ = manager.drain_logs(share).await;
                manager.status().await.map_or(0, |s| s.dropped_log_lines)
            })
            .await;
        report(&drained)
    }

    /// Reads the files to their end and waits for the sinks, within
    /// `deadline`, then removes the directory. Returns what the run's logs
    /// lost, each logged.
    #[cfg(test)]
    pub(super) async fn shutdown(self, deadline: Duration) -> Vec<String> {
        let stats = self.collector.shutdown(deadline).await;
        report(&Drained {
            stats,
            process_lines: 0,
        })
    }
}

/// Logs what `drained` lost, and returns it.
fn report(drained: &Drained) -> Vec<String> {
    let losses = drained.losses();
    for loss in &losses {
        tracing::warn!("run logs: {loss}");
    }
    losses
}

/// Orders a message after the lines the run's processes printed so far.
#[derive(Clone, Default)]
pub(super) struct LogSync(Option<Syncer>);

impl LogSync {
    /// Wait, up to [`SYNC_TIMEOUT`], until what the files hold now is in the
    /// run's output. A line a process printed just before it exited may still
    /// be on its way to the file.
    pub(super) async fn wait(&self) {
        if let Some(syncer) = &self.0 {
            let _ = tokio::time::timeout(SYNC_TIMEOUT, syncer.sync()).await;
        }
    }
}

/// What each unit printed last, oldest first, up to [`TAIL_LINES`]: a
/// failure's evidence. Shared by the log collector's output sink and the
/// build output in the run's event stream.
#[derive(Clone, Default)]
pub(super) struct Tails(Arc<Mutex<HashMap<String, VecDeque<String>>>>);

impl Tails {
    /// Keeps `line` as `unit`'s latest.
    pub(super) fn push(&self, unit: &str, line: String) {
        let mut tails = self.0.lock().unwrap();
        let tail = tails.entry(unit.to_string()).or_default();
        if tail.len() == TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(line);
    }

    /// Forgets what `unit` printed: it starts afresh.
    pub(super) fn clear(&self, unit: &str) {
        self.0.lock().unwrap().remove(unit);
    }

    /// What `unit` printed last.
    pub(super) fn get(&self, unit: &str) -> Option<VecDeque<String>> {
        self.0.lock().unwrap().get(unit).cloned()
    }
}

/// Sends records to the run's output stream, keeping each unit's last lines.
struct OutputSink {
    out: OutputTx,
    tails: Tails,
}

#[async_trait]
impl Sink for OutputSink {
    fn name(&self) -> &str {
        "run-output"
    }

    async fn write(&mut self, entries: &[Entry]) -> u64 {
        for entry in entries {
            let unit = entry.record.service.as_deref().unwrap_or_default();
            for msg in messages(entry) {
                if let Some(line) = tail_line(&msg) {
                    self.tails.push(unit, line);
                }
                if self.out.send(Ok(msg)).await.is_err() {
                    // The client hung up.
                    return 0;
                }
            }
        }
        0
    }
}

/// What a message adds to its unit's tail: a log's message, an output's line.
fn tail_line(msg: &RunMessage) -> Option<String> {
    match msg.msg.as_ref()? {
        run_message::Msg::Log(log) => Some(log.message.clone()),
        run_message::Msg::Output(out) => {
            let bytes = if out.stderr.is_empty() {
                &out.stdout
            } else {
                &out.stderr
            };
            let line = String::from_utf8_lossy(bytes);
            Some(line.strip_suffix('\n').unwrap_or(&line).to_string())
        }
        _ => None,
    }
}

/// `entry` as run output, stamped with the record's time: a record from a
/// JSON line as a [`RunLog`] with its attributes as fields (the exception's
/// type and message as `error` first, its caller's `file:line`, else
/// function, as `caller` last), then its stack trace as indented stderr
/// lines; any other line as printed.
fn messages(entry: &Entry) -> Vec<RunMessage> {
    let r = &entry.record;
    let unit = r.service.as_deref().unwrap_or_default();
    let ts_unix_ms = r
        .time
        .unwrap_or(entry.observed)
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    if let Some(line) = &entry.raw {
        return vec![output(
            unit,
            line.to_string(),
            entry.stream == Stream::Stderr,
            ts_unix_ms,
        )];
    }

    let text = |key: &str| {
        r.attrs.get(key).map(|v| match v {
            serde_json::Value::String(s) => s.clone(),
            v => v.to_string(),
        })
    };
    let error = match (text(EXCEPTION_TYPE), text(EXCEPTION_MESSAGE)) {
        (Some(ty), Some(message)) => Some(format!("{ty}: {message}")),
        (ty, message) => ty.or(message),
    };
    let mut caller = text(CODE_FILE_PATH);
    if let (Some(file), Some(line)) = (&mut caller, text(CODE_LINE_NUMBER)) {
        *file = format!("{file}:{line}");
    }
    let caller = caller.or_else(|| text(CODE_FUNCTION_NAME));
    let mut fields: Vec<RunLogField> = error
        .map(|value| RunLogField {
            key: "error".into(),
            value,
        })
        .into_iter()
        .collect();
    fields.extend(
        r.attrs
            .keys()
            .filter(|k| !k.starts_with("exception.") && !k.starts_with("code."))
            .map(|key| RunLogField {
                key: key.clone(),
                value: text(key).unwrap_or_default(),
            }),
    );
    fields.extend(caller.map(|value| RunLogField {
        key: "caller".into(),
        value,
    }));
    // A Worker's record is its service's, naming the Worker, as a deployed
    // one's is.
    if let Some((_, worker)) = classify_worker(unit)
        && !r.attrs.contains_key(ENCORE_WORKER_NAME)
    {
        fields.push(RunLogField {
            key: ENCORE_WORKER_NAME.into(),
            value: worker,
        });
    }
    let stack = text(EXCEPTION_STACKTRACE);
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let log = RunLog {
        service: service_label(unit),
        level: level(r.severity) as i32,
        message: r.body.clone().unwrap_or_default(),
        fields,
        ts: r.time.map(hms).unwrap_or_default(),
        trace_id: r
            .trace
            .as_ref()
            .map(|t| hex(&t.trace_id))
            .unwrap_or_default(),
        span_id: r
            .trace
            .as_ref()
            .map(|t| hex(&t.span_id))
            .unwrap_or_default(),
        logger: r.scope.clone().unwrap_or_default(),
    };
    let mut out = vec![RunMessage {
        msg: Some(run_message::Msg::Log(log)),
        ts_unix_ms,
    }];
    if let Some(stack) = stack {
        out.extend(
            stack
                .lines()
                .map(|frame| output(unit, format!("    {frame}"), true, ts_unix_ms)),
        );
    }
    out
}

/// A line `unit` printed, as raw output of the unit's service or frontend.
fn output(unit: &str, line: String, is_stderr: bool, ts_unix_ms: u64) -> RunMessage {
    let bytes = format!("{line}\n").into_bytes();
    let (stdout, stderr) = if is_stderr {
        (Vec::new(), bytes)
    } else {
        (bytes, Vec::new())
    };
    RunMessage {
        msg: Some(run_message::Msg::Output(RunOutput {
            stdout,
            stderr,
            unit: unit_label(unit).to_string(),
            build: false,
            notice: false,
        })),
        ts_unix_ms,
    }
}

fn level(severity: Option<Severity>) -> RunLogLevel {
    match severity {
        Some(Severity::Trace) => RunLogLevel::Trace,
        Some(Severity::Debug) => RunLogLevel::Debug,
        Some(Severity::Info) | None => RunLogLevel::Info,
        Some(Severity::Warn) => RunLogLevel::Warn,
        Some(Severity::Error | Severity::Fatal) => RunLogLevel::Error,
    }
}

/// `HH:MM:SS`, UTC.
fn hms(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time)
        .format("%H:%M:%S")
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use encore_telemetry::log_format::{
        CODE_FILE_PATH, CODE_FUNCTION_NAME, CODE_LINE_NUMBER, EXCEPTION_TYPE, Encoder, Record,
        TraceContext,
    };
    use serde_json::json;

    use super::*;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn msg(m: &RunMessage) -> &run_message::Msg {
        m.msg.as_ref().unwrap()
    }

    fn line(unit: &str, stream: Stream, content: &[u8]) -> Entry {
        Entry::from_line(unit, stream, at(3_723), content)
    }

    #[test]
    fn an_encore_record_is_a_log_with_its_stack_after() {
        let record = Record {
            time: Some(at(3_723)),
            severity: Some(Severity::Fatal),
            body: Some("boom".into()),
            scope: Some("users".into()),
            trace: Some(TraceContext {
                trace_id: [1; 16],
                span_id: [2; 8],
                sampled: None,
            }),
            attrs: BTreeMap::from([
                ("n".into(), json!(3)),
                (EXCEPTION_TYPE.into(), json!("*errors.errorString")),
                (EXCEPTION_MESSAGE.into(), json!("bad")),
                (EXCEPTION_STACKTRACE.into(), json!("main.run\nmain.go:42")),
                (CODE_FUNCTION_NAME.into(), json!("main.run")),
                (CODE_FILE_PATH.into(), json!("main.go")),
                (CODE_LINE_NUMBER.into(), json!(40)),
            ]),
            ..Default::default()
        };
        let encoded = Encoder::Json.encode(&record).unwrap();
        let msgs = messages(&line("frontend:web#2", Stream::Stderr, &encoded));
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].ts_unix_ms, 3_723_000);
        let run_message::Msg::Log(log) = msg(&msgs[0]) else {
            panic!("{:?}", msgs[0]);
        };
        assert_eq!(log.service, "web");
        assert_eq!(log.level, RunLogLevel::Error as i32);
        assert_eq!(log.message, "boom");
        assert_eq!(log.ts, "01:02:03");
        assert_eq!(log.trace_id, "01".repeat(16));
        assert_eq!(log.span_id, "02".repeat(8));
        assert_eq!(log.logger, "users");
        let fields: Vec<(&str, &str)> = log
            .fields
            .iter()
            .map(|f| (f.key.as_str(), f.value.as_str()))
            .collect();
        assert_eq!(
            fields,
            [
                ("error", "*errors.errorString: bad"),
                ("n", "3"),
                ("caller", "main.go:40")
            ]
        );
        let run_message::Msg::Output(frame) = msg(&msgs[1]) else {
            panic!("{:?}", msgs[1]);
        };
        assert_eq!(frame.stderr, b"    main.run\n");
        assert_eq!(frame.unit, "frontend:web");
    }

    #[test]
    fn a_daemon_sweeps_the_dirs_whose_lock_is_free() {
        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let path = root.path().join(name);
            std::fs::create_dir(&path).unwrap();
            path
        };
        // Named for a running process (pid 1), but unlocked.
        let reused = dir("1");
        let unlocked = dir("2.a");
        open_lock(&unlocked.join(LOCK)).unwrap();
        let live = dir("3.b");
        let held = open_lock(&live.join(LOCK)).unwrap();
        held.try_lock().unwrap();

        let first = DaemonDir::create(root.path()).unwrap();
        assert!(!reused.exists());
        assert!(!unlocked.exists());
        assert!(live.exists());
        assert!(first.path.join(LOCK).exists());

        let second = DaemonDir::create(root.path()).unwrap();
        assert!(first.path.exists());
        let gone = [first.path.join(LOCK), second.path.join(LOCK)];
        drop(first);
        drop(second);
        // A lock lives on a moment in a process another test is spawning,
        // which starts with a copy of this one's descriptors; a daemon that
        // exited is long gone, children and all. Taken and let go of
        // again, unlocked rather than closed: a copy of this descriptor
        // would hold it as well.
        for lock in &gone {
            let file = open_lock(lock).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while file.try_lock().is_err() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            file.unlock().unwrap();
        }
        let third = DaemonDir::create(root.path()).unwrap();
        let mut left: Vec<PathBuf> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_dir())
            .collect();
        left.sort();
        let mut want = vec![live, third.path.clone()];
        want.sort();
        assert_eq!(left, want);
    }

    #[test]
    fn a_raw_line_is_output_on_its_stream() {
        let msgs = messages(&line("users", Stream::Stdout, b"panic: boom"));
        assert_eq!(msgs.len(), 1);
        let run_message::Msg::Output(out) = msg(&msgs[0]) else {
            panic!("{:?}", msgs[0]);
        };
        assert_eq!(out.stdout, b"panic: boom\n");
        assert!(out.stderr.is_empty());
        assert_eq!(out.unit, "users");
    }

    #[test]
    fn any_json_line_is_a_log() {
        let msgs = messages(&line(
            "users",
            Stream::Stderr,
            br#"{"msg":"hi",  "level":"warn"}"#,
        ));
        let [m] = &msgs[..] else { panic!("{msgs:?}") };
        let run_message::Msg::Log(log) = msg(m) else {
            panic!("{m:?}");
        };
        assert_eq!(log.level, RunLogLevel::Warn as i32);
        assert_eq!(log.message, "");
        assert_eq!(
            log.fields,
            [RunLogField {
                key: "msg".into(),
                value: "hi".into()
            }]
        );
    }

    #[test]
    fn tails_keep_each_units_last_lines() {
        let tails = Tails::default();
        for n in 0..TAIL_LINES + 2 {
            tails.push("users", n.to_string());
        }
        tails.push("orders", "hi".into());
        let users = tails.get("users").unwrap();
        assert_eq!(users.len(), TAIL_LINES);
        assert_eq!(users.front().unwrap(), "2");
        tails.clear("users");
        assert!(tails.get("users").is_none());
        assert_eq!(tails.get("orders").unwrap(), ["hi"]);
    }

    /// What `rx` holds now.
    fn received(
        rx: &mut tokio::sync::mpsc::Receiver<Result<RunMessage, tonic::Status>>,
    ) -> Vec<run_message::Msg> {
        let mut shown = Vec::new();
        while let Ok(Ok(m)) = rx.try_recv() {
            shown.push(m.msg.unwrap());
        }
        shown
    }

    #[tokio::test]
    async fn a_record_is_shown_within_a_poll_or_two() {
        use encore_log_files as log_files;

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let tails = Tails::default();
        let logs = RunLogs::start(tx, tails.clone()).unwrap();
        let mut file = Vec::new();
        log_files::format_line(&mut file, at(1), Stream::Stdout, false, b"hi");
        std::fs::write(logs.dir.path().join(log_files::file_name("users")), file).unwrap();
        let shown = tokio::time::timeout(Duration::from_millis(700), rx.recv())
            .await
            .expect("not shown")
            .unwrap()
            .unwrap();
        assert!(matches!(shown.msg, Some(run_message::Msg::Output(_))));
        assert_eq!(tails.get("users").unwrap(), ["hi"]);
        logs.shutdown(Duration::from_secs(5)).await;
    }

    /// A line printed just after a request's response reaches the run's
    /// output while the request's entry still takes stragglers.
    #[tokio::test]
    async fn a_line_is_shown_soon_after_it_is_printed() {
        use encore_log_files as log_files;

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let logs = RunLogs::start(tx, Tails::default()).unwrap();
        let path = logs.dir.path().join(log_files::file_name("users"));
        let mut file = Vec::new();
        for n in 0..5 {
            log_files::format_line(&mut file, at(n), Stream::Stdout, false, b"hi");
            std::fs::write(&path, &file).unwrap();
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .expect("not shown")
                .unwrap()
                .unwrap();
        }
        logs.shutdown(Duration::from_secs(5)).await;
    }

    /// A burst a process prints as it exits, in one write as a panic does,
    /// reaches the run's output.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_burst_at_exit_reaches_the_run_output() {
        use encore_procmgr::{CommandSpec, Unit, UnitState};

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let shown = tokio::spawn(async move {
            let mut n = 0;
            while rx.recv().await.is_some() {
                n += 1;
            }
            n
        });
        let logs = RunLogs::start(tx, Tails::default()).unwrap();
        let unit = Unit::new(
            "users",
            CommandSpec::new("sh", ["-c", "seq 1 20000 >&2; exit 1"]),
        );
        let manager = Manager::new([(unit.name.clone(), unit)].into(), logs.process_logs());
        manager.start("users").await.unwrap();
        let start = std::time::Instant::now();
        loop {
            let status = manager.status().await.unwrap();
            if status.units.iter().any(|u| u.state == UnitState::Failed) {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "{status:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let losses = logs.drain(&manager).await;
        assert!(losses.is_empty(), "{losses:?}");
        assert_eq!(shown.await.unwrap(), 20_000);
    }

    #[tokio::test]
    async fn records_reach_the_run_output() {
        use encore_log_files as log_files;

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let logs = RunLogs::start(tx, Tails::default()).unwrap();
        let dir = logs.dir.path().to_path_buf();

        let traced = Encoder::Json
            .encode(&Record {
                body: Some("hello".into()),
                trace: Some(TraceContext {
                    trace_id: [7; 16],
                    span_id: [1; 8],
                    sampled: None,
                }),
                ..Default::default()
            })
            .unwrap();
        let mut file = Vec::new();
        log_files::format_line(
            &mut file,
            at(1),
            Stream::Stderr,
            false,
            traced.strip_suffix(b"\n").unwrap(),
        );
        log_files::format_line(&mut file, at(2), Stream::Stdout, false, b"panic: boom");
        std::fs::write(dir.join(log_files::file_name("users")), file).unwrap();

        logs.shutdown(Duration::from_secs(5)).await;
        assert!(!dir.exists());

        let shown = received(&mut rx);
        assert!(
            matches!(&shown[..], [run_message::Msg::Log(l), run_message::Msg::Output(o)]
                if l.message == "hello" && l.trace_id == "07".repeat(16)
                    && o.stdout == b"panic: boom\n"),
            "{shown:?}"
        );
    }
}
