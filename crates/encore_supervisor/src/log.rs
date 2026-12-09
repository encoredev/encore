//! Where log records go: the processes' output, through the log collector,
//! and the supervisor's own.
//!
//! The processes' stdout and stderr go to [process log files](encore_procmgr::ProcessLogs)
//! in a [`LogDir`], which the log collector reads and prints again on the
//! container's output, labeled with each process.
//!
//! The supervisor's own `tracing` events become log records through
//! [`encore_telemetry::console`]'s layer, with [`SERVICE`] as service, written by a
//! [`ConsoleWriter`]. While a collector is [attached](attach), they are handed
//! to it in process, without waiting; a full queue drops them. Otherwise —
//! before the collector starts, and once the writer is detached for shutdown
//! — they are printed on stderr in the Encore log format
//! (`ENCORE_LOG_FORMAT` overrides it).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use encore_log_collector::InProcessTx;
use encore_telemetry::console::ConsoleWriter;

/// The service the supervisor's own records carry. Its scope distinguishes
/// them from logs of a process with the same service name.
pub const SERVICE: &str = "encore.supervisor";

/// Overrides where the process log files are written: a directory, created
/// if missing, and kept, each run writing to a fresh `run.*` directory in it,
/// removed on exit. A run holds a lock on its directory's `.lock` while it
/// runs, and removes the `run.*` directories whose lock it can take: those a
/// killed supervisor left. Unset: a fresh directory under the temporary
/// directory, removed on exit.
pub const LOG_DIR_ENV: &str = "ENCORE_SUPERVISOR_LOG_DIR";

/// The directory of the process log files, removed when dropped.
///
/// Created `0700`, for the supervisor's user alone. Every process runs as
/// that user too, so the mode keeps out other users, not the processes.
// TODO: run the processes as a user of their own, so they cannot read each
// other's output.
pub struct LogDir {
    dir: tempfile::TempDir,
    /// The run directory's [`LOCK`] in a kept directory, held until dropped.
    _lock: Option<File>,
}

/// Lock file name: in a kept directory, held while a run creates its
/// directory and sweeps; in a run directory, held for the run's lifetime.
const LOCK: &str = ".lock";

impl LogDir {
    /// A fresh directory in the one [`LOG_DIR_ENV`] names, else under the
    /// temporary directory. Never one an earlier run wrote to, whose files
    /// the collector would read again.
    pub fn create(var: impl Fn(&str) -> Option<String>) -> std::io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        if let Some(root) = var(LOG_DIR_ENV).filter(|dir| !dir.is_empty()) {
            let root = PathBuf::from(root);
            dir_builder().recursive(true).create(&root)?;
            // Under `root`'s lock, so a run directory is never swept before
            // its lock is held.
            let guard = open_lock(&root.join(LOCK))?;
            guard.lock()?;
            let dir = builder.prefix("run.").tempdir_in(&root)?;
            let lock = open_lock(&dir.path().join(LOCK))?;
            lock.try_lock().map_err(io::Error::from)?;
            sweep(&root, dir.path());
            return Ok(LogDir {
                dir,
                _lock: Some(lock),
            });
        }
        let dir = builder.prefix("encore-logs-").tempdir()?;
        Ok(LogDir { dir, _lock: None })
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

fn open_lock(path: &Path) -> io::Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
}

/// Removes the `run.*` directories in `root` other than `own` whose lock is
/// free or missing.
fn sweep(root: &Path, own: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == own
            || !entry.file_name().to_string_lossy().starts_with("run.")
            || !entry.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        let stale = match File::options().write(true).open(path.join(LOCK)) {
            Ok(lock) => match lock.try_lock() {
                Ok(()) => true,
                Err(std::fs::TryLockError::WouldBlock) => false,
                Err(std::fs::TryLockError::Error(err)) => {
                    tracing::warn!(path = %path.display(), %err, "lock process logs");
                    false
                }
            },
            Err(err) => err.kind() == io::ErrorKind::NotFound,
        };
        if stale && let Err(err) = std::fs::remove_dir_all(&path) {
            tracing::warn!(path = %path.display(), %err, "remove stale process logs");
        }
    }
}

fn dir_builder() -> std::fs::DirBuilder {
    #[allow(unused_mut)]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
}

