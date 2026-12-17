//! A checkout's filesystem watcher, the [`Parse`](super::Parse)'s.
//!
//! Turns debounced `notify` events into change batches for the parse to take
//! in. Events are filtered through the current [`WatchFilter`] — which the
//! parse republishes on a [`watch`] channel as the watched set changes (newly
//! added files, edited ignore files) — so changes to ignored or irrelevant
//! files never wake it. The parse then consults the salsa graph
//! authoritatively.
//!
//! The tree under `app_root` is watched but for its [`UNWATCHED`]
//! directories — `node_modules` and Python's virtual environments above all,
//! which are never parser input and can hold tens of thousands of
//! directories. Where the platform watches a
//! tree as one (FSEvents on macOS, `ReadDirectoryChangesW` on Windows), the
//! root is watched recursively and their events are dropped as they arrive,
//! before anything queues them; where it watches a directory at a time
//! (inotify on Linux), each other directory is watched on its own, and a new
//! one as it appears. A directory made or moved in has its files reported
//! with it, everywhere: the platform reports the directory, not what was in
//! it. Everything else is filtered rather than unwatched.
//! The filter's [roots](WatchFilter::roots) — local dependencies outside the
//! app root, such as a Go module `replace`d with a directory — are watched the
//! same way, and re-synced whenever the filter is republished.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use notify::{RecursiveMode, Watcher};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use encore_parser::WatchFilter;

/// Directories not watched, wherever they are, with the parser's
/// [`ENVIRONMENT_DIRS`]: never parser input, nor an embed's or a
/// migration's, and big and busy — a package install, a `git` command.
/// (Build output such as `dist` is skipped by the parser too, but can be
/// embedded, and so is watched.) A virtual environment by any other name is
/// known by its `pyvenv.cfg`: where each directory takes a watch of its own
/// it takes none, and elsewhere the parser's filter drops its events.
///
/// [`ENVIRONMENT_DIRS`]: encore_parser::discover::ENVIRONMENT_DIRS
const UNWATCHED: &[&str] = &["node_modules", ".git"];

/// Whether a directory called `name` is not watched.
fn is_unwatched_name(name: &str) -> bool {
    UNWATCHED.contains(&name) || encore_parser::discover::ENVIRONMENT_DIRS.contains(&name)
}

/// Whether `path` is in (or is) an [`UNWATCHED`] directory below `root`. A
/// path outside `root` is judged by the whole of it.
fn is_unwatched(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .any(|c| {
            matches!(c, std::path::Component::Normal(name)
            if name.to_str().is_some_and(is_unwatched_name))
        })
}

/// The file a checkout's parse writes its fences to (see [`fence_path`]).
pub const FENCE: &str = "watch-fence";

/// How long to coalesce a burst of filesystem events before delivering them as
/// one batch — matches the Go daemon's reload debounce. A fence cuts it
/// short.
const DEBOUNCE: Duration = Duration::from_millis(100);

/// How often the watcher thread wakes when idle, to re-check for cancellation.
const IDLE_TICK: Duration = Duration::from_millis(250);

/// How many filesystem events wait for the watcher thread before the rest
/// are dropped. It takes them as they come, but not while the run is busy
/// with the batches it has: a package install or a branch switch then fills
/// this, and the batch after asks for a [rescan](ChangeBatch::rescan)
/// instead.
const QUEUED_EVENTS: usize = 4096;

/// A coalesced batch of changed paths that passed the watch filter.
#[derive(Debug, Default)]
pub struct ChangeBatch {
    /// The changed paths (absolute, sorted, deduplicated).
    pub paths: Vec<PathBuf>,
    /// Whether `secrets.user.toml` changed, or a file that says whose Encore
    /// Cloud values the app runs with ([`changes_secrets`]). It is no parser
    /// input, and is usually ignored besides, so no filter lets it through;
    /// but a running service may now be behind on a secret's value.
    pub secrets: bool,
    /// The highest [fence](write_fence) token among the batch's events: every
    /// change made before that fence was written has been delivered.
    pub fence: Option<u64>,
    /// Whether changes were missed: the watcher fell behind and dropped
    /// events, or the platform did. `paths` is then not all that changed,
    /// and the app must be scanned again for the rest.
    pub rescan: bool,
}

/// Where a parse writes its fences: in the app's `.encore` directory, which
/// is git-ignored and never parsed, so nothing but the watcher notices it. In
/// the file `name` (see [`FENCE`]): one per checkout, as its parse is.
pub fn fence_path(app_root: &std::path::Path, name: &str) -> PathBuf {
    app_root.join(".encore").join(name)
}

