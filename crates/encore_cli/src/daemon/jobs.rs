//! Jobs: work the daemon runs for a client and keeps track of after the client
//! has stopped waiting, including tests and release builds.
//!
//! `encore test` in a terminal replaces itself with the test runner, which
//! keeps the terminal and answers to nobody. That is right for a person and no
//! use to a client without a terminal — an agent asking over MCP for the tests
//! to be run. For that client the daemon runs `encore test` itself, as a child
//! with its output piped back, so everything `encore test` does is done the
//! same way: the commands come from each service's `test` strategy, the
//! runtime in the test process asks this daemon for its infrastructure, and
//! nothing has to be started first.
//!
//! A job's output is written to the app's telemetry store as it comes, under
//! the job's own entry (`job/<job-id>`) — so it is in the app's history beside
//! everything else, a developer with `encore run` open sees an agent's test
//! run go by, and reading it back does not depend on anything held in memory.
//! What is held in memory is each job's state, and only for the recent ones.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tonic::Status;

use super::pb::{self, RunMessage, RunOutput, run_message::Msg};
use super::trace::{LogQuery, TraceStore};
use super::workspace::{WorkspaceId, codec};

/// How many finished jobs are remembered. Their output stays in the store
/// either way; this is only how far back `job` can be asked about one by id.
const KEEP_FINISHED: usize = 20;

/// How long a job's pipes are read for after its process has ended. What
/// `encore test` wrote before it exited is read in far less; a pipe still
/// open after this is held by a process the tests left running, which the
/// job does not wait for.
const PIPE_DRAIN: Duration = Duration::from_secs(2);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

struct Entry {
    app_root: PathBuf,
    /// The checkout the job is of: what its records are tagged with.
    checkout: String,
    store: TraceStore,
    job: Mutex<pb::Job>,
    cancel: CancellationToken,
    /// Set once the job has finished.
    done: watch::Sender<bool>,
}

/// The jobs the daemon is running or has lately run.
#[derive(Default)]
pub struct JobRegistry {
    jobs: Mutex<BTreeMap<u64, Arc<Entry>>>,
    next: AtomicU64,
}

/// What to run as a test job: what `encore test` would be given.
#[derive(Debug, Default, Clone)]
pub struct TestSpec {
    /// A service-set expression selecting whose tests to run. Empty: all.
    pub services: String,
    /// A test command to run instead of each service's own, and its
    /// arguments.
    pub args: Vec<String>,
    /// The environment to run in, each entry `KEY=VALUE`. Empty: the
    /// daemon's.
    pub environ: Vec<String>,
    /// Set in that environment besides.
    pub env: Vec<(String, String)>,
}

impl JobRegistry {
    /// Starts the app's tests as a job and returns it, running.
    pub async fn start_test(&self, app_root: &Path, spec: TestSpec) -> Result<pb::Job, Status> {
        let mut argv = vec!["test".to_string()];
        if !spec.services.is_empty() {
            argv.push("--services".to_string());
            argv.push(spec.services.clone());
        }
        if !spec.args.is_empty() {
            argv.push("--".to_string());
            argv.extend(spec.args.iter().cloned());
        }
        self.start_cli(app_root, "test", argv, &spec.environ, &spec.env)
            .await
    }

