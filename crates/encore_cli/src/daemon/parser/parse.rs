//! A checkout's **parse** (workspace ADR 0010): its source as the daemon
//! understands it, the daemon's apart from any session.
//!
//! A [`Parse`] owns the checkout's incremental [`ParseSession`] and its file
//! watcher, and is the one writer of either. Each parse it makes — the seed,
//! then one per change taken in — is published as a [`Revision`]: an
//! immutable snapshot of what the parse found (the metadata and its
//! diagnostics, the policy report, the config values for a run and for
//! tests), which any number of readers hold without holding the session.
//!
//! - **Runs follow it.** A session's run, a test session's run and `encore
//!   check`'s each hold a [`Follower`], which is handed every revision in
//!   turn: what is stale, what to reload, when a broken first parse is fixed.
//!   Two runs of one checkout share one parse.
//! - **Reads read it** ([`Parse::read`]), on its task, caught up with the
//!   source first: a read made the moment after a file was saved sees it.
//!   Nothing is opened to read.
//! - **It parses for someone.** A change is parsed at once while a follower
//!   wants that ([`Follower::set_eager`]: a run with a client attached);
//!   otherwise its paths are noted, and parsed together when a run or a read
//!   next needs what they changed. An agent making thirty edits with nobody
//!   attached costs one parse, not thirty. A config file's change is taken in
//!   at once, without a parse: it reaches running services through their
//!   live file whoever is attached. So is a secret's: followers are told.
//! - **It is kept while it is used:** while anything follows it, and for
//!   [`PARSE_IDLE`] after it was last read or last followed.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use encore_appconfig::files::{Resolution, Target};
use encore_parser::{ParseSession, WatchFilter, WatchSet};

use super::watch::{ChangeBatch, FENCE, spawn_watcher, write_fence};
use super::{ParseOutput, Snapshot, render_with_meta};

/// How long a parse nothing follows is kept after it was last read or
/// followed: its session in memory, its watcher up. Overridable (in seconds)
/// with `ENCORE_PARSE_IDLE_SECS`.
pub const PARSE_IDLE: Duration = Duration::from_secs(15 * 60);

/// How many changed paths a parse notes for later before it notes a rescan
/// instead (see [`Task::note_pending`]).
const PENDING_CHANGES: usize = 10_000;

/// How long a read waits for its fence before it is answered anyway: a
/// fence the watcher never reports (it stopped, or dropped the event) must
/// not hold the reader up for good. Reported fences take the watcher's
/// debounce and a little more.
const FENCE_WAIT: Duration = Duration::from_secs(1);

/// How long a checkout may be missing before a parse nothing follows ends.
/// Gone for a moment is not gone: switching branches can delete a file and
/// write it again.
const ROOT_CHECK: Duration = Duration::from_secs(2);

/// How long after the file watcher stops it is started again, doubling up to
/// [`REWATCH_MAX`] while it keeps stopping.
const REWATCH_MIN: Duration = Duration::from_secs(1);
const REWATCH_MAX: Duration = Duration::from_secs(60);

/// A read of the parse session (see [`Parse::read`]).
type SessionRead = Box<dyn FnOnce(&ParseSession) + Send>;

/// One parse of a checkout, as it was published: immutable, and cheap to
/// hand around.
pub struct Revision {
    /// Numbers the revisions of the parse, from 1.
    pub seq: u64,
    /// Numbers the parses among them: a revision that only took in config
    /// files has its predecessor's.
    pub parse_seq: u64,
    /// What the session had parsed: the metadata, diagnostics, fingerprints.
    pub snapshot: Arc<Snapshot>,
    /// It rendered without color: the metadata proto, the diagnostics as a
    /// tool is told them, the policy report.
    pub plain: Arc<ParseOutput>,
    /// The config values, for each target a run of the checkout resolves
    /// them for.
    configs: Vec<(Target, Arc<Resolution>)>,
    /// What writing the generated clients warned of, on a clean parse.
    pub clients_warnings: Arc<Vec<String>>,
    /// The paths whose change this revision took in (absolute), and whether
    /// the app was scanned again for changes that were missed. Empty for the
    /// seed.
    pub paths: Vec<PathBuf>,
    pub rescan: bool,
}

impl Revision {
    /// Whether the source has no files at all: nothing to run.
    pub fn is_empty(&self) -> bool {
        self.snapshot.empty
    }

    /// Why the source does not parse, rendered without color; `None` if it
    /// does.
    pub fn error_message(&self) -> Option<String> {
        (self.plain.error_count > 0).then(|| self.plain.error_message())
    }

    /// Color only affects diagnostics and policy findings. A run can
    /// always use the metadata published with this revision.
    pub(crate) fn render(&self, app_root: &Path, color: bool) -> ParseOutput {
        if !color || self.snapshot.files.is_empty() {
            return (*self.plain).clone();
        }
        render_with_meta(
            &self.snapshot.output,
            self.snapshot.files.clone(),
            app_root,
            true,
            self.plain.meta.clone(),
        )
    }

    /// The app's metadata proto.
    pub fn meta(&self) -> &encore_parser::AppProto {
        &self.plain.meta
    }

    /// The config values for `target`, if they are among those resolved.
    pub fn configs(&self, target: &Target) -> Option<&Arc<Resolution>> {
        self.configs
            .iter()
            .find(|(t, _)| t == target)
            .map(|(_, resolution)| resolution)
    }

    /// What the app's `.env` files set for a process of the app that is no
    /// service's ([`encore_parser::dotenv::environment`]): their values but
    /// those reading a secret, which no such process is given.
    pub fn dotenv(&self) -> BTreeMap<String, String> {
        let dotenv =
            encore_parser::dotenv::environment(&self.snapshot.output.metadata.dotenv, None);
        crate::daemon::resolve_dotenv(None, None, dotenv, None).0
    }
}

/// What a follower is handed: what was published since it last looked.
pub enum Event {
    Revision(Arc<Revision>),
    /// `secrets.user.toml` changed: a running service may be behind on a
    /// secret's value.
    Secrets,
}

/// What a follower has not taken yet, taken together.
#[derive(Default)]
pub struct Update {
    /// The latest revision published, if any was.
    pub revision: Option<Arc<Revision>>,
    /// Whether a parse is among them, rather than only config files taken in.
    pub reparsed: bool,
    /// The paths the revisions took in, and whether any rescanned.
    pub paths: Vec<PathBuf>,
    pub rescan: bool,
    /// Whether a secret's value may have changed.
    pub secrets: bool,
}