/// Writes fence `token`. Filesystem events arrive in order, so once the
/// watcher reports the fence, it has reported every change made before it:
/// what a reader that must see the source as it is waits for. `false` if it
/// could not be written, and so will never be reported.
///
/// The fence is written through a file named for its token, and known by
/// that name in the events ([`fence_token`]), never by what the fence file
/// holds when an event about it arrives: that may be a later fence, written
/// after changes whose events are still on their way.
pub fn write_fence(app_root: &std::path::Path, name: &str, token: u64) -> bool {
    match write_fence_file(app_root, name, token) {
        Ok(()) => true,
        Err(err) => {
            tracing::debug!("file watcher: no fence written: {err}");
            false
        }
    }
}

/// [`write_fence`]'s write. The checkout is the app's to arrange, and a
/// symlink in it must not have the daemon write elsewhere: `.encore` must be
/// the app's own directory, and the fence is a new file renamed over
/// whatever is at its path, a symlink replaced rather than followed.
fn write_fence_file(app_root: &std::path::Path, name: &str, token: u64) -> std::io::Result<()> {
    use std::io::Write;

    let path = fence_path(app_root, name);
    let dir = fence_dir(app_root, &path)?;

    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.{token}.{}-{n}.tmp", std::process::id()));
    let written = (|| {
        // `create_new` makes the file, never opening one that is there.
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        out.write_all(token.to_string().as_bytes())?;
        drop(out);
        std::fs::rename(&tmp, &path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// The directory of the fence at `path`, made if it is not there: the app's
/// own `.encore`, not one a symlink leads elsewhere.
fn fence_dir<'a>(app_root: &std::path::Path, path: &'a Path) -> std::io::Result<&'a Path> {
    use std::io::{Error, ErrorKind};

    let dir = path.parent().expect("the fence is in a directory");
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                format!("{} is not a directory (a symlink?)", dir.display()),
            ));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => match std::fs::create_dir(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        },
        Err(err) => return Err(err),
    }
    // A path above it may resolve elsewhere, the app root's own aside.
    if encore_lib::paths::canonicalize(dir)?
        != encore_lib::paths::canonicalize(app_root)?.join(".encore")
    {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            format!("{} is outside the app", dir.display()),
        ));
    }
    Ok(dir)
}

/// The token of the fence written through `path`, if `path` is a file fence
/// `name` was written through: known by its name, which an event about it
/// carries whenever it arrives.
fn fence_token(path: &std::path::Path, name: &str) -> Option<u64> {
    if !is_fence_file(path, name) {
        return None;
    }
    let file = path.file_name()?.to_str()?;
    let token = file.strip_prefix(&format!(".{name}."))?.split('.').next()?;
    token.parse().ok()
}

/// Whether `path` is fence `name`, or a file one was written through: no
/// change of the app's.
fn is_fence_file(path: &std::path::Path, name: &str) -> bool {
    let in_fence_dir = path
        .parent()
        .is_some_and(|dir| dir.file_name().is_some_and(|d| d == ".encore"));
    let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
        return false;
    };
    in_fence_dir
        && (file == name
            || file
                .strip_prefix(&format!(".{name}."))
                .is_some_and(|rest| rest.ends_with(".tmp")))
}

/// The events a batch is gathered from.
#[derive(Default)]
struct Pending {
    paths: Vec<PathBuf>,
    /// Rename destinations whose source path the platform did not supply.
    unpaired: Vec<PathBuf>,
    fence: Option<u64>,
    /// Whether events were missed.
    rescan: bool,
    /// When the batch is due; `None` while nothing has arrived.
    due: Option<Instant>,
}

impl Pending {
    fn add_event(&mut self, event: notify::Event, fence: &str) {
        use notify::event::{ModifyKind, RenameMode};
        if let notify::EventKind::Modify(ModifyKind::Name(
            RenameMode::To | RenameMode::Any | RenameMode::Other,
        )) = event.kind
        {
            self.unpaired.extend(
                event
                    .paths
                    .iter()
                    .filter(|p| !is_fence_file(p, fence))
                    .cloned(),
            );
        }
        self.add(event.paths, fence);
    }

    /// Adds the paths an event reported.
    fn add(&mut self, paths: Vec<PathBuf>, fence: &str) {
        for path in paths {
            match fence_token(&path, fence) {
                Some(token) => self.fence = self.fence.max(Some(token)),
                None if is_fence_file(&path, fence) => {}
                None => self.paths.push(path),
            }
        }
        self.due.get_or_insert_with(|| Instant::now() + DEBOUNCE);
    }

    /// Adds the files found in a directory that arrived. A fence among them
    /// is no word on what came before it: it is there now, and what changed
    /// before it was written may not have been reported yet.
    fn add_found(&mut self, paths: Vec<PathBuf>, fence: &str) {
        self.paths
            .extend(paths.into_iter().filter(|p| !is_fence_file(p, fence)));
        self.due.get_or_insert_with(|| Instant::now() + DEBOUNCE);
    }