    /// Run a CLI operation selected by a daemon handler as a tracked job.
    pub(crate) async fn start_cli(
        &self,
        app_root: &Path,
        kind: &'static str,
        argv: Vec<String>,
        environ: &[String],
        env: &[(String, String)],
    ) -> Result<pb::Job, Status> {
        let id = WorkspaceId::resolve(app_root);
        let store = TraceStore::open(&super::run::resources::trace_db_path_for(&id.cluster))
            .await
            .map_err(|e| Status::internal(format!("failed to open telemetry store: {e}")))?;

        let exe = std::env::current_exe()
            .map_err(|e| Status::internal(format!("failed to locate encore binary: {e}")))?;
        let title = format!("encore {}", argv.join(" "));

        let mut command = tokio::process::Command::new(exe);
        command
            .args(&argv)
            .current_dir(&id.app_root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // A group of its own, so that cancelling the job stops the test
        // runners `encore test` started and not just `encore test`.
        #[cfg(unix)]
        command.process_group(0);
        if !environ.is_empty() {
            command.env_clear();
            command.envs(environ.iter().filter_map(|entry| entry.split_once('=')));
        }
        command.envs(env.iter().map(|(key, value)| (key, value)));
        command.env(crate::agent_hint::DAEMON_JOB, "1");
        let child = command
            .spawn()
            .map_err(|e| Status::internal(format!("failed to start `{title}`: {e}")))?;

        let number = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let job = new_job(kind, title.clone());
        let name = job.id.clone();
        let entry = Arc::new(Entry {
            app_root: id.app_root.clone(),
            checkout: id.worktree.clone(),
            store,
            job: Mutex::new(job.clone()),
            cancel: CancellationToken::new(),
            done: watch::Sender::new(false),
        });
        {
            let mut jobs = self.jobs.lock().expect("jobs poisoned");
            jobs.insert(number, entry.clone());
            // Forget the oldest finished ones beyond what is kept.
            let finished: Vec<u64> = jobs
                .iter()
                .filter(|(_, e)| *e.done.borrow())
                .map(|(n, _)| *n)
                .collect();
            for old in finished.iter().rev().skip(KEEP_FINISHED) {
                jobs.remove(old);
            }
        }

        tokio::spawn(supervise(entry, name, title, child));
        Ok(job)
    }

    /// Records `job` as one of the app at `app_root`'s, its output in `store`,
    /// without running anything.
    #[cfg(test)]
    pub(crate) fn record(&self, app_root: &Path, store: TraceStore, job: pb::Job) {
        let root =
            encore_lib::paths::canonicalize(app_root).unwrap_or_else(|_| app_root.to_path_buf());
        let number = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let entry = Arc::new(Entry {
            app_root: root,
            checkout: "default".to_string(),
            store,
            job: Mutex::new(job),
            cancel: CancellationToken::new(),
            done: watch::Sender::new(false),
        });
        self.jobs
            .lock()
            .expect("jobs poisoned")
            .insert(number, entry);
    }

    fn find(&self, id: &str) -> Option<Arc<Entry>> {
        self.jobs
            .lock()
            .expect("jobs poisoned")
            .values()
            .find(|entry| entry.job.lock().expect("job poisoned").id == id)
            .cloned()
    }

    /// The job with this id, as it stands.
    pub fn get(&self, id: &str) -> Option<pb::Job> {
        Some(self.find(id)?.job.lock().expect("job poisoned").clone())
    }

    /// Whether a job of any app is yet to finish.
    pub fn running(&self) -> bool {
        self.jobs
            .lock()
            .expect("jobs poisoned")
            .values()
            .any(|entry| !*entry.done.borrow())
    }

    /// The jobs of the app at `app_root`, oldest first.
    pub fn list(&self, app_root: &Path) -> Vec<pb::Job> {
        let root =
            encore_lib::paths::canonicalize(app_root).unwrap_or_else(|_| app_root.to_path_buf());
        self.jobs
            .lock()
            .expect("jobs poisoned")
            .values()
            .filter(|entry| entry.app_root == root)
            .map(|entry| entry.job.lock().expect("job poisoned").clone())
            .collect()
    }

    /// Waits up to `timeout` for the job to finish, and returns it as it then
    /// stands — finished or not.
    pub async fn wait(&self, id: &str, timeout: Duration) -> Option<pb::Job> {
        let entry = self.find(id)?;
        let mut done = entry.done.subscribe();
        let _ = tokio::time::timeout(timeout, done.wait_for(|done| *done)).await;
        let job = entry.job.lock().expect("job poisoned").clone();
        Some(job)
    }

    /// Waits for the job to finish, and returns it as it ended. Should `stop`
    /// be cancelled first, the job is cancelled, once, and waited for to end
    /// as cancelled.
    ///
    /// A loop selecting on `stop` would find it cancelled on every turn and
    /// never yield: the job's supervisor, woken onto the same worker by the
    /// cancellation, would then never run to stop it.
    pub async fn wait_until_done(&self, id: &str, stop: &CancellationToken) -> Option<pb::Job> {
        let entry = self.find(id)?;
        let mut done = entry.done.subscribe();
        let stopped = tokio::select! {
            _ = done.wait_for(|done| *done) => false,
            _ = stop.cancelled() => true,
        };
        if stopped {
            entry.cancel.cancel();
            let _ = done.wait_for(|done| *done).await;
        }
        let job = entry.job.lock().expect("job poisoned").clone();
        Some(job)
    }

    /// Stops the job if it is running. Returns whether there was one to stop.
    pub fn cancel(&self, id: &str) -> bool {
        match self.find(id) {
            Some(entry) if !*entry.done.borrow() => {
                entry.cancel.cancel();
                true
            }
            _ => false,
        }
    }

    /// What the job has written, read back from the store: the lines after
    /// `after`, and the cursor to pass to read on from there.
    pub async fn output(&self, id: &str, after: Option<u64>) -> Option<(String, u64)> {
        let entry = self.find(id)?;
        let job_entry = entry.job.lock().expect("job poisoned").entry.clone();
        let store = entry.store.clone();
        let query = LogQuery {
            workspace: Some(entry.checkout.clone()),
            entry: Some(job_entry),
            after,
            ..Default::default()
        };
        let rows = tokio::task::spawn_blocking(move || store.query_logs(&query))
            .await
            .ok()?
            .ok()?;
        let cursor = rows.last().map(|row| row.seq).or(after).unwrap_or(0);
        let text = rows
            .iter()
            .filter_map(codec::decode)
            .filter_map(|msg| match msg.msg? {
                Msg::Output(o) if o.stderr.is_empty() => Some(o.stdout),
                Msg::Output(o) => Some(o.stderr),
                _ => None,
            })
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .collect();
        Some((text, cursor))
    }
}

/// The entry outlives the daemon in the telemetry store. Keep the sequence number
/// for in-memory ordering only and give every run its own persistent identity.
fn new_job(kind: &str, title: String) -> pb::Job {
    let id = format!("{kind}-{}", uuid::Uuid::new_v4().simple());
    pb::Job {
        entry: format!("job/{id}"),
        id,
        kind: kind.to_owned(),
        state: "running".into(),
        title,
        started_unix_ms: now_ms(),
        ..Default::default()
    }
}

impl Entry {
    /// Stores lines of the job's output under its entry.
    async fn write(&self, lines: Vec<(String, bool)>, notice: bool) {
        let (unit, entry) = {
            let job = self.job.lock().expect("job poisoned");
            (format!("job/{}", job.id), job.entry.clone())
        };
        let rows: Vec<_> = lines
            .into_iter()
            .filter_map(|(line, is_stderr)| {
                let bytes = format!("{line}\n").into_bytes();
                let (stdout, stderr) = match is_stderr {
                    true => (Vec::new(), bytes),
                    false => (bytes, Vec::new()),
                };
                let msg = RunMessage {
                    ts_unix_ms: now_ms(),
                    msg: Some(Msg::Output(RunOutput {
                        stdout,
                        stderr,
                        // The job's own narration is the daemon speaking; its
                        // output is the job's.
                        unit: if notice { String::new() } else { unit.clone() },
                        build: false,
                        notice,
                    })),
                };
                codec::encode(&msg, &self.checkout, &entry)
            })
            .collect();
        let store = self.store.clone();
        let written = tokio::task::spawn_blocking(move || store.append_logs(&rows)).await;
        if let Ok(Err(err)) = written {
            tracing::warn!(error = %err, "telemetry store: could not write a job's output");
        }
    }