/// What [`Parse::start`] starts.
pub struct Options {
    /// Whether the checkout's source is watched. A parse that is not only
    /// learns of a change from [`Parse::changed`].
    pub watch: bool,
    /// How long it is kept once nothing follows it and nothing has read it.
    pub idle: Duration,
    /// Ends it, as the daemon shuts down.
    pub shutdown: CancellationToken,
}

/// A checkout's parse. See the module docs.
pub struct Parse {
    app_root: PathBuf,
    ctrl: mpsc::Sender<Request>,
    shared: Mutex<Shared>,
    /// Cancelled once the parse has ended.
    done: CancellationToken,
    /// Why it ended before it could parse, if it did.
    failure: OnceLock<String>,
}

/// What the parse's task and its handles share.
struct Shared {
    /// The latest revision published; `None` until the seed is.
    current: Option<Arc<Revision>>,
    followers: BTreeMap<u64, Slot>,
    next_follower: u64,
    /// When it was last read, or last let go of by a follower.
    last_used: Instant,
    /// Set as it ends: nothing follows it from then on.
    closed: bool,
}

impl Shared {
    fn eager(&self) -> bool {
        self.followers.values().any(|f| f.eager)
    }

    fn send(&mut self, event: impl Fn() -> Event) {
        for slot in self.followers.values() {
            let _ = slot.tx.send(event());
        }
    }
}

/// A follower, as the parse knows it.
struct Slot {
    tx: mpsc::UnboundedSender<Event>,
    eager: bool,
}

/// What a handle asks of the parse's task.
enum Request {
    /// Read the session, caught up with the source, fenced.
    Read(SessionRead),
    /// Parse what was noted, replying once that is published.
    CatchUp(oneshot::Sender<()>),
    /// Take in a batch of changes as the watcher would deliver it.
    Changed(ChangeBatch, oneshot::Sender<()>),
    /// Parse these paths now, whoever follows.
    Reparse(Vec<PathBuf>, oneshot::Sender<()>),
    /// Add an overlay (`true`) or take one away, and parse.
    Overlay(PathBuf, bool, oneshot::Sender<()>),
    /// Stop the file watcher, as a watcher that fails does.
    #[cfg(test)]
    StopWatcher(oneshot::Sender<()>),
}

impl Parse {
    /// Starts the parse of the checkout at `app_root`: seeds it on a task of
    /// its own, then watches the source if `options` say so. Returns at once;
    /// what reads or follows it waits for the seed.
    pub fn start(app_root: PathBuf, options: Options) -> Arc<Self> {
        let (ctrl, ctrl_rx) = mpsc::channel(32);
        let parse = Arc::new(Self {
            app_root,
            ctrl,
            shared: Mutex::new(Shared {
                current: None,
                followers: BTreeMap::new(),
                next_follower: 0,
                last_used: Instant::now(),
                closed: false,
            }),
            done: CancellationToken::new(),
            failure: OnceLock::new(),
        });
        let task = Task {
            parse: parse.clone(),
            session: None,
            idle: options.idle,
            filter_tx: None,
            pending: BTreeSet::new(),
            pending_rescan: false,
            fenced: Vec::new(),
            fence_written: 0,
            fence_seen: 0,
            seq: 0,
            parse_seq: 0,
            cancel: options.shutdown.child_token(),
        };
        tokio::spawn(task.drive(ctrl_rx, options.watch, options.shutdown));
        parse
    }

    /// The checkout's app root.
    pub fn app_root(&self) -> &Path {
        &self.app_root
    }

    /// Whether the parse has ended, or is ending: nothing can follow it.
    pub fn is_closed(&self) -> bool {
        self.done.is_cancelled() || self.shared().closed
    }

    /// Cancelled once the parse has ended.
    pub fn done(&self) -> &CancellationToken {
        &self.done
    }