    /// Notes that events were missed: the batch asks for a rescan.
    fn missed(&mut self) {
        self.rescan = true;
        self.due.get_or_insert_with(|| Instant::now() + DEBOUNCE);
    }

    fn is_due(&self) -> bool {
        self.fence.is_some() || self.due.is_some_and(|due| due <= Instant::now())
    }

    /// The batch of what has arrived, through `filter`; nothing is left
    /// pending.
    fn take(&mut self, filter: &WatchFilter) -> ChangeBatch {
        let Pending {
            mut paths,
            unpaired,
            fence,
            rescan,
            ..
        } = std::mem::take(self);
        if !rescan {
            paths.extend(filter.missing_asset_paths(&unpaired));
        }
        let secrets = paths.iter().any(|p| changes_secrets(p));
        // App config files among them: the session holds them, and the run
        // takes them in without a parse.
        let mut paths: Vec<PathBuf> = paths.iter().flat_map(|p| filter.reload_paths(p)).collect();
        paths.sort();
        paths.dedup();
        ChangeBatch {
            paths,
            // A secret's change may be among those missed.
            secrets: secrets || rescan,
            fence,
            rescan,
        }
    }
}

/// Spawns a recursive watcher over `app_root` and the filter's roots.
///
/// Debounced filesystem events are filtered through the latest [`WatchFilter`]
/// read from `filter_rx`; any batch with at least one reload-worthy path is
/// delivered on the returned channel. The watcher stops when `cancel` fires
/// (run teardown) or the returned receiver is dropped. Returns once the
/// watcher is watching (or could not start), so that a change made after is
/// one it reports.
pub async fn spawn_watcher(
    app_root: PathBuf,
    filter_rx: watch::Receiver<Arc<WatchFilter>>,
    fence: &'static str,
    cancel: CancellationToken,
) -> mpsc::Receiver<ChangeBatch> {
    let (batch_tx, batch_rx) = mpsc::channel(16);
    let (armed_tx, armed_rx) = tokio::sync::oneshot::channel::<()>();

    // `notify` runs on its own OS threads and delivers via a std channel. Own
    // the watcher on a dedicated thread (dropping it stops watching) and
    // forward filtered batches into the async channel via `blocking_send`
    // (safe here because this is not a tokio worker thread). While that
    // blocks, events queue up to `QUEUED_EVENTS`; the rest are dropped, and
    // `missed` says so.
    std::thread::spawn(move || {
        let (event_tx, event_rx) = std::sync::mpsc::sync_channel(QUEUED_EVENTS);
        let missed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dropped = missed.clone();
        // Events report the path the platform resolved; the app root may be
        // spelled through a symlink (macOS's `/var` is `/private/var`).
        let real_root =
            encore_lib::paths::canonicalize(&app_root).unwrap_or_else(|_| app_root.clone());
        let (root, real) = (app_root.clone(), real_root);
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            // An unwatched directory's events go no further.
            if let Ok(event) = &event
                && !event.paths.is_empty()
                && event
                    .paths
                    .iter()
                    .all(|p| is_unwatched(&root, p) && is_unwatched(&real, p))
            {
                return;
            }
            if let Err(std::sync::mpsc::TrySendError::Full(_)) = event_tx.try_send(event) {
                dropped.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        });
        // The fences' directory is there before the watch is, and so watched
        // with the tree: where each directory takes a watch of its own, the
        // first fence written into one made for it would otherwise go
        // unreported, written before the directory's watch is taken.
        let _ = fence_dir(&app_root, &fence_path(&app_root, fence));
        let mut tree = match watcher {
            Ok(watcher) => Tree::new(watcher),
            Err(err) => {
                tracing::warn!("file watcher: failed to start: {err}");
                return;
            }
        };
        if let Err(err) = tree.watch(&app_root) {
            tracing::warn!(
                "file watcher: failed to watch {}: {err}",
                app_root.display()
            );
            return;
        }
        let mut filter_rx = filter_rx;
        let mut roots: Vec<PathBuf> = Vec::new();
        sync_roots(&mut tree, &filter_rx.borrow_and_update(), &mut roots);
        let _ = armed_tx.send(());

        // What has arrived since the last batch, and when it is due: one
        // DEBOUNCE after the first of it, or at once when a fence is among
        // it — everything before the fence has arrived, and someone waits.
        let mut pending = Pending::default();
        loop {
            if cancel.is_cancelled() || batch_tx.is_closed() {
                return;
            }
            if filter_rx.has_changed().unwrap_or(false) {
                let filter = filter_rx.borrow_and_update().clone();
                sync_roots(&mut tree, &filter, &mut roots);
            }
            let wait = pending
                .due
                .map_or(IDLE_TICK, |due| {
                    due.saturating_duration_since(Instant::now())
                })
                .min(IDLE_TICK);
            match event_rx.recv_timeout(wait) {
                // The platform's own queue overflowed, or it could not say
                // what changed below a directory.
                Ok(Ok(event)) if event.need_rescan() => pending.missed(),
                Ok(Ok(event)) => {
                    // A directory made, or moved in: its files are reported
                    // as one event for the directory, or not at all if they
                    // came before its watch. It is watched, where that takes
                    // a watch of its own, and its files are reported with it.
                    if arrives(&event.kind) {
                        for path in &event.paths {
                            pending.add_found(tree.arrived(&app_root, path), fence);
                        }
                    }
                    pending.add_event(event, fence)
                }
                Ok(Err(err)) => tracing::debug!("file watcher: event error: {err}"),
                // Idle, or the batch is due: see below.
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                // The watcher ended.
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
            if missed.swap(false, std::sync::atomic::Ordering::Relaxed) {
                tracing::debug!("file watcher: fell behind and dropped events; rescanning");
                pending.missed();
            }
            if !pending.is_due() {
                continue;
            }
            let batch = pending.take(&filter_rx.borrow());
            if batch.paths.is_empty() && !batch.secrets && batch.fence.is_none() && !batch.rescan {
                continue;
            }
            // A directory whose event was missed is watched now, where it
            // takes a watch of its own.
            if batch.rescan {
                tree.rewatch(&app_root);
                for root in &roots {
                    tree.rewatch(root);
                }
            }
            if batch_tx.blocking_send(batch).is_err() {
                return; // the run loop is gone
            }
        }
    });

    // Dropped unsent if the watcher could not start: not watching is then
    // all there is to wait for.
    let _ = armed_rx.await;
    batch_rx
}