/// Hand the records `writer` takes to `collector` until it is detached.
pub fn attach(writer: &ConsoleWriter, collector: InProcessTx) {
    writer.attach(move |record| {
        collector.send(record);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use encore_log_collector::{Entry, LogCollector, LogCollectorConfig, Sink};
    use encore_telemetry::console::testing::Shared;
    use encore_telemetry::console::{Delivery, Encoder, Severity};
    use serde_json::json;
    use tracing_subscriber::layer::SubscriberExt;

    /// Collects what it is given.
    #[derive(Clone, Default)]
    struct Collect(Arc<Mutex<Vec<Entry>>>);

    #[async_trait::async_trait]
    impl Sink for Collect {
        fn name(&self) -> &str {
            "collect"
        }

        async fn write(&mut self, entries: &[Entry]) -> u64 {
            self.0.lock().unwrap().extend_from_slice(entries);
            0
        }
    }

    fn with_writer<R>(writer: &Arc<ConsoleWriter>, f: impl FnOnce() -> R) -> R {
        let layer = encore_telemetry::console::tracing::Layer::new(writer.clone())
            .with_scope(encore_telemetry::scope::RUNTIME)
            .with_service(SERVICE);
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, f)
    }

    #[tokio::test]
    async fn records_go_to_the_attached_collector_and_to_stderr_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Collect::default();
        let (collector, tx) = LogCollector::spawn(
            LogCollectorConfig::new(dir.path()),
            vec![Box::new(sink.clone())],
        );
        let stderr = Shared::default();
        let writer = Arc::new(
            ConsoleWriter::new(Encoder::Json)
                .with_output(stderr.clone())
                .with_delivery(Delivery::Direct),
        );

        with_writer(&writer, || tracing::info!("before"));
        attach(&writer, tx);
        with_writer(&writer, || tracing::info!(n = 1, "during"));
        writer.detach();
        with_writer(&writer, || tracing::info!("after"));
        collector.shutdown(Duration::from_secs(5)).await;

        let printed: Vec<_> = stderr
            .lines()
            .iter()
            .map(|l| l["message"].clone())
            .collect();
        assert_eq!(printed, [json!("before"), json!("after")]);
        assert_eq!(stderr.lines()[0]["service.name"], SERVICE);
        let collected = sink.0.lock().unwrap();
        let [entry] = collected.as_slice() else {
            panic!("want one record, got {collected:?}");
        };
        assert_eq!(entry.record.body.as_deref(), Some("during"));
        assert_eq!(entry.record.service.as_deref(), Some(SERVICE));
        assert_eq!(
            entry.record.scope.as_deref(),
            Some(encore_telemetry::scope::RUNTIME)
        );
        assert_eq!(entry.record.severity, Some(Severity::Info));
        assert_eq!(entry.record.attrs["n"], json!(1));
    }

    #[cfg(unix)]
    #[test]
    fn the_log_dir_is_the_supervisors_alone() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;

        let dir = LogDir::create(|_| None).unwrap();
        assert_eq!(mode(dir.path()), 0o700);
        let path = dir.path().to_path_buf();
        drop(dir);
        assert!(
            !path.exists(),
            "a temporary log dir outlived the supervisor"
        );

        let parent = tempfile::tempdir().unwrap();
        let given = parent.path().join("a/logs");
        let given_str = given.to_str().unwrap().to_owned();
        let create = || LogDir::create(|var| (var == LOG_DIR_ENV).then(|| given_str.clone()));
        let dir = create().unwrap();
        assert_eq!(dir.path().parent(), Some(given.as_path()));
        assert_eq!(mode(&given), 0o700);
        assert_eq!(mode(dir.path()), 0o700);
        let path = dir.path().to_path_buf();
        drop(dir);
        assert!(given.exists(), "a given log dir is kept");
        assert!(!path.exists(), "a run's log dir outlived the supervisor");
    }

    #[test]
    fn each_run_writes_to_a_fresh_dir_in_a_given_one() {
        // A dir kept across container restarts holds the files of the run
        // before.
        let given = tempfile::tempdir().unwrap();
        let given_str = given.path().to_str().unwrap().to_owned();
        let create = || LogDir::create(|var| (var == LOG_DIR_ENV).then(|| given_str.clone()));
        let first = create().unwrap();
        std::fs::write(first.path().join("users.log"), "old").unwrap();
        let second = create().unwrap();
        assert_ne!(first.path(), second.path());
        assert!(!second.path().join("users.log").exists());
    }

    #[test]
    fn a_run_removes_the_dirs_a_killed_supervisor_left() {
        let given = tempfile::tempdir().unwrap();
        let given_str = given.path().to_str().unwrap().to_owned();
        let create = || LogDir::create(|var| (var == LOG_DIR_ENV).then(|| given_str.clone()));
        let dir = |name: &str| {
            let path = given.path().join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("users.log"), "old").unwrap();
            path
        };
        let lock = |path: &Path| {
            std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(path.join(".lock"))
                .unwrap()
        };
        let no_lock = dir("run.a");
        let unlocked = dir("run.b");
        lock(&unlocked);
        let held = dir("run.c");
        let holder = lock(&held);
        holder.try_lock().unwrap();
        let other = dir("other");
        std::fs::write(given.path().join("run.file"), "").unwrap();
        let live = create().unwrap();

        let run = create().unwrap();
        assert!(!no_lock.exists());
        assert!(!unlocked.exists());
        assert!(held.exists(), "a locked run dir is a live supervisor's");
        assert!(live.path().exists(), "a live LogDir's run dir is kept");
        assert!(run.path().exists());
        assert!(other.exists());
        assert!(given.path().join("run.file").exists());
    }
}