    /// Why the parse ended, for one that has.
    pub fn why_ended(&self) -> String {
        self.failure
            .get()
            .cloned()
            .unwrap_or_else(|| format!("parsing {} ended unexpectedly", self.app_root.display()))
    }

    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().expect("parse state poisoned")
    }

    /// Notes that the parse was used, which keeps it.
    pub fn touch(&self) {
        self.shared().last_used = Instant::now();
    }

    /// Notes that the parse is about to be read, unless it is ending: `true`
    /// if it is not, and so will answer a read made now.
    pub fn claim(&self) -> bool {
        let mut shared = self.shared();
        if shared.closed {
            return false;
        }
        shared.last_used = Instant::now();
        true
    }

    /// The latest revision published, if the seed has been.
    pub fn current(&self) -> Option<Arc<Revision>> {
        self.shared().current.clone()
    }

    /// Follows the parse: every revision from the current one on is handed
    /// to the follower. `None` if the parse has ended.
    pub fn follow(self: &Arc<Self>) -> Option<Follower> {
        let mut shared = self.shared();
        if shared.closed {
            return None;
        }
        let id = shared.next_follower;
        shared.next_follower += 1;
        let (tx, rx) = mpsc::unbounded_channel();
        if let Some(current) = &shared.current {
            let _ = tx.send(Event::Revision(current.clone()));
        }
        shared.followers.insert(id, Slot { tx, eager: false });
        Some(Follower {
            parse: self.clone(),
            id,
            rx,
            eager: false,
            parse_seq: 0,
        })
    }

    /// Runs `read` on the parse session, caught up with the source as it is
    /// when asked: a change the watcher has not delivered yet is waited for
    /// (a moment at most). `read` runs on the parse's own task, so it should
    /// take what it needs and leave. `None` if the parse has ended.
    pub async fn read<T: Send + 'static>(
        &self,
        read: impl FnOnce(&ParseSession) -> T + Send + 'static,
    ) -> Option<T> {
        if !self.claim() {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        let read: SessionRead = Box::new(move |session| {
            let _ = tx.send(read(session));
        });
        self.ctrl.send(Request::Read(read)).await.ok()?;
        rx.await.ok()
    }

    /// The latest revision, caught up with the source as [`read`](Self::read)
    /// is. `None` if the parse has ended.
    pub async fn sync(&self) -> Option<Arc<Revision>> {
        self.read(|_| ()).await?;
        self.current()
    }

    /// Parses what changed while nothing needed it, if anything did,
    /// returning once that is published. Not fenced: what the watcher has
    /// not delivered yet waits for it.
    #[cfg(test)]
    async fn stop_watcher(&self) {
        let (tx, rx) = oneshot::channel();
        if self.ctrl.send(Request::StopWatcher(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    pub async fn catch_up(&self) {
        let (tx, rx) = oneshot::channel();
        if self.ctrl.send(Request::CatchUp(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// Takes in changed paths as the watcher would: something of the
    /// daemon's own wrote them (a config file `encore config set` edited, a
    /// service `service_create` wrote), and what is asked next must see
    /// them, however their root is spelled ([`spelled`](Self::spelled)).
    /// Returns once they are taken in.
    pub async fn changed(&self, mut batch: ChangeBatch) {
        batch.paths = self.spelled(batch.paths);
        let (tx, rx) = oneshot::channel();
        if self.ctrl.send(Request::Changed(batch, tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// Adds `dir` to the parse as an overlay
    /// ([`ParseSession::set_overlays`]), or takes it away, and parses,
    /// returning once that is published: a directory the walk does not
    /// reach whose suite a run of the daemon's own runs, such as a one-off
    /// test an agent wrote. Its problems are kept apart from the app's
    /// ([`ParseOutput::overlays`](super::ParseOutput::overlays)). The
    /// watcher does not see it: what is in it is taken as it is when it is
    /// added.
    pub async fn overlay(&self, dir: PathBuf, add: bool) {
        let (tx, rx) = oneshot::channel();
        if self.ctrl.send(Request::Overlay(dir, add, tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// Parses `paths` now, whoever follows, returning once that is
    /// published.
    pub async fn reparse(&self, paths: Vec<PathBuf>) {
        let paths = self.spelled(paths);
        let (tx, rx) = oneshot::channel();
        if self.ctrl.send(Request::Reparse(paths, tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    /// `paths` spelled from the parse's root, as the session and the
    /// watcher spell the app's files. Whoever hands paths in may have
    /// reached the root another way: through a symlink, or on Windows by
    /// its 8.3 short name (`RUNNER~1`), in another case or with a `\\?\`
    /// prefix. Spelled so, a path is none of the app's files to the session,
    /// and the change would wait for the watcher. A path already spelled from
    /// the root, or that does not lead under it, is kept as given.
    fn spelled(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
        if paths.iter().all(|p| p.starts_with(&self.app_root)) {
            return paths;
        }
        let Ok(real_root) = encore_lib::paths::canonicalize(&self.app_root) else {
            return paths;
        };
        paths
            .into_iter()
            .map(|path| match path.starts_with(&self.app_root) {
                true => path,
                false => respelled(&self.app_root, &real_root, &path).unwrap_or(path),
            })
            .collect()
    }
}

/// `path` spelled from `root`, whose canonical form is `real_root`, if it
/// leads under it. A path that is gone (deleted, or moved away) is its
/// nearest parent that is there, so spelled, and the rest of it as given.
fn respelled(root: &Path, real_root: &Path, path: &Path) -> Option<PathBuf> {
    let mut there = path;
    let mut rest = Vec::new();
    let real = loop {
        match encore_lib::paths::canonicalize(there) {
            Ok(real) => break real,
            Err(_) => {
                rest.push(there.file_name()?);
                there = there.parent()?;
            }
        }
    };
    let mut spelled = root.to_path_buf();
    for part in real
        .strip_prefix(real_root)
        .ok()?
        .iter()
        .chain(rest.into_iter().rev())
    {
        spelled.push(part);
    }
    Some(spelled)
}

/// A run's hold on a [`Parse`]: it is kept while held, and the follower is
/// handed what it publishes. Dropping it lets go.
pub struct Follower {
    parse: Arc<Parse>,
    id: u64,
    rx: mpsc::UnboundedReceiver<Event>,
    eager: bool,
    /// The last parse taken.
    parse_seq: u64,
}

impl Follower {
    pub fn parse(&self) -> &Arc<Parse> {
        &self.parse
    }

    /// Says whether this follower wants a change parsed at once (a run with
    /// a client attached), or can wait for someone to need it.
    pub fn set_eager(&mut self, eager: bool) {
        if self.eager == eager {
            return;
        }
        self.eager = eager;
        if let Some(slot) = self.parse.shared().followers.get_mut(&self.id) {
            slot.eager = eager;
        }
    }

    /// What was published since the follower last looked, if anything was.
    pub fn try_next(&mut self) -> Option<Update> {
        let first = self.rx.try_recv().ok()?;
        Some(self.take(first))
    }

    /// Waits for something to be published, then takes everything that has
    /// been. `None` once the parse has ended.
    pub async fn next(&mut self) -> Option<Update> {
        let first = self.rx.recv().await?;
        Some(self.take(first))
    }

    fn take(&mut self, first: Event) -> Update {
        let mut update = Update::default();
        let mut event = Some(first);
        while let Some(next) = event.take().or_else(|| self.rx.try_recv().ok()) {
            match next {
                Event::Secrets => update.secrets = true,
                Event::Revision(revision) => {
                    if revision.parse_seq > self.parse_seq {
                        self.parse_seq = revision.parse_seq;
                        update.reparsed = true;
                    }
                    update.paths.extend(revision.paths.iter().cloned());
                    update.rescan |= revision.rescan;
                    update.revision = Some(revision);
                }
            }
        }
        update.paths.sort();
        update.paths.dedup();
        update
    }
}

impl Drop for Follower {
    fn drop(&mut self) {
        let mut shared = self.parse.shared();
        shared.followers.remove(&self.id);
        shared.last_used = Instant::now();
    }
}

/// A [`SessionRead`] waiting for its fence.
struct FencedRead {
    token: u64,
    deadline: tokio::time::Instant,
    read: SessionRead,
}

/// What one parse produced, before it is published.
struct Parts {
    snapshot: Snapshot,
    plain: ParseOutput,
    configs: Vec<(Target, Arc<Resolution>)>,
    clients_warnings: Vec<String>,
    filter: WatchFilter,
}

impl Parts {
    /// What `session` has parsed. Blocking: it generates and writes the
    /// clients of a clean parse.
    fn of(session: &ParseSession, app_root: &Path) -> Self {
        let mut snapshot = Snapshot::of(session);
        // Generated clients are written before any service is built from
        // them; a broken parse, or a client that cannot be generated (which
        // is then one of its problems), keeps the last good ones on disk.
        let generated = crate::daemon::clients::generate(&mut snapshot);
        let plain = render_with_meta(
            &snapshot.output,
            snapshot.files.clone(),
            app_root,
            false,
            session.shared_app_proto(),
        );
        let clients_warnings = match generated {
            Some(generated) => crate::daemon::clients::sync(&snapshot.output, &generated).warnings,
            None => Vec::new(),
        };
        Self {
            plain,
            configs: configs_of(session),
            clients_warnings,
            filter: session.watch_filter(),
            snapshot,
        }
    }
}

/// The config values for every target a run of a checkout resolves them
/// for: a run's and a test session's.
fn configs_of(session: &ParseSession) -> Vec<(Target, Arc<Resolution>)> {
    [
        crate::daemon::config::run_target(),
        crate::daemon::config::test_target(),
    ]
    .into_iter()
    .map(|target| {
        let resolution = session.shared_config_values(&target);
        (target, resolution)
    })
    .collect()
}

/// The parse's own task: the one writer of its session.
struct Task {
    parse: Arc<Parse>,
    /// `None` only until the seed is done, and while a parse has it on the
    /// blocking pool.
    session: Option<ParseSession>,
    idle: Duration,
    /// Publishes the current [`WatchFilter`] to the watcher.
    filter_tx: Option<watch::Sender<Arc<WatchFilter>>>,
    /// Paths that changed while no follower wanted them parsed.
    pending: BTreeSet<PathBuf>,
    /// Whether changes were missed, or more were noted than
    /// [`PENDING_CHANGES`]: the app is scanned again in place of parsing
    /// `pending`.
    pending_rescan: bool,
    /// Reads waiting for the watcher to report their fence.
    fenced: Vec<FencedRead>,
    fence_written: u64,
    fence_seen: u64,
    seq: u64,
    parse_seq: u64,
    /// Stops the watcher.
    cancel: CancellationToken,
}

impl Task {
    async fn drive(
        mut self,
        mut ctrl: mpsc::Receiver<Request>,
        watching: bool,
        shutdown: CancellationToken,
    ) {
        if let Err(why) = self.seed().await {
            tracing::warn!(app_root = %self.parse.app_root.display(), "{why}");
            let _ = self.parse.failure.set(why);
            self.close();
            return;
        }
        let mut changes = match watching {
            true => Some(self.start_watcher().await),
            false => None,
        };
        let check = (self.idle / 4)
            .min(ROOT_CHECK)
            .max(Duration::from_millis(100));
        let mut ticker = tokio::time::interval(check);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut missing_since: Option<Instant> = None;
        // When to start the watcher again, after it stopped, and how long to
        // wait the next time it does.
        let mut rewatch: Option<tokio::time::Instant> = None;
        let mut rewatch_after = REWATCH_MIN;
        let mut deferred = None;
        let mut fence_failed = false;
        loop {
            // On macOS, coalescing even small bursts can delay watcher
            // delivery. Share a fence only under load, with several reads
            // both in flight and queued. A scan is worth sharing at once.
            let batch_reads =
                (self.fenced.len() >= 3 && ctrl.len() >= 3) || fence_failed || changes.is_none();
            tokio::select! {
                _ = shutdown.cancelled() => break,
                batch = recv_changes(&mut changes) => match batch {
                    Some(batch) => {
                        rewatch_after = REWATCH_MIN;
                        let fence = batch.fence;
                        self.changed(batch).await;
                        if let Some(token) = fence {
                            self.fence_seen = self.fence_seen.max(token);
                            self.release_fenced(false).await;
                        }
                    }
                    // The watcher stopped: no fence will be reported now, and
                    // what changes meanwhile is not reported at all. It is
                    // started again, and the app scanned for what it missed;
                    // until then a read scans first.
                    None => {
                        changes = None;
                        self.release_fenced(true).await;
                        if !self.cancel.is_cancelled() && !shutdown.is_cancelled() {
                            tracing::warn!(
                                app_root = %self.parse.app_root.display(),
                                retry_in = ?rewatch_after,
                                "file watcher stopped; starting it again"
                            );
                            rewatch = Some(tokio::time::Instant::now() + rewatch_after);
                            rewatch_after = (rewatch_after * 2).min(REWATCH_MAX);
                        }
                    }
                },
                _ = until(rewatch) => {
                    rewatch = None;
                    changes = Some(self.start_watcher().await);
                    self.changed(ChangeBatch {
                        rescan: true,
                        ..Default::default()
                    })
                    .await;
                }
                _ = fence_deadline(&self.fenced) => self.release_fenced(false).await,
                request = recv_request(&mut ctrl, &mut deferred, batch_reads) => match request {
                    Some(Request::Read(read)) => {
                        // A watcher that stopped reports nothing: what changed
                        // since is found by scanning.
                        if watching && changes.is_none() {
                            self.note_pending(Vec::new(), true);
                        }
                        fence_failed = !self.read(read, changes.is_some()).await;
                    }
                    Some(Request::CatchUp(reply)) => {
                        self.catch_up().await;
                        let _ = reply.send(());
                    }
                    Some(Request::Changed(batch, reply)) => {
                        self.changed(batch).await;
                        let _ = reply.send(());
                    }
                    Some(Request::Reparse(paths, reply)) => {
                        self.reparse(paths, false).await;
                        let _ = reply.send(());
                    }
                    Some(Request::Overlay(dir, add, reply)) => {
                        // What was noted before is parsed with it.
                        self.catch_up().await;
                        self.overlay(dir, add).await;
                        let _ = reply.send(());
                    }
                    // A channel nothing sends on: the watcher's end, as the
                    // loop sees it next.
                    #[cfg(test)]
                    Some(Request::StopWatcher(reply)) => {
                        changes = Some(mpsc::channel(1).1);
                        let _ = reply.send(());
                    }
                    None => break,
                },
                _ = ticker.tick() => {
                    if self.expired(&mut missing_since) {
                        tracing::debug!(app_root = %self.parse.app_root.display(), "closing idle parse");
                        break;
                    }
                }
            }
            if self.session.is_none() {
                // A parse panicked and took the session with it.
                break;
            }
        }
        self.close();
    }

    /// Seeds the session and publishes the first revision.
    async fn seed(&mut self) -> Result<(), String> {
        let app_root = self.parse.app_root.clone();
        let (session, parts) = tokio::task::spawn_blocking(move || {
            let session = ParseSession::seed(app_root.clone());
            let parts = Parts::of(&session, &app_root);
            (session, parts)
        })
        .await
        .map_err(|err| format!("parser task panicked: {err}"))?;
        self.session = Some(session);
        self.publish(parts, Vec::new(), false, true);
        Ok(())
    }

    /// Publishes a revision of what was parsed: to every follower, and as
    /// the current one.
    fn publish(&mut self, parts: Parts, paths: Vec<PathBuf>, rescan: bool, reparsed: bool) {
        let Parts {
            snapshot,
            plain,
            configs,
            clients_warnings,
            filter,
        } = parts;
        if let Some(tx) = &self.filter_tx {
            let _ = tx.send(Arc::new(filter));
        }
        self.seq += 1;
        if reparsed {
            self.parse_seq += 1;
        }
        let revision = Arc::new(Revision {
            seq: self.seq,
            parse_seq: self.parse_seq,
            snapshot: Arc::new(snapshot),
            plain: Arc::new(plain),
            configs,
            clients_warnings: Arc::new(clients_warnings),
            paths,
            rescan,
        });
        self.send(revision);
    }

    fn send(&self, revision: Arc<Revision>) {
        let mut shared = self.parse.shared();
        shared.current = Some(revision.clone());
        shared.send(|| Event::Revision(revision.clone()));
    }

    /// Ends the parse: nothing follows it from here on, and whoever follows
    /// it is told.
    fn close(&mut self) {
        self.cancel.cancel();
        {
            let mut shared = self.parse.shared();
            shared.closed = true;
            // Dropping the senders ends each follower's stream.
            shared.followers.clear();
        }
        self.parse.done.cancel();
    }

    /// Whether the parse has been unused for long enough to end — nothing
    /// follows it, and nothing has read it for a while, or its checkout is
    /// gone — and if so, closed to followers.
    fn expired(&self, missing_since: &mut Option<Instant>) -> bool {
        let gone = match encore_lib::paths::is_app_root(&self.parse.app_root)
            || self.parse.app_root.is_dir()
        {
            true => {
                *missing_since = None;
                false
            }
            false => missing_since.get_or_insert_with(Instant::now).elapsed() >= ROOT_CHECK,
        };
        let mut shared = self.parse.shared();
        if !shared.followers.is_empty() {
            return false;
        }
        if gone || shared.last_used.elapsed() >= self.idle {
            shared.closed = true;
            return true;
        }
        false
    }

    /// Starts the file watcher, publishing the session's [`WatchFilter`].
    async fn start_watcher(&mut self) -> mpsc::Receiver<ChangeBatch> {
        let filter = self
            .session
            .as_ref()
            .map(|s| s.watch_filter())
            .unwrap_or_else(|| WatchFilter::new("", &[], &WatchSet::default()));
        let (filter_tx, filter_rx) = watch::channel(Arc::new(filter));
        self.filter_tx = Some(filter_tx);
        spawn_watcher(
            self.parse.app_root.clone(),
            filter_rx,
            FENCE,
            self.cancel.clone(),
        )
        .await
    }

    /// Takes in a batch of changes. A secret's change is told to every
    /// follower; config files are taken in at once, without a parse; the
    /// rest is parsed at once if a follower wants that, else noted for
    /// [`catch_up`](Self::catch_up).
    async fn changed(&mut self, batch: ChangeBatch) {
        if batch.secrets {
            self.parse.shared().send(|| Event::Secrets);
        }
        let (configs, paths): (Vec<PathBuf>, Vec<PathBuf>) = batch
            .paths
            .into_iter()
            .partition(|p| encore_appconfig::files::is_config_file(p));
        if !configs.is_empty() {
            self.apply_config_changes(configs).await;
        }
        if paths.is_empty() && !batch.rescan {
            return;
        }
        if !self.parse.shared().eager() {
            self.note_pending(paths, batch.rescan);
            return;
        }
        // What was noted before goes with it.
        let mut all: Vec<PathBuf> = std::mem::take(&mut self.pending).into_iter().collect();
        all.extend(paths);
        let rescan = std::mem::take(&mut self.pending_rescan) || batch.rescan;
        self.reparse(all, rescan).await;
    }

    /// Records changes for [`catch_up`](Self::catch_up). Once changes were
    /// missed, or more paths changed than [`PENDING_CHANGES`], a rescan is
    /// recorded instead, which finds them all: what waits for someone who may
    /// never come stays small.
    fn note_pending(&mut self, paths: Vec<PathBuf>, rescan: bool) {
        if !self.pending_rescan {
            self.pending.extend(paths);
            self.pending_rescan = rescan || self.pending.len() > PENDING_CHANGES;
        }
        if self.pending_rescan {
            self.pending.clear();
        }
    }

    /// Parses what was noted, if anything was.
    async fn catch_up(&mut self) {
        if self.pending.is_empty() && !self.pending_rescan {
            return;
        }
        let paths = std::mem::take(&mut self.pending).into_iter().collect();
        let rescan = std::mem::take(&mut self.pending_rescan);
        self.reparse(paths, rescan).await;
    }

    /// Re-parses incrementally — `paths`, or the whole app again if
    /// `rescan` — and publishes what that found. Nothing is published if
    /// nothing changed: a change taken in already, as one the daemon wrote is
    /// when the watcher then reports it, or a file saved as it was.
    async fn reparse(&mut self, paths: Vec<PathBuf>, rescan: bool) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        let app_root = self.parse.app_root.clone();
        let changed = paths.clone();
        let result = tokio::task::spawn_blocking(move || {
            // Missed changes are found by walking the app again; the paths
            // known are among what that reads.
            let changed = match rescan {
                true => session.rescan(),
                false => session.apply_changes(&changed),
            };
            let parts = changed.then(|| Parts::of(&session, &app_root));
            (session, parts)
        })
        .await;
        match result {
            Ok((session, parts)) => {
                self.session = Some(session);
                if let Some(parts) = parts {
                    self.publish(parts, paths, rescan, true);
                }
            }
            // The session went with the task that panicked: the parse ends,
            // and its followers go on with the last revision they took. The
            // next to read the checkout parses it afresh.
            Err(err) => {
                let why = format!("re-parse failed: {err}");
                tracing::error!(app_root = %self.parse.app_root.display(), "{why}");
                let _ = self.parse.failure.set(why);
            }
        }
    }

    /// Adds the overlay `dir`, or takes it away, and publishes what the
    /// session then finds.
    async fn overlay(&mut self, dir: PathBuf, add: bool) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        let app_root = self.parse.app_root.clone();
        let path = dir.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut overlays = session.overlays().clone();
            match add {
                true => overlays.insert(dir),
                false => overlays.remove(&dir),
            };
            session.set_overlays(overlays);
            let parts = Parts::of(&session, &app_root);
            (session, parts)
        })
        .await;
        match result {
            Ok((session, parts)) => {
                self.session = Some(session);
                self.publish(parts, vec![path], false, true);
            }
            Err(err) => {
                let why = format!("re-parse failed: {err}");
                tracing::error!(app_root = %self.parse.app_root.display(), "{why}");
                let _ = self.parse.failure.set(why);
            }
        }
    }

    /// Takes in changed config files: the session reads them again, and a
    /// revision with what they now resolve to is published, if they changed.
    /// A file used only for config values needs no new parse.
    async fn apply_config_changes(&mut self, paths: Vec<PathBuf>) {
        // A config file can double as an embedded asset or API spec.
        // Keep the published fingerprint and metadata current in that case.
        if self
            .session
            .as_ref()
            .is_some_and(|session| paths.iter().any(|p| session.config_affects_parse(p)))
        {
            self.reparse(paths, false).await;
            return;
        }
        let Some(mut session) = self.session.take() else {
            return;
        };
        let changed = paths.clone();
        let result = tokio::task::spawn_blocking(move || {
            let changed = session.apply_changes(&changed);
            let configs = changed.then(|| configs_of(&session));
            (session, configs)
        })
        .await;
        let (session, configs) = match result {
            Ok(parts) => parts,
            Err(err) => {
                let why = format!("re-reading config files failed: {err}");
                tracing::error!(app_root = %self.parse.app_root.display(), "{why}");
                let _ = self.parse.failure.set(why);
                return;
            }
        };
        self.session = Some(session);
        let (Some(configs), Some(current)) = (configs, self.parse.current()) else {
            return;
        };
        self.seq += 1;
        let revision = Arc::new(Revision {
            seq: self.seq,
            parse_seq: current.parse_seq,
            snapshot: current.snapshot.clone(),
            plain: current.plain.clone(),
            configs,
            clients_warnings: Arc::new(Vec::new()),
            paths,
            rescan: false,
        });
        self.send(revision);
    }

    /// Answers `read` with the session as the source is now. Changes the
    /// watcher has not delivered yet would be missed by a read made at once
    /// — a file saved the moment before `encore test` — so a parse that is
    /// `watching` writes a fence and answers once the watcher reports it (or
    /// [`FENCE_WAIT`] has passed). One that is not has no later word on the
    /// source than what it has. Returns whether a fence was written.
    async fn read(&mut self, read: SessionRead, watching: bool) -> bool {
        let token = self.fence_written + 1;
        let app_root = self.parse.app_root.clone();
        let written = watching
            && tokio::task::spawn_blocking(move || write_fence(&app_root, FENCE, token))
                .await
                .unwrap_or(false);
        if !written {
            if watching {
                self.note_pending(Vec::new(), true);
            }
            self.catch_up().await;
            if let Some(session) = &self.session {
                read(session);
            }
            return false;
        }
        self.fence_written = token;
        self.fenced.push(FencedRead {
            token,
            deadline: tokio::time::Instant::now() + FENCE_WAIT,
            read,
        });
        true
    }

    /// Answers the reads whose fence the watcher has reported, or that have
    /// waited for it long enough; every one that waits, if `all`.
    async fn release_fenced(&mut self, all: bool) {
        let now = tokio::time::Instant::now();
        let seen = self.fence_seen;
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.fenced)
            .into_iter()
            .partition(|f| all || f.token <= seen || f.deadline <= now);
        self.fenced = waiting;
        if ready.is_empty() {
            return;
        }
        // A missing acknowledgement cannot establish that all preceding edits arrived.
        if ready.iter().any(|f| f.token > seen) {
            self.note_pending(Vec::new(), true);
        }
        self.catch_up().await;
        let Some(session) = &self.session else {
            return;
        };
        for fenced in ready {
            (fenced.read)(session);
        }
    }
}

/// Consecutive reads already waiting on the channel can share the next
/// fence (or the scan if the fence fails). Never join a read to a fence
/// already written: it could miss an edit made between the two.
async fn recv_request(
    ctrl: &mut mpsc::Receiver<Request>,
    deferred: &mut Option<Request>,
    batch_reads: bool,
) -> Option<Request> {
    if let Some(request) = deferred.take() {
        return Some(request);
    }
    let request = ctrl.recv().await?;
    if !batch_reads {
        return Some(request);
    }
    let Request::Read(first) = request else {
        return Some(request);
    };

    // Bound the batch to the current queue. Stop at the first non-read
    // and handle it next, before any reads on its far side.
    let mut more = Vec::new();
    for _ in 0..ctrl.len() {
        match ctrl.try_recv() {
            Ok(Request::Read(read)) => more.push(read),
            Ok(other) => {
                *deferred = Some(other);
                break;
            }
            Err(_) => break,
        }
    }
    if more.is_empty() {
        return Some(Request::Read(first));
    }
    Some(Request::Read(Box::new(move |session| {
        first(session);
        for read in more {
            read(session);
        }
    })))
}

/// When the earliest of `fenced` stops waiting for its fence; never when
/// nothing waits.
fn fence_deadline(fenced: &[FencedRead]) -> impl std::future::Future<Output = ()> + use<> {
    let deadline = fenced.iter().map(|f| f.deadline).min();
    async move {
        match deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    }
}

/// The next batch from the watcher, or never when there is none (`rx` is
/// `None`); `None` once it has stopped.
/// Waits until `at`, or forever without one.
async fn until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn recv_changes(rx: &mut Option<mpsc::Receiver<ChangeBatch>>) -> Option<ChangeBatch> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An app with one bucket, in a directory of its own, and its one file.
    fn app() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.ts");
        std::fs::write(
            &file,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"uploads\");\n",
        )
        .unwrap();
        (dir, file)
    }

    fn start(dir: &Path, idle: Duration) -> Arc<Parse> {
        Parse::start(
            dir.to_path_buf(),
            Options {
                watch: false,
                idle,
                shutdown: CancellationToken::new(),
            },
        )
    }

    /// The buckets the revision's metadata declares.
    fn buckets(revision: &Revision) -> usize {
        revision
            .meta()
            .data
            .resources
            .as_ref()
            .map_or(0, |r| r.buckets.len())
    }

    #[tokio::test]
    async fn reuse_metadata_until_a_declaration_or_its_position_changes() {
        let (dir, file) = app();
        let parse = start(dir.path(), Duration::from_secs(60));
        let first = parse.sync().await.unwrap();
        let source = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, format!("{source}const x = 1;\n")).unwrap();
        parse.reparse(vec![file.clone()]).await;
        let edited = parse.current().unwrap();
        assert_eq!(edited.parse_seq, first.parse_seq + 1);
        assert!(Arc::ptr_eq(&first.plain.meta, &edited.plain.meta));

        std::fs::write(&file, format!("\n{source}")).unwrap();
        parse.reparse(vec![file.clone()]).await;
        let moved = parse.current().unwrap();
        assert_eq!(
            edited.snapshot.output.metadata,
            moved.snapshot.output.metadata
        );
        assert_ne!(edited.meta(), moved.meta());
        assert_eq!(buckets(&moved), 1);

        std::fs::write(&file, "").unwrap();
        parse.reparse(vec![file]).await;
        assert_eq!(buckets(&parse.current().unwrap()), 0);
        assert_eq!(buckets(&first), 1);
    }

    async fn closed_within(parse: &Parse, within: Duration) -> bool {
        tokio::time::timeout(within, parse.done().cancelled())
            .await
            .is_ok()
    }

    /// A parse nothing follows ends once nothing has read it for its idle
    /// time; one that is followed is kept, and ends that long after its
    /// last follower let go.
    #[tokio::test]
    async fn a_parse_is_kept_while_followed_and_ends_once_idle() {
        let (dir, _) = app();
        let idle = Duration::from_millis(400);

        let unused = start(dir.path(), idle);
        assert!(unused.sync().await.is_some());
        assert!(closed_within(&unused, Duration::from_secs(5)).await);
        assert!(
            unused.follow().is_none(),
            "an ended parse is followed by nothing"
        );
        assert!(unused.read(|_| ()).await.is_none());

        let followed = start(dir.path(), idle);
        let follower = followed.follow().unwrap();
        assert!(
            !closed_within(&followed, idle * 4).await,
            "ended while followed"
        );
        // Read now and then, it is kept too.
        drop(follower);
        for _ in 0..4 {
            tokio::time::sleep(idle / 2).await;
            assert!(followed.read(|_| ()).await.is_some(), "ended while read");
        }
        assert!(closed_within(&followed, Duration::from_secs(5)).await);
    }

    /// A change is parsed at once while a follower wants that, and only
    /// noted while none does: the next to need it parses it, once, however
    /// many changes there were.
    #[tokio::test]
    async fn a_change_is_parsed_when_someone_needs_it() {
        let (dir, file) = app();
        let parse = start(dir.path(), Duration::from_secs(60));
        let mut follower = parse.follow().unwrap();
        let first = follower.next().await.unwrap();
        assert!(first.reparsed);
        let first = first.revision.unwrap();
        assert_eq!((first.parse_seq, buckets(&first)), (1, 1));

        // Nobody wants it now: noted.
        for n in 2..=3 {
            let mut text = std::fs::read_to_string(&file).unwrap();
            text.push_str(&format!("export const b{n} = new Bucket(\"more{n}\");\n"));
            std::fs::write(&file, text).unwrap();
            parse
                .changed(ChangeBatch {
                    paths: vec![file.clone()],
                    ..Default::default()
                })
                .await;
        }
        assert!(follower.try_next().is_none(), "parsed for nobody");
        assert_eq!(parse.current().unwrap().parse_seq, 1);

        // A read needs it: parsed, once, and handed to the follower with
        // the paths it took in.
        let seen = parse.read(|s| s.output().metadata.resources.len()).await;
        assert_eq!(seen, Some(3));
        let update = follower.try_next().expect("the follower is handed it");
        assert!(update.reparsed);
        assert_eq!(update.paths, std::slice::from_ref(&file));
        let revision = update.revision.unwrap();
        assert_eq!((revision.parse_seq, buckets(&revision)), (2, 3));

        // A follower that wants changes parsed has them parsed as they come.
        follower.set_eager(true);
        std::fs::write(
            &file,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"uploads\");\n",
        )
        .unwrap();
        parse
            .changed(ChangeBatch {
                paths: vec![file.clone()],
                ..Default::default()
            })
            .await;
        let revision = follower.try_next().unwrap().revision.unwrap();
        assert_eq!((revision.parse_seq, buckets(&revision)), (3, 1));
    }

    #[tokio::test]
    async fn revisions_share_configs_until_their_inputs_change() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("encore.app.json"), "{}").unwrap();
        std::fs::write(
            root.join("encore.service.json"),
            r#"{"name":"shop","lang":"typescript"}"#,
        )
        .unwrap();
        let source = root.join("settings.ts");
        let text = r#"import { config } from "@encore.dev/sdk/config";
            interface Settings { limit: number }
            export const settings = config<Settings>("settings");"#;
        std::fs::write(&source, text).unwrap();
        let config = root.join("settings.config.json");
        std::fs::write(&config, r#"{"limit":1}"#).unwrap();

        let parse = start(root, Duration::from_secs(60));
        let first = parse.sync().await.unwrap();
        std::fs::write(&source, format!("{text}\nexport const x = 1;")).unwrap();
        parse
            .changed(ChangeBatch {
                paths: vec![source],
                ..Default::default()
            })
            .await;
        let edited = parse.sync().await.unwrap();
        assert!(edited.parse_seq > first.parse_seq);
        std::fs::write(&config, r#"{"limit":2}"#).unwrap();
        parse
            .changed(ChangeBatch {
                paths: vec![config],
                ..Default::default()
            })
            .await;
        let changed = parse.sync().await.unwrap();
        assert_eq!(changed.parse_seq, edited.parse_seq);
        for target in [
            crate::daemon::config::run_target(),
            crate::daemon::config::test_target(),
        ] {
            let original = first.configs(&target).unwrap();
            assert!(Arc::ptr_eq(original, edited.configs(&target).unwrap()));
            assert_eq!(original.configs[0].value["limit"], 1);
            assert_eq!(
                changed.configs(&target).unwrap().configs[0].value["limit"],
                2
            );
        }
    }

    #[tokio::test]
    async fn an_embedded_config_updates_the_published_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("go.mod"), "module example.com/shop\n\ngo 1.22\n").unwrap();
        std::fs::write(
            root.join("encore.service.json"),
            r#"{"name":"shop","lang":"go"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app.go"),
            "package shop\nimport _ \"embed\"\n//go:embed site.config.json\nvar config string\n",
        )
        .unwrap();
        let config = root.join("site.config.json");
        std::fs::write(&config, "{}").unwrap();
        let parse = start(root, Duration::from_secs(60));
        let before = parse.sync().await.unwrap();
        std::fs::write(&config, r#"{"region":"eu"}"#).unwrap();
        parse
            .changed(ChangeBatch {
                paths: vec![config],
                ..Default::default()
            })
            .await;
        let after = parse.sync().await.unwrap();
        assert_ne!(
            before.snapshot.output.content_identity(),
            after.snapshot.output.content_identity()
        );
    }

    #[tokio::test]
    async fn queued_reads_stop_at_the_next_control_request() {
        let (tx, mut ctrl) = mpsc::channel(8);
        let mut deferred = None;
        let (out, mut values) = mpsc::unbounded_channel();
        let send = |n| {
            let out = out.clone();
            tx.try_send(Request::Read(Box::new(move |_| out.send(n).unwrap())))
                .unwrap();
        };
        send(1);
        send(2);
        tx.try_send(Request::CatchUp(oneshot::channel().0)).unwrap();
        send(3);

        let (dir, _) = app();
        let session = ParseSession::seed(dir.path().to_path_buf());
        let Some(Request::Read(read)) = recv_request(&mut ctrl, &mut deferred, true).await else {
            panic!("expected the first two reads");
        };
        read(&session);
        assert_eq!(values.try_recv().unwrap(), 1);
        assert_eq!(values.try_recv().unwrap(), 2);
        assert!(values.try_recv().is_err());
        assert!(matches!(
            recv_request(&mut ctrl, &mut deferred, false).await,
            Some(Request::CatchUp(_))
        ));
        let Some(Request::Read(read)) = recv_request(&mut ctrl, &mut deferred, true).await else {
            panic!("expected the last read");
        };
        read(&session);
        assert_eq!(values.try_recv().unwrap(), 3);
    }

    #[tokio::test]
    async fn concurrent_reads_see_the_edit_before_their_fence() {
        let (dir, file) = app();
        let parse = Parse::start(
            encore_lib::paths::canonicalize(dir.path()).unwrap(),
            Options {
                watch: true,
                idle: Duration::from_secs(60),
                shutdown: CancellationToken::new(),
            },
        );
        assert_eq!(buckets(&parse.sync().await.unwrap()), 1);
        std::fs::write(file, "export const x = 1;\n").unwrap();
        let (a, b, c, d, e, f) = tokio::join!(
            parse.sync(),
            parse.sync(),
            parse.sync(),
            parse.sync(),
            parse.sync(),
            parse.sync()
        );
        for revision in [a, b, c, d, e, f] {
            assert_eq!(buckets(&revision.unwrap()), 0);
        }
    }

    /// A change the daemon wrote, and told the parse of, is parsed once: the
    /// watcher reporting it after, as it does on every platform (and on
    /// Windows maybe more than once, and late), publishes nothing more.
    #[tokio::test]
    async fn a_change_reported_again_is_parsed_once() {
        let (dir, file) = app();
        let parse = Parse::start(
            dir.path().to_path_buf(),
            Options {
                watch: true,
                idle: Duration::from_secs(60),
                shutdown: CancellationToken::new(),
            },
        );
        let mut follower = parse.follow().unwrap();
        follower.set_eager(true);
        assert_eq!(parse.sync().await.unwrap().parse_seq, 1);

        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str("export const b = new Bucket(\"more\");\n");
        std::fs::write(&file, text).unwrap();
        parse
            .changed(ChangeBatch {
                paths: vec![file.clone()],
                ..Default::default()
            })
            .await;
        // Once the read's fence is reported, so is everything before it.
        let revision = parse.sync().await.unwrap();
        assert_eq!((revision.parse_seq, buckets(&revision)), (2, 2));
    }

    /// A watcher that stops is started again, and meanwhile a read scans
    /// the app for what changed.
    #[tokio::test]
    async fn a_watcher_that_stops_is_started_again_and_reads_scan_meanwhile() {
        let (dir, file) = app();
        let parse = Parse::start(
            dir.path().to_path_buf(),
            Options {
                watch: true,
                idle: Duration::from_secs(60),
                shutdown: CancellationToken::new(),
            },
        );
        assert_eq!(buckets(&parse.sync().await.unwrap()), 1);
        let add = |n: usize| {
            let mut text = std::fs::read_to_string(&file).unwrap();
            text.push_str(&format!("export const b{n} = new Bucket(\"more{n}\");\n"));
            std::fs::write(&file, text).unwrap();
        };

        parse.stop_watcher().await;
        add(2);
        assert_eq!(
            buckets(&parse.sync().await.unwrap()),
            2,
            "a read scans while nothing watches"
        );

        // Started again: a change reaches a follower that wants it parsed,
        // with nothing reading.
        tokio::time::sleep(REWATCH_MIN + Duration::from_millis(500)).await;
        let mut follower = parse.follow().unwrap();
        while follower.try_next().is_some() {}
        follower.set_eager(true);
        add(3);
        let revision = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let update = follower.next().await.unwrap();
                if let Some(revision) = update.revision
                    && buckets(&revision) == 3
                {
                    break revision;
                }
            }
        })
        .await
        .expect("the restarted watcher reports the change");
        assert_eq!(buckets(&revision), 3);
    }

    /// What a parse reports is in each revision: errors, rendered without
    /// color, and its follower hears of a secret's change.
    #[tokio::test]
    async fn a_revision_says_what_is_wrong() {
        let (dir, file) = app();
        let parse = start(dir.path(), Duration::from_secs(60));
        let mut follower = parse.follow().unwrap();
        follower.set_eager(true);
        assert!(
            follower
                .next()
                .await
                .unwrap()
                .revision
                .unwrap()
                .error_message()
                .is_none()
        );

        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str("export const b = new Bucket(\"uploads\");\n");
        std::fs::write(&file, text).unwrap();
        parse
            .changed(ChangeBatch {
                paths: vec![file.clone()],
                secrets: true,
                ..Default::default()
            })
            .await;
        let update = follower.try_next().unwrap();
        assert!(update.secrets);
        let error = update.revision.unwrap().error_message().expect("an error");
        assert!(error.contains("uploads"), "{error}");
        assert!(!error.contains('\x1b'), "rendered without color: {error:?}");
    }
}