/// Whether `path` is an app's `secrets.user.toml`.
pub(crate) fn is_secrets_file(path: &std::path::Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == encore_lib::secrets_user::FILE)
}

/// Whether a change to `path` may change the secret values a running service
/// would start with: `secrets.user.toml`, or a file that says which app's
/// values Encore Cloud shares with it — the `encore.app.json` linking it, and
/// the `.encore/settings.toml` that may turn the fetch off (`secrets.cloud`).
pub(crate) fn changes_secrets(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    is_secrets_file(path)
        || name == encore_lib::manifest::AppManifest::RELATIVE_PATH
        || (name == "settings.toml"
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|dir| dir == ".encore"))
}

/// Watches each of the filter's roots not watched yet, and stops watching the
/// ones it no longer names. A root that cannot be watched is logged and left
/// out; its edits then need a manual restart, as before local roots existed.
fn sync_roots<W: Watcher>(tree: &mut Tree<W>, filter: &WatchFilter, watched: &mut Vec<PathBuf>) {
    for root in filter.roots() {
        if watched.contains(root) {
            continue;
        }
        match tree.watch(root) {
            Ok(()) => watched.push(root.clone()),
            Err(err) => tracing::warn!("file watcher: failed to watch {}: {err}", root.display()),
        }
    }
    watched.retain(|root| {
        let keep = filter.roots().contains(root);
        if !keep {
            tree.unwatch(root);
        }
        keep
    });
}

/// Whether an event of `kind` can be a path arriving: made, or moved in (a
/// rename's new name, or one the platform cannot pair with its old).
fn arrives(kind: &notify::EventKind) -> bool {
    use notify::event::{ModifyKind, RenameMode};
    matches!(
        kind,
        notify::EventKind::Create(_)
            | notify::EventKind::Modify(ModifyKind::Name(
                RenameMode::To | RenameMode::Both | RenameMode::Any
            ))
    )
}

/// A watcher over trees, less their [`UNWATCHED`] directories.
struct Tree<W> {
    watcher: W,
    /// Every directory watched, each on its own: inotify watches a directory,
    /// not a tree.
    #[cfg(target_os = "linux")]
    dirs: std::collections::BTreeSet<PathBuf>,
}

impl<W: Watcher> Tree<W> {
    fn new(watcher: W) -> Self {
        Self {
            watcher,
            #[cfg(target_os = "linux")]
            dirs: Default::default(),
        }
    }

    /// Watches the tree at `root`.
    #[cfg(not(target_os = "linux"))]
    fn watch(&mut self, root: &Path) -> notify::Result<()> {
        // One watch takes the tree; its unwatched directories' events are
        // dropped as they arrive (see `spawn_watcher`).
        self.watcher.watch(root, RecursiveMode::Recursive)
    }

    /// Watches the tree at `root`: each of its directories but the
    /// unwatched, on its own.
    #[cfg(target_os = "linux")]
    fn watch(&mut self, root: &Path) -> notify::Result<()> {
        self.watcher.watch(root, RecursiveMode::NonRecursive)?;
        self.dirs.insert(root.to_path_buf());
        self.walk(root, root);
        Ok(())
    }