    /// Says something about the job in the daemon's own voice, where everyone
    /// following the app sees it.
    async fn say(&self, line: String, failed: bool) {
        self.write(vec![(line, failed)], true).await;
    }
}

/// Sees the job's process through: stores its output, stops it if the job is
/// cancelled, and records how it ended.
async fn supervise(entry: Arc<Entry>, name: String, title: String, mut child: Child) {
    // For the daemon's guard to stop the group should the daemon be killed.
    #[cfg(unix)]
    let record = child.id().and_then(encore_os::process::guard::record);
    entry.say(format!("{name} started: {title}"), false).await;
    let mut out = tokio::spawn(pump(entry.clone(), child.stdout.take(), false));
    let mut err = tokio::spawn(pump(entry.clone(), child.stderr.take(), true));
    let (status, cancelled) = tokio::select! {
        status = child.wait() => (status.ok(), false),
        _ = entry.cancel.cancelled() => {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                // SAFETY: signals a process group this function
                // created and still owns the leader of.
                unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
            }
            let _ = child.kill().await;
            (None, true)
        }
    };
    #[cfg(unix)]
    drop(record);

    // What the pipes still hold is part of the job. But a process the tests
    // started in the background has them too, and may outlive the job — or
    // be in a group of its own, out of reach of the kill — so they are read
    // for a moment more, not until they close.
    let drained = tokio::select! {
        drained = tokio::time::timeout(PIPE_DRAIN, async {
            let _ = tokio::join!(&mut out, &mut err);
        }) => drained.is_ok(),
        _ = entry.cancel.cancelled(), if !cancelled => false,
    };
    if !drained {
        out.abort();
        err.abort();
        entry
            .say(
                format!(
                    "{name}: no longer reading its output: a process it started still holds it"
                ),
                false,
            )
            .await;
    }