    /// Watches what is new in the tree at `root`, whose events were missed.
    /// Nothing to do where the tree is watched as one.
    #[cfg(not(target_os = "linux"))]
    fn rewatch(&mut self, _root: &Path) {}

    /// Watches what is new in the tree at `root`, whose events were missed:
    /// each directory there is, `root` included, watched again. A directory
    /// removed and made anew has the old one's path but not its watch, which
    /// went with it.
    #[cfg(target_os = "linux")]
    fn rewatch(&mut self, root: &Path) {
        self.dirs
            .retain(|dir| !dir.starts_with(root) || dir.is_dir());
        // Watching a watched directory again keeps its watch. One that
        // fails leaves the directories below to watch all the same.
        self.watch_dir(root);
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !entry.file_type().is_ok_and(|kind| kind.is_dir())
                    || is_unwatched(root, &path)
                    || encore_parser::discover::is_virtualenv(&path)
                {
                    continue;
                }
                // Watching a watched directory again keeps its watch.
                if self.watch_dir(&path) {
                    stack.push(path);
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn unwatch(&mut self, root: &Path) {
        let _ = self.watcher.unwatch(root);
    }

    #[cfg(target_os = "linux")]
    fn unwatch(&mut self, root: &Path) {
        let below: Vec<PathBuf> = self
            .dirs
            .iter()
            .filter(|dir| dir.starts_with(root))
            .cloned()
            .collect();
        for dir in below {
            let _ = self.watcher.unwatch(&dir);
            self.dirs.remove(&dir);
        }
    }

    /// The files of `path`, a directory just made or moved in below `root`,
    /// which no event of their own may report; nothing if `path` is not a
    /// directory. Where a directory takes a watch of its own, each one in it
    /// is watched as it is found. A symlink is not followed, to a directory
    /// or a file: what it leads to is outside what the parser walks, maybe
    /// outside the checkout.
    fn arrived(&mut self, root: &Path, path: &Path) -> Vec<PathBuf> {
        let is_dir = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
        if !is_dir || is_unwatched(root, path) || encore_parser::discover::in_virtualenv(root, path)
        {
            return Vec::new();
        }
        #[cfg(target_os = "linux")]
        if !self.watch_dir(path) {
            return Vec::new();
        }
        self.walk(root, path)
    }

    /// Watches the directory `dir` on its own; whether it is watched.
    #[cfg(target_os = "linux")]
    fn watch_dir(&mut self, dir: &Path) -> bool {
        match self.watcher.watch(dir, RecursiveMode::NonRecursive) {
            Ok(()) => {
                self.dirs.insert(dir.to_path_buf());
                true
            }
            Err(err) => {
                tracing::debug!("file watcher: failed to watch {}: {err}", dir.display());
                false
            }
        }
    }

    /// The files below `dir` but in the unwatched directories, each
    /// directory on the way watched where that takes a watch of its own.
    fn walk(&mut self, root: &Path, dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                // Not followed: a symlink's target is watched where it is.
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => {
                        if is_unwatched(root, &path)
                            || encore_parser::discover::is_virtualenv(&path)
                        {
                            continue;
                        }
                        #[cfg(target_os = "linux")]
                        if !self.watch_dir(&path) {
                            continue;
                        }
                        stack.push(path);
                    }
                    Ok(kind) if kind.is_file() => files.push(path),
                    // A symlink, or something else not a file.
                    _ => {}
                }
            }
        }
        files
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// `node_modules`, `.git` and Python's environments and caches are not
    /// watched at any depth below the root; the root's own path does not
    /// count.
    #[test]
    fn unwatched_directories_are_found_at_any_depth() {
        let root = Path::new("/src/node_modules/app");
        for path in [
            "/src/node_modules/app/node_modules/left-pad/index.ts",
            "/src/node_modules/app/web/node_modules",
            "/src/node_modules/app/.git/HEAD",
            "/src/node_modules/app/.venv/lib/python3.12/site-packages/x.py",
            "/src/node_modules/app/orders/__pycache__/api.cpython-312.pyc",
            "/src/node_modules/app/.mypy_cache/3.12/api.data.json",
        ] {
            assert!(is_unwatched(root, Path::new(path)), "{path:?}");
        }
        for path in [
            "/src/node_modules/app/web/index.ts",
            "/src/node_modules/app/.encore/watch-fence",
            "/src/node_modules/app/dist/index.html",
        ] {
            assert!(!is_unwatched(root, Path::new(path)), "{path:?}");
        }
    }

    #[test]
    fn a_rename_out_of_an_embed_glob_can_arrive_without_the_old_path() {
        use notify::event::{ModifyKind, RenameMode};

        for mode in [RenameMode::To, RenameMode::Any] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::write(root.join("go.mod"), "module example.com/web\n\ngo 1.22\n").unwrap();
            std::fs::write(
                root.join("encore.service.json"),
                r#"{"name":"web","lang":"go"}"#,
            )
            .unwrap();
            std::fs::write(
                root.join("web.go"),
                "package web\nimport \"embed\"\n//go:embed *.html\nvar pages embed.FS\n",
            )
            .unwrap();
            let old = root.join("page.html");
            let new = root.join("page.txt");
            std::fs::write(&old, "<p>").unwrap();
            let mut session = encore_parser::ParseSession::seed(root.to_owned());
            let before = session.output().content_identity();
            let filter = session.watch_filter();
            std::fs::rename(&old, &new).unwrap();
            let mut pending = Pending::default();
            let event =
                notify::Event::new(notify::EventKind::Modify(ModifyKind::Name(mode))).add_path(new);
            pending.add_event(event, FENCE);
            let batch = pending.take(&filter);
            assert!(batch.paths.contains(&old));
            assert!(session.apply_changes(&batch.paths));
            assert_ne!(before, session.output().content_identity());
        }
    }

    /// Events missed make a batch of their own, due as any other, that asks
    /// for a rescan and has a secret's change among what it may have
    /// missed; the next is a batch as before.
    #[test]
    fn missed_events_ask_for_a_rescan() {
        let filter = WatchFilter::new("/app", &[], &encore_parser::WatchSet::default());
        let mut pending = Pending::default();
        pending.missed();
        assert!(pending.due.is_some());
        let batch = pending.take(&filter);
        assert!(batch.rescan && batch.secrets && batch.paths.is_empty());

        pending.add(vec![PathBuf::from("/app/orders/main.py")], "watch-fence");
        let batch = pending.take(&filter);
        assert!(!batch.rescan && !batch.secrets);
    }

    /// Linking the app, or turning its Encore Cloud values off, changes the
    /// values a service would start with as much as an edit to
    /// `secrets.user.toml` does; another `settings.toml` does not.
    #[test]
    fn what_says_whose_values_the_app_runs_with_is_a_secrets_change() {
        let filter = WatchFilter::new("/app", &[], &encore_parser::WatchSet::default());
        for path in [
            "/app/secrets.user.toml",
            "/app/encore.app.json",
            "/app/.encore/settings.toml",
        ] {
            let mut pending = Pending::default();
            pending.add(vec![PathBuf::from(path)], "watch-fence");
            assert!(pending.take(&filter).secrets, "{path}");
        }
        for path in ["/app/settings.toml", "/app/orders/main.py"] {
            let mut pending = Pending::default();
            pending.add(vec![PathBuf::from(path)], "watch-fence");
            assert!(!pending.take(&filter).secrets, "{path}");
        }
    }

    /// Where a directory takes a watch of its own, the unwatched take none,
    /// and a directory made later is watched with what it already holds.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_tree_is_watched_without_its_node_modules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("web/node_modules/pkg/lib")).unwrap();
        std::fs::create_dir_all(root.join("web/src")).unwrap();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        let watcher = notify::recommended_watcher(|_: notify::Result<notify::Event>| {}).unwrap();
        let mut tree = Tree::new(watcher);
        tree.watch(root).unwrap();
        assert!(tree.dirs.contains(&root.join("web/src")));
        assert!(
            !tree.dirs.iter().any(|d| is_unwatched(root, d)),
            "{:?}",
            tree.dirs
        );

        let made = root.join("users/api");
        std::fs::create_dir_all(&made).unwrap();
        std::fs::write(made.join("api.ts"), "").unwrap();
        let found = tree.arrived(root, &root.join("users"));
        assert_eq!(found, [made.join("api.ts")]);
        assert!(tree.dirs.contains(&made));

        tree.unwatch(root);
        assert!(tree.dirs.is_empty());
    }

    /// A directory moved in has its files reported: an event for the
    /// directory alone says nothing of the service in it.
    #[test]
    fn a_directory_moved_in_has_its_files_reported() {
        use notify::event::{ModifyKind, RenameMode};
        assert!(arrives(&notify::EventKind::Modify(ModifyKind::Name(
            RenameMode::To
        ))));
        assert!(!arrives(&notify::EventKind::Modify(ModifyKind::Name(
            RenameMode::From
        ))));

        let dir = tempfile::tempdir().unwrap();
        let (root, elsewhere) = (dir.path().join("app"), dir.path().join("elsewhere"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(elsewhere.join("orders/node_modules/pkg")).unwrap();
        std::fs::write(elsewhere.join("orders/encore.service.json"), "{}").unwrap();
        std::fs::write(elsewhere.join("orders/node_modules/pkg/index.ts"), "").unwrap();
        let watcher = notify::recommended_watcher(|_: notify::Result<notify::Event>| {}).unwrap();
        let mut tree = Tree::new(watcher);
        tree.watch(&root).unwrap();

        std::fs::rename(elsewhere.join("orders"), root.join("orders")).unwrap();
        assert_eq!(
            tree.arrived(&root, &root.join("orders")),
            [root.join("orders/encore.service.json")]
        );
        assert!(
            tree.arrived(&root, &root.join("orders/encore.service.json"))
                .is_empty()
        );
    }

    /// A symlink moved in is not walked, to a directory or to a file: what
    /// it leads to may be outside the checkout.
    #[cfg(unix)]
    #[test]
    fn a_symlink_moved_in_is_not_walked() {
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("app"), dir.path().join("outside"));
        std::fs::create_dir_all(root.join("orders")).unwrap();
        std::fs::create_dir_all(outside.join("billing")).unwrap();
        std::fs::write(outside.join("billing/encore.service.json"), "{}").unwrap();
        std::fs::write(outside.join("secret.ts"), "").unwrap();
        std::fs::write(root.join("orders/encore.service.json"), "{}").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.ts"), root.join("orders/secret.ts"))
            .unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
        let watcher = notify::recommended_watcher(|_: notify::Result<notify::Event>| {}).unwrap();
        let mut tree = Tree::new(watcher);
        tree.watch(&root).unwrap();

        assert!(tree.arrived(&root, &root.join("linked")).is_empty());
        assert_eq!(
            tree.arrived(&root, &root.join("orders")),
            [root.join("orders/encore.service.json")]
        );
    }

    /// A symlink in the checkout does not lead the fence out of it: one at
    /// the fence's path is replaced, not written through, and one in place
    /// of `.encore` is refused.
    #[cfg(unix)]
    #[test]
    fn a_fence_is_not_written_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let (app, outside) = (dir.path().join("app"), dir.path().join("outside"));
        std::fs::create_dir_all(app.join(".encore")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("precious");
        std::fs::write(&target, "kept").unwrap();

        std::os::unix::fs::symlink(&target, fence_path(&app, FENCE)).unwrap();
        assert!(write_fence(&app, FENCE, 1));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
        assert_eq!(
            std::fs::read_to_string(fence_path(&app, FENCE)).unwrap(),
            "1"
        );
        assert!(
            !std::fs::symlink_metadata(fence_path(&app, FENCE))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        std::fs::remove_dir_all(app.join(".encore")).unwrap();
        std::os::unix::fs::symlink(&outside, app.join(".encore")).unwrap();
        assert!(!write_fence(&app, FENCE, 2));
        assert!(!outside.join("watch-fence").exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
    }

    /// A fence is known by the name of the file it is written through, in
    /// the fences' directory; any other file is no fence, one of another
    /// fence's name included.
    #[test]
    fn a_fence_is_known_by_the_file_it_is_written_through() {
        let encore = Path::new("/app/.encore");
        let through = encore.join(".watch-fence.7.123-4.tmp");
        assert_eq!(fence_token(&through, FENCE), Some(7));
        assert_eq!(fence_token(&through, "watch-fence-other"), None);
        let other = encore.join(".watch-fence-other.3.123-5.tmp");
        assert_eq!(fence_token(&other, "watch-fence-other"), Some(3));
        assert_eq!(fence_token(&other, FENCE), None);
        assert_eq!(
            fence_token(Path::new("/app/.watch-fence.7.123-4.tmp"), FENCE),
            None
        );
        // The fence file itself holds a token, but whose is not known.
        assert_eq!(fence_token(&encore.join(FENCE), FENCE), None);

        // What a fence is written through is no change of the app's.
        let filter = WatchFilter::new("/app", &[], &encore_parser::WatchSet::default());
        let mut pending = Pending::default();
        pending.add(vec![through.clone(), encore.join(FENCE)], FENCE);
        assert_eq!(pending.fence, Some(7));
        assert!(pending.paths.is_empty());
        assert!(pending.take(&filter).paths.is_empty());
    }

    /// An event about a fence written earlier says nothing of a later one,
    /// though the fence file holds that by the time the event arrives: the
    /// changes made before the later fence may still be on their way.
    #[test]
    fn a_late_event_of_an_earlier_fence_is_no_later_fence() {
        let dir = tempfile::tempdir().unwrap();
        let app = encore_lib::paths::canonicalize(dir.path()).unwrap();
        assert!(write_fence(&app, FENCE, 1));
        assert!(write_fence(&app, FENCE, 2));

        let mut pending = Pending::default();
        pending.add(vec![fence_path(&app, FENCE)], FENCE);
        assert_eq!(pending.fence, None);
        // Nor is a fence found in a directory that arrived: it is there now,
        // whatever was reported before it.
        pending.add_found(vec![fence_path(&app, FENCE)], FENCE);
        assert_eq!(pending.fence, None);
    }

    /// A config file is reported where configs are declared, a user
    /// override though it is gitignored, and not elsewhere: a
    /// `jest.config.json` in `node_modules` is nobody's config.
    #[test]
    fn config_files_are_reported_where_configs_are_declared() {
        let ignores = [encore_parser::watch::IgnoreFileContent {
            base_dir: "/app".into(),
            text: "*.user.config.*\n*.@scratch.config.*\n".into(),
        }];
        let filter = WatchFilter::new("/app", &ignores, &encore_parser::WatchSet::default())
            .with_config_dirs(vec!["/app".into(), "/app/orders".into()]);
        for path in [
            "/app/orders/checkout.config.toml",
            "/app/orders/checkout.user.config.json",
            "/app/flags.@prod-eu.config.json",
        ] {
            assert!(filter.should_reload(Path::new(path)), "{path:?}");
        }
        for path in [
            "/app/orders/checkout.@scratch.config.toml",
            "/app/web/jest.config.json",
            "/app/web/node_modules/pkg/jest.config.json",
        ] {
            assert!(!filter.should_reload(Path::new(path)), "{path:?}");
        }
    }

    /// Ignored TypeScript is no change of its own, but its coming and going
    /// decides whether the JavaScript beside it is source: that is reported.
    #[test]
    fn ignored_typescript_reports_the_javascript_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let app = encore_lib::paths::canonicalize(dir.path()).unwrap();
        std::fs::write(app.join("package.json"), "{}").unwrap();
        std::fs::create_dir(app.join("svc")).unwrap();
        let js = app.join("svc/api.js");
        let ts = app.join("svc/api.ts");
        std::fs::write(&js, "").unwrap();
        std::fs::write(app.join("svc/lib.mjs"), "").unwrap();
        let ignores = [encore_parser::watch::IgnoreFileContent {
            base_dir: app.to_string_lossy().into_owned(),
            text: "*.ts\n*.mts\n*.mjs\n".into(),
        }];

        // Deleted: the JavaScript, no longer compiled from it, is source.
        let filter = WatchFilter::new(
            &app.to_string_lossy(),
            &ignores,
            &encore_parser::WatchSet::default(),
        );
        assert_eq!(filter.reload_paths(&ts), vec![js.clone()]);

        // Created: the JavaScript, tracked as source, is output now.
        std::fs::write(&ts, "").unwrap();
        let filter = WatchFilter::new(
            &app.to_string_lossy(),
            &ignores,
            &encore_parser::WatchSet {
                files: vec![js.to_string_lossy().into_owned()],
                dirs: Vec::new(),
            },
        );
        assert_eq!(filter.reload_paths(&ts), vec![js.clone()]);

        // JavaScript the rules keep out stays out.
        assert!(filter.reload_paths(&app.join("svc/lib.mts")).is_empty());
    }

    /// A directory moved or deleted as a whole is one event, for the
    /// directory: it is reported when it held watched files, or exists (moved
    /// in), and an unrelated directory that is gone is not.
    #[test]
    fn a_directory_moved_as_a_whole_is_reported() {
        let set = encore_parser::WatchSet {
            files: vec![
                "/app/second/main.py".into(),
                "/app/second/encore.service.json".into(),
            ],
            dirs: vec!["/app/second".into()],
        };
        let filter = WatchFilter::new("/app", &[], &set);
        assert!(filter.should_reload(Path::new("/app/second")));
        assert!(!filter.should_reload(Path::new("/app/never-there")));

        let dir = tempfile::tempdir().unwrap();
        let moved_in = dir.path().join("third");
        std::fs::create_dir(&moved_in).unwrap();
        let root = dir.path().to_str().unwrap();
        let filter = WatchFilter::new(root, &[], &encore_parser::WatchSet::default());
        assert!(filter.should_reload(&moved_in));
    }

    /// Editors save through dotted temporaries next to the file; those are no
    /// source and must not show up as changes.
    #[test]
    fn editor_temporaries_are_not_reported() {
        let filter = WatchFilter::new("/app", &[], &encore_parser::WatchSet::default());
        for path in [
            "/app/monitor/.!34704!main.py",
            "/app/monitor/.#main.py",
            "/app/orders/.main.go",
            "/app/web/.page.ts",
        ] {
            assert!(!filter.should_reload(Path::new(path)), "{path:?}");
        }
        assert!(filter.should_reload(Path::new("/app/monitor/main.py")));
        assert!(
            filter.should_reload(Path::new("/app/.gitignore")),
            "ignore files are still read"
        );
    }
}