    let code = status.and_then(|s| s.code());
    let state = match (cancelled, code) {
        (true, _) => "cancelled",
        (false, Some(0)) => "passed",
        (false, _) => "failed",
    };
    let took = {
        let mut job = entry.job.lock().expect("job poisoned");
        job.state = state.to_string();
        job.exit_code = code;
        job.ended_unix_ms = Some(now_ms());
        Duration::from_millis(now_ms().saturating_sub(job.started_unix_ms))
    };
    entry
        .say(
            format!("{name} {state} after {:.1} s", took.as_secs_f64()),
            state == "failed",
        )
        .await;
    entry.done.send_replace(true);
}

/// Stores a pipe's lines as they come, a batch at a time.
async fn pump(entry: Arc<Entry>, pipe: Option<impl tokio::io::AsyncRead + Unpin>, is_stderr: bool) {
    let Some(pipe) = pipe else {
        return;
    };
    let mut lines = BufReader::new(pipe).lines();
    let mut batch = Vec::new();
    loop {
        // One line, then whatever else is already there, in one write.
        match lines.next_line().await {
            Ok(Some(line)) => batch.push((line, is_stderr)),
            _ => break,
        }
        while batch.len() < 256 {
            match tokio::time::timeout(Duration::from_millis(5), lines.next_line()).await {
                Ok(Ok(Some(line))) => batch.push((line, is_stderr)),
                _ => break,
            }
        }
        entry.write(std::mem::take(&mut batch), false).await;
    }
    if !batch.is_empty() {
        entry.write(batch, false).await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Runs `script` as a job, in a process group of its own as a test job's
    /// is, and returns the registry it is in, its id, and the group.
    async fn run(script: &str) -> (JobRegistry, String, libc::pid_t) {
        let mut command = tokio::process::Command::new("sh");
        command
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        let child = command.spawn().unwrap();
        let group = child.id().unwrap() as libc::pid_t;

        let registry = JobRegistry::default();
        let name = "test-1".to_string();
        let entry = Arc::new(Entry {
            app_root: PathBuf::from("/app"),
            checkout: "default".to_string(),
            store: TraceStore::in_memory().await.unwrap(),
            job: Mutex::new(pb::Job {
                id: name.clone(),
                state: "running".to_string(),
                entry: format!("job/{name}"),
                ..Default::default()
            }),
            cancel: CancellationToken::new(),
            done: watch::Sender::new(false),
        });
        registry.jobs.lock().unwrap().insert(1, entry.clone());
        tokio::spawn(supervise(entry, name.clone(), script.to_string(), child));
        (registry, name, group)
    }

    #[tokio::test]
    async fn a_new_registry_does_not_read_an_earlier_jobs_output() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("trace.db");
        let mut ids = Vec::new();
        for marker in ["first run", "second run"] {
            let jobs = JobRegistry::default();
            let job = new_job("test", "encore test".into());
            let id = job.id.clone();
            jobs.record(dir.path(), TraceStore::open(&db).await.unwrap(), job);
            jobs.find(&id)
                .unwrap()
                .write(vec![(marker.into(), false)], false)
                .await;
            let (output, _) = jobs.output(&id, None).await.unwrap();
            assert_eq!(output, format!("{marker}\n"));
            ids.push(id);
        }
        assert_ne!(ids[0], ids[1]);
    }

    /// Kills what is left of the group.
    fn clean_up(group: libc::pid_t) {
        // SAFETY: signals the group `run` created.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }

    /// A test that starts something in the background and leaves it running
    /// leaves the job's pipes open. The job ends when its process does all
    /// the same, with what was written before.
    #[tokio::test]
    async fn a_job_ends_though_a_process_it_left_holds_its_output() {
        let (jobs, id, group) = run("echo before; sleep 30 & exit 0").await;
        let job = jobs.wait(&id, Duration::from_secs(10)).await.unwrap();
        clean_up(group);
        assert_eq!(job.state, "passed");
        assert_eq!(job.exit_code, Some(0));
        let (output, _) = jobs.output(&id, None).await.unwrap();
        assert!(output.contains("before"), "{output:?}");
    }

    /// Cancelled, a job ends at once, as cancelled.
    #[tokio::test]
    async fn a_cancelled_job_ends_as_cancelled() {
        let (jobs, id, group) = run("echo started; sleep 30").await;
        // Running, it is not done.
        let job = jobs.wait(&id, Duration::from_millis(200)).await.unwrap();
        assert_eq!(job.state, "running");
        assert!(jobs.cancel(&id));
        let job = jobs.wait(&id, Duration::from_secs(10)).await.unwrap();
        clean_up(group);
        assert_eq!(job.state, "cancelled");
        // Finished, there is nothing to cancel.
        assert!(!jobs.cancel(&id));
    }

    /// Waited for until done, a job that ends on its own is returned as it
    /// ended.
    #[tokio::test]
    async fn waiting_until_done_returns_the_job_as_it_ended() {
        let (jobs, id, group) = run("echo done").await;
        let stop = CancellationToken::new();
        let job = tokio::time::timeout(Duration::from_secs(10), jobs.wait_until_done(&id, &stop))
            .await
            .expect("the job did not end")
            .unwrap();
        clean_up(group);
        assert_eq!(job.state, "passed");
    }

    /// Stopped while waited for, a job is cancelled and ends at once, as
    /// cancelled. The wait runs as a task of its own, as a validation run's
    /// does, so that a wait which kept the worker it shares with the job's
    /// supervisor busy would leave the job running past the timeout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_a_wait_until_done_cancels_the_job() {
        let (jobs, id, group) = run("echo started; sleep 30").await;
        let jobs = Arc::new(jobs);
        let stop = CancellationToken::new();
        let waiting = tokio::spawn({
            let (jobs, id, stop) = (jobs.clone(), id.clone(), stop.clone());
            async move { jobs.wait_until_done(&id, &stop).await }
        });
        // Running, it is not done.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiting.is_finished());

        stop.cancel();
        let job = tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the job was not stopped")
            .unwrap()
            .unwrap();
        clean_up(group);
        assert_eq!(job.state, "cancelled");
    }
}
