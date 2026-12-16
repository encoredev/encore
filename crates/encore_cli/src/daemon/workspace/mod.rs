//! Workspaces: an app's run, owned by the daemon rather than by a client.
//!
//! A **workspace** is one checkout of an app: an app root, and the infra
//! namespace its local infrastructure is isolated by. Its **parse** is the
//! registry's, apart from any session (ADR 0010, [`Parse`]): one per
//! checkout, kept current as the source changes, followed by each run of the
//! checkout and read by what only needs the parse — a test run, a build, the
//! metadata, `encore check` — which opens nothing to read it. A parse is kept
//! while a run follows it, and for a while after it was last read.
//!
//! A workspace's **session** is opened to serve the app, once something
//! needs to reach it — `encore run`, a test, an agent calling a service —
//! and from then on it is as if `encore run` were always running there,
//! whoever is looking:
//!
//! - The app's listeners are bound, so a request can arrive at any time: its
//!   app port, chosen when the session opened and its own until it closes
//!   ([`port`]), and its frontends' fronts above it.
//! - What answers the request need not be running. Services and databases
//!   start on first use and are stopped when nothing has needed them for a
//!   while; a client that wants something kept up says so when it attaches,
//!   and it is kept up until that client leaves.
//! - What the app does is written to its telemetry store as it happens and
//!   folded into its current state (the [`hub`]). A client that arrives late
//!   is told the state and can read back as far as it likes; one that stays
//!   follows the store from its own cursor.
//!
//! A workspace closes when its run ends: on an error it can't carry on from,
//! when it is asked to, when the daemon shuts down, or after long enough with
//! no client and nothing running. Its parse goes on for as long as
//! something else uses it.
//!
//! A checkout has a second session beside that one while system tests run
//! against it: its **test session** ([`run::Mode::Test`]). It is a workspace
//! like the other — the same run, hub and clients, the test processes — over
//! data of its own, and it closes a while after the last test process left.

pub(crate) mod attached;
pub mod call;
pub mod codec;
mod conn;
pub mod cron;
pub mod grpc;
mod hub;
mod live;
pub mod port;
pub mod query;
mod state;
mod usage;

pub(crate) use usage::session_failed;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;
use tonic::Status;

pub use conn::ClientParams;
pub(crate) use conn::{environment_note, redaction_note};
pub use hub::Hub;
pub use state::StateDoc;

use crate::daemon::infra::postgres::ClusterId;
use crate::daemon::parser::{Parse, Revision};
use crate::daemon::pb::{self, WorkspaceState};
use crate::daemon::run::{self, RunControl};
use crate::daemon::trace::TraceStore;

/// How long a service nothing has needed, and no client keeps up, is left
/// running. Overridable (in seconds) with `ENCORE_SERVICE_IDLE_SECS`.
const SERVICE_IDLE: Duration = Duration::from_secs(15 * 60);

/// How long a workspace with no client and nothing running is kept open: its
/// listeners bound, its parse in memory, its in-memory emulators holding what
/// was queued and cached. Overridable (in seconds) with
/// `ENCORE_WORKSPACE_IDLE_SECS`.
const WORKSPACE_IDLE: Duration = Duration::from_secs(30 * 60);

/// How long a test session is kept open after its last test process left:
/// its services built and running, for the next test run to find warm.
/// Overridable (in seconds) with `ENCORE_TEST_SESSION_IDLE_SECS`.
const TEST_SESSION_IDLE: Duration = Duration::from_secs(10 * 60);

/// How long serving an app waits for its listeners to accept connections.
const LISTENERS_UP: Duration = Duration::from_secs(5);

/// The address behind a `http://host:port` URL.
pub(crate) fn url_addr(url: &str) -> Option<std::net::SocketAddr> {
    url.strip_prefix("http://")?
        .trim_end_matches('/')
        .parse()
        .ok()
}

/// `text` without its terminal styling: colors, and the hyperlinks a rendered
/// diagnostic wraps its error code in. What a client without a terminal — a
/// pipe, an agent — is sent.
pub(crate) fn plain(text: &str) -> String {
    const ESC: char = '\u{1b}';
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != ESC {
            out.push(c);
            continue;
        }
        match chars.next() {
            // A control sequence: parameters, then a final byte.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // An operating system command (a hyperlink is one): everything up
            // to a bell, or to the string terminator `ESC \`.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == ESC {
                        chars.next_if_eq(&'\\');
                        break;
                    }
                }
            }
            // Any other escape is the one character after it.
            Some(_) | None => {}
        }
    }
    out
}

/// Binds the app port of a session of workspace `id` being opened (see
/// [`port`]): the one its last session had, `run.listen`'s, the next free
/// one, or where `wanted` says. Remembered for the workspace's next session.
fn bind_app_port(
    config: &encore_lib::settings::ResolvedSettings,
    deps: &Deps,
    id: &WorkspaceId,
    wanted: &port::Wanted,
) -> Result<std::net::TcpListener, Status> {
    // A test of the daemon leaves the port to the OS unless it asks for one:
    // its sessions are not to take a developer's 4000.
    let configured = match config.run_listen() {
        _ if cfg!(test) => "127.0.0.1:0".to_string(),
        Ok(listen) => listen,
        Err(_) => "127.0.0.1:4000".to_string(),
    };
    let (app, workspace) = (&id.cluster.name, &id.worktree);
    let last = deps.store.as_ref().and_then(|store| {
        store
            .app_port(app, workspace)
            .inspect_err(|err| tracing::warn!(error = %err, "look up the last app port"))
            .ok()
            .flatten()
    });
    let listener = port::bind(&configured, wanted, last).map_err(Status::failed_precondition)?;
    if let (Some(store), Ok(addr)) = (&deps.store, listener.local_addr())
        && let Err(err) = store.record_app_port(app, workspace, addr.port())
    {
        tracing::warn!(error = %err, "record the app port");
    }
    Ok(listener)
}

fn duration_from_env(var: &str, default: Duration) -> Duration {
    std::env::var(var)
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(default)
}

/// Which checkout of which app a workspace is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceId {
    /// The app root, canonical: what workspaces are keyed by.
    pub app_root: PathBuf,
    /// The app's id: its Encore Cloud id when linked, else its storage key.
    pub app_id: String,
    /// The checkout's name within the app: what version control calls it,
    /// `default` for the main one.
    pub worktree: String,
    /// The `(app, namespace)` the app's local infra is isolated by. Its name is
    /// the app's storage key. The namespace's test cluster, for the
    /// checkout's test session.
    pub cluster: ClusterId,
    /// Which of the checkout's sessions it is: the one clients attach to, or
    /// its test session.
    pub mode: run::Mode,
}

impl WorkspaceId {
    /// Works out which workspace the app at `app_root` is. See
    /// [`app_registry`](crate::daemon::app_registry).
    pub fn resolve(app_root: &Path) -> Self {
        Self::resolve_as(app_root, run::Mode::Run)
    }

    /// [`resolve`](Self::resolve), for the session of the checkout that
    /// `mode` says.
    pub fn resolve_as(app_root: &Path, mode: run::Mode) -> Self {
        let identity = crate::daemon::app_registry::identify(app_root);
        Self {
            app_id: identity.app_id().to_string(),
            cluster: identity.cluster(mode.cluster_type()),
            worktree: identity.workspace,
            app_root: identity.app_root,
            mode,
        }
    }

    /// Where the session's telemetry is stored.
    fn trace_db_path(&self) -> PathBuf {
        match self.mode {
            run::Mode::Run => run::resources::trace_db_path_for(&self.cluster),
            run::Mode::Test => run::resources::test_trace_db_path(&self.cluster),
        }
    }

    /// The identity part of a [`WorkspaceState`].
    fn state(&self) -> WorkspaceState {
        WorkspaceState {
            app_root: self.app_root.to_string_lossy().into_owned(),
            app_id: self.app_id.clone(),
            namespace: self.cluster.namespace.clone(),
            ..Default::default()
        }
    }
}

/// What the daemon has every workspace share.
#[derive(Clone)]
pub struct Deps {
    pub dashboard: Option<crate::daemon::dash::Dashboard>,
    pub secrets: Arc<crate::daemon::secrets::SecretManager>,
    pub store: Option<Arc<crate::daemon::store::DaemonStore>>,
    /// The apps' test clusters, which a test session holds its app's in
    /// while it is open: `encore test` runs keep theirs there too.
    pub test_runs: Arc<crate::daemon::test::TestRunRegistry>,
    /// Cancelled when the daemon is shutting down: every workspace closes.
    pub shutdown: CancellationToken,
}

/// A workspace that is open or being opened.
type Opening = Arc<OnceCell<Arc<Workspace>>>;

/// The workspaces the daemon has open.
pub struct Registry {
    deps: Deps,
    /// By canonical app root, and which of the checkout's sessions it is. A
    /// cell rather than the workspace itself, so that two clients arriving
    /// together wait on one opening instead of racing to open the app twice.
    open: Mutex<HashMap<(PathBuf, run::Mode), Opening>>,
    /// Each checkout's parse, by canonical app root: shared by its sessions
    /// and its readers (ADR 0010).
    parses: Mutex<HashMap<PathBuf, Arc<Parse>>>,
    next_client: AtomicU64,
    /// Whether the task that closes everything on shutdown has been started.
    watching_shutdown: std::sync::Once,
}

impl Registry {
    /// The secret values the daemon fetches from Encore Cloud.
    pub fn secrets(&self) -> &Arc<crate::daemon::secrets::SecretManager> {
        &self.deps.secrets
    }

    pub fn new(deps: Deps) -> Arc<Self> {
        Arc::new(Self {
            deps,
            open: Mutex::new(HashMap::new()),
            parses: Mutex::new(HashMap::new()),
            // 0 is the run's own pin; clients count from 1.
            next_client: AtomicU64::new(1),
            watching_shutdown: std::sync::Once::new(),
        })
    }

    /// The stable port `encore run` has for `frontend` in the namespace
    /// `cluster` is of, if it has run it there: what a browser is told to
    /// find the frontend at, whichever session serves it.
    pub fn run_frontend_port(&self, cluster: &ClusterId, frontend: &str) -> Option<u16> {
        use run::ports::FrontendPortStore as _;
        let store = self.deps.store.as_ref()?;
        run::ports::StoreFrontendPorts::new(
            store.as_ref().clone(),
            cluster.name.clone(),
            cluster.namespace.clone(),
        )
        .lookup(frontend)
    }

    /// The daemon's management database, if it has one.
    pub fn store(&self) -> Option<&Arc<crate::daemon::store::DaemonStore>> {
        self.deps.store.as_ref()
    }

    /// A registry of its own, offline and with no store: for tests of what
    /// reads an app through its workspace.
    #[cfg(test)]
    pub fn for_tests() -> Arc<Self> {
        Self::new(Deps {
            dashboard: None,
            secrets: Arc::new(crate::daemon::secrets::SecretManager::offline()),
            store: None,
            test_runs: Arc::default(),
            shutdown: CancellationToken::new(),
        })
    }

    /// A fresh client id, unique across the daemon's workspaces.
    pub fn client_id(&self) -> u64 {
        self.next_client.fetch_add(1, Ordering::Relaxed)
    }

    /// The workspace for the app at `app_root`, opened if it is not, and
    /// serving. The flag says whether this call is the one that opened it —
    /// whose caller should read the run from the start, not from a summary
    /// of it.
    ///
    /// A workspace whose run failed to come up is returned all the same, with
    /// its output in the store: what went wrong is what the caller wants. So
    /// is one whose source does not parse, open with the errors and serving
    /// once an edit fixes them.
    pub async fn open(self: &Arc<Self>, app_root: &Path) -> Result<(Arc<Workspace>, bool), Status> {
        self.attach_session(app_root, &port::Wanted::default(), Choice::Any)
            .await
    }

    /// The session of the app at `app_root` that a client attaches to, as
    /// `choice` says, and serving; the flag says whether this call opened
    /// it. A session it opens has its app port where `wanted` says.
    ///
    /// `wanted` naming a port or an interface other than an open session's
    /// is an error saying where that session is: its app port is its own
    /// until it closes (ADR 0009).
    pub async fn attach_session(
        self: &Arc<Self>,
        app_root: &Path,
        wanted: &port::Wanted,
        choice: Choice,
    ) -> Result<(Arc<Workspace>, bool), Status> {
        let (workspace, opened) = self.select_session(app_root, wanted, choice).await?;
        workspace.serve().await;
        Ok((workspace, opened))
    }

    /// Select and parse the workspace before starting infrastructure, so a
    /// terminal can report each step as it happens.
    pub(crate) async fn select_session(
        self: &Arc<Self>,
        app_root: &Path,
        wanted: &port::Wanted,
        choice: Choice,
    ) -> Result<(Arc<Workspace>, bool), Status> {
        match choice {
            Choice::Open => {
                let workspace = self.get(app_root).ok_or_else(|| {
                    Status::not_found(format!(
                        "no session is open for {}; run `encore run` to start one",
                        app_root.display()
                    ))
                })?;
                if let Some(why) = workspace.elsewhere(wanted) {
                    return Err(Status::failed_precondition(why));
                }
                return Ok((workspace, false));
            }
            Choice::New => {
                if let Some(open) = self.get(app_root) {
                    open.stop().await;
                }
            }
            Choice::Any => {}
        }
        let (workspace, opened) = self.open_as(app_root, run::Mode::Run, wanted).await?;
        if let (false, Some(why)) = (opened, workspace.elsewhere(wanted)) {
            return Err(Status::failed_precondition(why));
        }
        Ok((workspace, opened))
    }

    /// The test session of the checkout at `app_root`, opened if it is not,
    /// and serving: what its system tests run against. The flag says whether
    /// this call is the one that opened it. See [`Registry::open`].
    pub async fn open_test_session(
        self: &Arc<Self>,
        app_root: &Path,
    ) -> Result<(Arc<Workspace>, bool), Status> {
        let (workspace, opened) = self
            .open_as(app_root, run::Mode::Test, &port::Wanted::default())
            .await?;
        workspace.serve().await;
        Ok((workspace, opened))
    }

    /// The session `mode` says of the checkout at `app_root`, opened if it
    /// is not, and not served yet. One it opens has its app port where
    /// `wanted` says, and follows the checkout's parse.
    async fn open_as(
        self: &Arc<Self>,
        app_root: &Path,
        mode: run::Mode,
        wanted: &port::Wanted,
    ) -> Result<(Arc<Workspace>, bool), Status> {
        self.watch_shutdown();
        if self.deps.shutdown.is_cancelled() {
            return Err(Status::unavailable("the daemon is shutting down"));
        }
        let id = WorkspaceId::resolve_as(app_root, mode);
        self.end_moved_away(&id).await;
        let key = (id.app_root.clone(), mode);
        loop {
            let cell = self
                .open
                .lock()
                .expect("workspace registry poisoned")
                .entry(key.clone())
                .or_default()
                .clone();
            let mut opened = false;
            let result = cell
                .get_or_try_init(|| {
                    opened = true;
                    let parse = self.parse_at(&id.app_root);
                    Workspace::open(
                        id.clone(),
                        self.new_session_id(),
                        &self.deps,
                        Arc::downgrade(self),
                        wanted,
                        parse,
                    )
                })
                .await;
            let workspace = match result {
                Ok(workspace) => workspace.clone(),
                Err(status) => {
                    self.forget(&key, &cell);
                    return Err(status);
                }
            };
            if opened {
                // The registry lets go of a workspace when its run ends, so
                // the next client opens a fresh one.
                let registry = self.clone();
                let (key, done) = (key.clone(), workspace.hub.done().clone());
                tokio::spawn(async move {
                    done.cancelled().await;
                    registry.forget(&key, &cell);
                });
                workspace.clone().watch_idle();
                // A test session is its tests': nothing runs on schedule in it.
                if mode == run::Mode::Run {
                    cron::schedule(Arc::downgrade(self), workspace.clone());
                }
                return Ok((workspace, true));
            }
            // One that ended between being found and being returned is no use
            // to a client that did not see it start; open another.
            if workspace.is_closed() {
                self.forget(&key, &cell);
                continue;
            }
            return Ok((workspace, false));
        }
    }

    /// Runs `read` on the app's parse, caught up with its source: the
    /// checkout's [`Parse`], started if it has none. One parse of an app,
    /// then, whoever asks, and no session opened for it (ADR 0010). `read`
    /// runs on the parse's own task, so it should take what it needs and
    /// leave: heavy work belongs on the caller's side. A parse that could
    /// not seed is an error saying why.
    pub async fn read<T: Send + 'static>(
        self: &Arc<Self>,
        app_root: &Path,
        read: impl FnOnce(&encore_parser::ParseSession) -> T + Send + 'static,
    ) -> Result<T, Status> {
        let parse = self.claim_parse(app_root)?;
        match parse.read(read).await {
            Some(value) => Ok(value),
            None => Err(Status::failed_precondition(parse.why_ended())),
        }
    }

    /// The app's latest revision, caught up with its source as
    /// [`read`](Self::read) is.
    pub async fn revision(self: &Arc<Self>, app_root: &Path) -> Result<Arc<Revision>, Status> {
        let parse = self.claim_parse(app_root)?;
        parse
            .sync()
            .await
            .ok_or_else(|| Status::failed_precondition(parse.why_ended()))
    }

    /// The checkout's parse, started if it has none, held as being read:
    /// not one that is ending.
    fn claim_parse(self: &Arc<Self>, app_root: &Path) -> Result<Arc<Parse>, Status> {
        if self.deps.shutdown.is_cancelled() {
            return Err(Status::unavailable("the daemon is shutting down"));
        }
        let root = WorkspaceId::resolve(app_root).app_root;
        loop {
            let parse = self.parse_at(&root);
            if parse.claim() {
                return Ok(parse);
            }
        }
    }

    /// The parse of the checkout at `app_root`, started if it has none.
    pub fn parse(self: &Arc<Self>, app_root: &Path) -> Arc<Parse> {
        self.parse_at(&WorkspaceId::resolve(app_root).app_root)
    }

    /// The checkout's parse, if it has one going: for what reports on it
    /// without wanting it started.
    pub fn parse_if_any(&self, app_root: &Path) -> Option<Arc<Parse>> {
        let root = WorkspaceId::resolve(app_root).app_root;
        self.parses
            .lock()
            .expect("parse registry poisoned")
            .get(&root)
            .filter(|parse| !parse.is_closed())
            .cloned()
    }

    /// The parse of the checkout at `root`, canonical, started if it has
    /// none. The registry lets go of a parse once it has ended, and the next
    /// to want one starts another.
    fn parse_at(self: &Arc<Self>, root: &Path) -> Arc<Parse> {
        let mut parses = self.parses.lock().expect("parse registry poisoned");
        if let Some(parse) = parses.get(root).filter(|parse| !parse.is_closed()) {
            return parse.clone();
        }
        let parse = Parse::start(
            root.to_path_buf(),
            crate::daemon::parser::Options {
                watch: true,
                idle: duration_from_env(
                    "ENCORE_PARSE_IDLE_SECS",
                    crate::daemon::parser::PARSE_IDLE,
                ),
                shutdown: self.deps.shutdown.clone(),
            },
        );
        parses.insert(root.to_path_buf(), parse.clone());
        let (registry, key, ended) = (Arc::downgrade(self), root.to_path_buf(), parse.clone());
        tokio::spawn(async move {
            ended.done().cancelled().await;
            let Some(registry) = registry.upgrade() else {
                return;
            };
            let mut parses = registry.parses.lock().expect("parse registry poisoned");
            if parses.get(&key).is_some_and(|p| Arc::ptr_eq(p, &ended)) {
                parses.remove(&key);
            }
        });
        parse
    }

    /// The test runs of the daemon's test streams, and each test session's
    /// tests.
    pub(crate) fn test_runs(&self) -> &Arc<crate::daemon::test::TestRunRegistry> {
        &self.deps.test_runs
    }

    /// Adds `dir` to the checkout's parse as an overlay (see
    /// [`Parse::overlay`]), returning the revision that has it.
    pub async fn add_overlay(
        self: &Arc<Self>,
        app_root: &Path,
        dir: PathBuf,
    ) -> Result<Arc<Revision>, Status> {
        let parse = self.claim_parse(app_root)?;
        parse.overlay(dir, true).await;
        parse
            .current()
            .filter(|_| !parse.is_closed())
            .ok_or_else(|| Status::failed_precondition(parse.why_ended()))
    }

    /// Takes the overlay `dir` away from the checkout's parse, if it has one.
    pub async fn remove_overlay(&self, app_root: &Path, dir: PathBuf) {
        if let Some(parse) = self.parse_if_any(app_root) {
            parse.overlay(dir, false).await;
        }
    }

    /// Tells the checkout's parse, if it has one, of files the daemon wrote
    /// (a config file `encore config set` edited, a service it created),
    /// returning once it has taken them in as it takes in the watcher's
    /// changes: what is asked of it next sees them. A checkout with no parse
    /// reads them when one starts.
    pub async fn wrote(&self, app_root: &Path, paths: Vec<PathBuf>) {
        if let Some(parse) = self.parse_if_any(app_root) {
            parse
                .changed(crate::daemon::parser::watch::ChangeBatch {
                    paths,
                    ..Default::default()
                })
                .await;
        }
    }

    /// Ends the session of workspace `id` that is open at another root, which
    /// no longer holds the app: the checkout was moved or renamed while it was
    /// open, and is now being opened where it went. Left open, it would serve
    /// nothing anyone can edit, and two sessions of one workspace would read
    /// each other's history as their own.
    async fn end_moved_away(&self, id: &WorkspaceId) {
        let moved: Vec<Arc<Workspace>> = self
            .sessions()
            .into_iter()
            .filter(|ws| {
                ws.id.app_root != id.app_root
                    && ws.id.cluster == id.cluster
                    && ws.id.worktree == id.worktree
                    && !encore_lib::paths::is_app_root(&ws.id.app_root)
            })
            .collect();
        for ws in moved {
            tracing::info!(
                from = %ws.id.app_root.display(),
                to = %id.app_root.display(),
                "ending the session of a checkout that moved"
            );
            let _ = tokio::time::timeout(MOVED_AWAY_END, ws.end_because_gone()).await;
        }
    }

    /// The workspace for the app at `app_root`, if it is open.
    pub fn get(&self, app_root: &Path) -> Option<Arc<Workspace>> {
        self.get_as(app_root, run::Mode::Run)
    }

    /// Ends what the checkout at `app_root` has running for its tests: its
    /// test session, if it is open, and the app's test cluster, which every
    /// `encore test` of it uses and which would otherwise run on until it
    /// had stood idle for a while. Destroyed now, unless a test run (or
    /// another checkout's test session) is using it.
    pub async fn tear_down_tests(
        &self,
        app_root: &Path,
    ) -> Result<crate::daemon::test::TestClusterDestroyed, String> {
        let session = self.test_session(app_root);
        let (id, driver) = match &session {
            Some(session) => {
                session.tear_down().await?;
                (session.id.cluster.clone(), session.postgres.clone())
            }
            // No session: the cluster is the one `encore test` runs use,
            // with the driver the app's settings name, as theirs does.
            None => {
                let driver = encore_lib::settings::ResolvedSettings::for_app(app_root)
                    .map_err(|err| format!("load app config: {err}"))?
                    .postgres_driver()
                    .map_err(|err| format!("postgres driver config: {err}"))?;
                let infra = crate::daemon::infra::InfraManager::from_config(&driver);
                (
                    run::namespace::test_cluster_id(app_root),
                    infra.postgres().clone(),
                )
            }
        };
        self.deps
            .test_runs
            .destroy_now(&id, &driver)
            .await
            .map_err(|err| format!("the app's test Postgres cluster was not destroyed: {err}"))
    }

    /// The test session of the checkout at `app_root`, if it is open.
    pub fn test_session(&self, app_root: &Path) -> Option<Arc<Workspace>> {
        self.get_as(app_root, run::Mode::Test)
    }

    fn get_as(&self, app_root: &Path, mode: run::Mode) -> Option<Arc<Workspace>> {
        let root =
            encore_lib::paths::canonicalize(app_root).unwrap_or_else(|_| app_root.to_path_buf());
        let cell = self
            .open
            .lock()
            .expect("workspace registry poisoned")
            .get(&(root, mode))?
            .clone();
        cell.get().filter(|ws| !ws.is_closed()).cloned()
    }

    /// The open session `session` is the id of, if there is one: a
    /// workspace's, or a checkout's test session.
    pub fn session(&self, session: &str) -> Option<Arc<Workspace>> {
        self.sessions().into_iter().find(|ws| ws.session == session)
    }

    /// An id for a new session: `s-` and six hex digits, unlike any open
    /// session's.
    fn new_session_id(&self) -> String {
        use ring::rand::SecureRandom;
        let random = ring::rand::SystemRandom::new();
        loop {
            let mut bytes = [0u8; 3];
            if random.fill(&mut bytes).is_err() {
                // The OS had no randomness to give: the clock will do, for an
                // id that only has to differ from the few open now.
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or_default();
                bytes.copy_from_slice(&nanos.to_le_bytes()[..3]);
            }
            let id = format!("s-{}", hex::encode(bytes));
            if self.session(&id).is_none() {
                return id;
            }
        }
    }

    /// Every open workspace, by app root: the sessions clients attach to.
    /// The checkouts' test sessions are not among them; see
    /// [`sessions`](Self::sessions).
    pub fn list(&self) -> Vec<Arc<Workspace>> {
        let mut open = self.sessions();
        open.retain(|ws| ws.id.mode == run::Mode::Run);
        open
    }

    /// Every open session, by app root: each workspace's, then its test
    /// session if that is open.
    pub fn sessions(&self) -> Vec<Arc<Workspace>> {
        let mut open: Vec<Arc<Workspace>> = self
            .open
            .lock()
            .expect("workspace registry poisoned")
            .values()
            .filter_map(|cell| cell.get().cloned())
            .filter(|ws| !ws.is_closed())
            .collect();
        open.sort_by(|a, b| (&a.id.app_root, a.id.mode).cmp(&(&b.id.app_root, b.id.mode)));
        open
    }

    /// Removes `cell` from the registry, unless another has taken its place.
    fn forget(&self, key: &(PathBuf, run::Mode), cell: &Arc<OnceCell<Arc<Workspace>>>) {
        let mut open = self.open.lock().expect("workspace registry poisoned");
        if open
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, cell))
        {
            open.remove(key);
        }
    }

    /// Closes every workspace when the daemon shuts down, so that the streams
    /// following them end and the daemon's graceful shutdown can complete.
    fn watch_shutdown(self: &Arc<Self>) {
        self.watching_shutdown.call_once(|| {
            let registry = self.clone();
            tokio::spawn(async move {
                registry.deps.shutdown.cancelled().await;
                for workspace in registry.sessions() {
                    workspace.control.request_stop().await;
                }
            });
        });
    }
}

/// Admission and the decision to stop a foreground run share one lock.
/// Once closing, a concurrent client cannot attach to a dying session.
#[derive(Default)]
struct Clients {
    attached: BTreeMap<u64, ClientInfo>,
    closing: bool,
    // MCP has no persistent connection between calls.
    agent: bool,
    // A background run keeps its original service selection, even after
    // the terminal's stream closes. Only one per workspace.
    background: Option<(u64, CancellationToken)>,
}

#[derive(Clone, Copy, Debug)]
struct Foreground {
    opened: bool,
    watch: bool,
}

/// A client attached to a workspace, as the other clients see it.
#[derive(Clone, Debug, Default)]
struct ClientInfo {
    foreground: Option<Foreground>,
    name: String,
    services: Vec<String>,
    frontends: bool,
    /// Whether what is running was started in this client's environment.
    environment: bool,
}

/// Which session a client attaches to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Choice {
    /// The workspace's session if it is open, else one opened for it.
    #[default]
    Any,
    /// The workspace's session, which is open: an error if it is not.
    Open,
    /// A new session: the workspace's is stopped first, if it is open.
    New,
}

/// How often an open workspace looks for its checkout still being there, and
/// how long it may be missing before the session ends.
const ROOT_CHECK: Duration = Duration::from_secs(2);

/// How long opening a moved checkout waits for the session it left behind to
/// end. Long enough for that session's services to be killed when their stop
/// timeout (10s) runs out and its Postgres cluster to be stopped after
/// them; bounded, so that one that never ends cannot keep the checkout from
/// opening.
const MOVED_AWAY_END: Duration = Duration::from_secs(20);

/// How long a stopped session's connections to its Postgres cluster may take
/// to close before the cluster is taken to be in use by something else.
const CONNECTIONS_CLOSE: Duration = Duration::from_secs(3);

/// What became of a session's Postgres cluster when it was torn down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClusterTornDown {
    /// The app declares no Postgres database, so there is no cluster.
    None,
    /// Stopped, its data kept.
    Stopped,
    /// Left running: something else has a connection to it.
    InUse,
    /// Left running: an external Postgres, not the daemon's to stop.
    External,
}

/// An open workspace. See the module docs.
pub struct Workspace {
    pub id: WorkspaceId,
    /// The id of this opening of the workspace: its session ("s-4f2a9c").
    pub session: String,
    /// When the session began.
    pub started: std::time::SystemTime,
    /// Where its app port is bound, the session's own until it closes; `None`
    /// for a test session, whose port is the OS's to pick when it serves.
    app_addr: Option<std::net::SocketAddr>,
    control: RunControl,
    hub: Arc<Hub>,
    /// The Postgres driver the session was opened with, which runs its
    /// cluster: the app's settings may name another by the time it ends.
    postgres: Arc<dyn crate::daemon::infra::postgres::Driver>,
    /// The store's cursor when the run was started: where to read the run from
    /// to read all of it.
    opened_cursor: u64,
    clients: Mutex<Clients>,
    /// When the workspace last had a client or something running.
    last_needed: Mutex<Instant>,
    /// Set once the workspace serves (see [`Workspace::serve`]).
    serving: OnceCell<()>,
    /// A test session's hold on its app's test cluster, which keeps the
    /// cluster from being destroyed as idle under it. Let go when the
    /// session is torn down, or with the workspace.
    test_cluster: Mutex<Option<crate::daemon::test::ClusterHold>>,
    /// The registry that opened it: what says which other sessions are
    /// open.
    registry: std::sync::Weak<Registry>,
    /// Live reload ([`live`]).
    live: live::Live,
}

impl Workspace {
    /// Starts the app's run, following the checkout's `parse`, serving
    /// nothing yet. Returns once the run has taken the parse's revision,
    /// which is when the app's services are known. An app with errors is
    /// open all the same, with them.
    async fn open(
        id: WorkspaceId,
        session: String,
        deps: &Deps,
        registry: std::sync::Weak<Registry>,
        wanted: &port::Wanted,
        parse: Arc<Parse>,
    ) -> Result<Arc<Self>, Status> {
        let started = std::time::SystemTime::now();
        let app_root = id.app_root.clone();
        // Note the app as used. Best-effort: it never fails the run.
        let identity = crate::daemon::app_registry::track(&app_root);
        let config = encore_lib::settings::ResolvedSettings::for_app(&app_root)
            .map_err(|e| Status::internal(format!("load app config: {e}")))?;
        // Select the Postgres driver from the app's config (an implicit native
        // driver when `postgres.default-driver` is unset), so each run uses the
        // infrastructure its config asks for.
        let driver = config
            .postgres_driver()
            .map_err(|e| Status::invalid_argument(format!("postgres driver config: {e}")))?;
        let redis_max_memory = config
            .redis_max_memory()
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let clickhouse = config
            .clickhouse_driver()
            .map_err(|e| Status::invalid_argument(e.to_string()))?;
        let infra = crate::daemon::infra::InfraManager::from_config(&driver)
            .with_redis_max_memory(redis_max_memory)
            .with_clickhouse_driver(clickhouse);
        let postgres = infra.postgres().clone();
        // Resource overrides re-mapping individual infrastructure resources to
        // external providers (from the app's `[resources.*]` config). Resources
        // not listed keep using the local emulators. A test session follows
        // none of them.
        let resource_bindings = Arc::new(
            id.mode.resource_bindings(
                config
                    .resource_bindings()
                    .map_err(|e| Status::invalid_argument(format!("resource config: {e}")))?,
            ),
        );
        // Head sampling for the services, from `[run.telemetry.sampling]`
        // over the defaults.
        let sampling = run::telemetry::RunSampling {
            head: config
                .telemetry_head()
                .map_err(|e| Status::invalid_argument(format!("run.telemetry.sampling: {e}")))?,
        };
        let mode = id.mode;
        // A test session records and keeps every trace: what a test caused
        // is read back from them.
        let sampling = match mode {
            run::Mode::Run => sampling,
            run::Mode::Test => Default::default(),
        };
        // Stable frontend ports come from the management database, keyed by the
        // same (app, namespace) the local infra is isolated by; without a store
        // every run allocates fresh ports. So does a test session, whose
        // ports are never anyone's to rely on, and must not be a run's.
        let frontend_ports: Arc<dyn run::ports::FrontendPortStore> = match &deps.store {
            Some(_) if mode.is_test() => Arc::new(run::ports::NoopFrontendPorts),
            Some(store) => Arc::new(run::ports::StoreFrontendPorts::new(
                store.as_ref().clone(),
                id.cluster.name.clone(),
                id.cluster.namespace.clone(),
            )),
            None => Arc::new(run::ports::NoopFrontendPorts),
        };

        // The app port, the session's own from here on (ADR 0009). A test
        // session's is the OS's to pick, as its fronts are.
        let (listen_plan, app_port) = match mode {
            run::Mode::Test => (
                encore_lib::settings::listen::ListenPlan {
                    base_addr: ([127, 0, 0, 1], 0).into(),
                },
                None,
            ),
            run::Mode::Run => {
                let listener = bind_app_port(&config, deps, &id, wanted)?;
                let base_addr = listener
                    .local_addr()
                    .map_err(|e| Status::internal(format!("the app port's address: {e}")))?;
                (
                    encore_lib::settings::listen::ListenPlan { base_addr },
                    Some(listener),
                )
            }
        };
        let app_addr = app_port.as_ref().map(|_| listen_plan.base_addr);

        let store = TraceStore::open(&id.trace_db_path())
            .await
            .map_err(|e| Status::internal(format!("open the telemetry store: {e}")))?;
        let opened_cursor = store.cursor();

        // A test session's databases are in the app's test cluster, which
        // `encore test` runs destroy once none of them has used it for a
        // while: held, so that it is not destroyed under the session.
        let test_cluster = match mode {
            run::Mode::Run => None,
            run::Mode::Test => Some(
                deps.test_runs
                    .hold_cluster(&id.cluster, &session, postgres.clone(), &deps.shutdown)
                    .await,
            ),
        };

        let (output, control) = run::start_channel(run::StartParams {
            infra,
            app_root,
            mode,
            // The dashboard shows the workspace's own session.
            dashboard: match mode {
                run::Mode::Run => deps.dashboard.clone(),
                run::Mode::Test => None,
            },
            // Nothing is the run's own to keep up: each client says what it
            // wants when it attaches, and takes it along when it leaves.
            service_set: None,
            frontends: false,
            // Every client reads the same rendered diagnostics, so they are
            // rendered in color and stripped for a client that wants none.
            color: true,
            // The checkout's parse watches the source, so that what is stale
            // is known. Whether a change is followed by a rebuild is each
            // client's call.
            watch: true,
            // The fronts are above the app port, on its interface.
            listen_plan,
            app_port,
            resource_bindings,
            sampling,
            frontend_ports,
            // The first client to start something brings the environment.
            env: None,
            secrets: deps.secrets.clone(),
            idle: Some(duration_from_env("ENCORE_SERVICE_IDLE_SECS", SERVICE_IDLE)),
            parse: Some(parse),
        });
        // A test session's run is not someone running their app.
        let usage = (!mode.is_test()).then(|| usage::Usage::new(identity.cloud_id.clone()));
        let hub = Hub::spawn(store, id.worktree.clone(), output, usage);
        // Take the parse so services are known. What the parse says is in
        // the run's output like everything else.
        control.open().await;

        Ok(Arc::new(Self {
            id,
            session,
            started,
            app_addr,
            control,
            hub,
            postgres,
            opened_cursor,
            clients: Mutex::default(),
            last_needed: Mutex::new(Instant::now()),
            serving: OnceCell::new(),
            test_cluster: Mutex::new(test_cluster),
            registry,
            live: live::Live::default(),
        }))
    }

    /// Serves the app: its namespace entered, its listeners and emulators up.
    /// Returns once the listeners accept connections, or at once if the app
    /// does not parse: the run then serves of its own accord once an edit
    /// fixes it, and a later call asks again. Once served, later calls return
    /// at once.
    pub async fn serve(&self) {
        if self.serving.initialized() || !self.control.serve().await {
            return;
        }
        self.serving.get_or_init(|| self.wait_reachable()).await;
    }

    /// Whether the workspace serves the app (see [`Workspace::serve`]): asked
    /// to here, or by a request that needed it (a rebuild, a database).
    pub fn is_serving(&self) -> bool {
        self.serving.initialized() || self.hub.with_state(StateDoc::serving)
    }

    /// Why the workspace does not serve the app, if that is because its
    /// source does not parse: the errors, rendered without color. `None`
    /// while it serves — a run already serving goes on with its last build
    /// — or if it does not for another reason.
    pub async fn unserved(&self) -> Option<String> {
        if self.is_serving() {
            return None;
        }
        self.control.parse_error().await
    }

    /// Waits until the app's listeners accept connections: an app that is
    /// open is one that can be called. The proxy and the gateways are started
    /// on tasks of their own, and are a moment behind the parse that
    /// announces them. Gives up quietly after a while, or if the run ended —
    /// a listener that never comes up ends the run, which says why.
    async fn wait_reachable(&self) {
        let deadline = Instant::now() + LISTENERS_UP;
        let pending = || {
            let listeners = self.hub.with_state(|state| {
                let gateways = state.gateways()?;
                let mut addrs: Vec<std::net::SocketAddr> = gateways
                    .urls
                    .values()
                    .filter_map(|url| url_addr(url))
                    .collect();
                addrs.extend(url_addr(state.proxy_url()?));
                Some(addrs)
            });
            async move {
                // Not announced yet: the run's output is still on its way
                // through the hub.
                let Some(listeners) = listeners else {
                    return true;
                };
                for addr in listeners {
                    if tokio::net::TcpStream::connect(addr).await.is_err() {
                        return true;
                    }
                }
                false
            }
        };
        while !self.is_closed() && Instant::now() < deadline && pending().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Has the run take in whatever changed in the source
    /// ([`RunControl::sync`]), returning once the state says what came of
    /// it: what is stale, and what is wrong. The run reports that in its
    /// output, which the state is folded from a moment later.
    pub async fn sync(&self) {
        let fence = self.control.sync().await;
        self.hub.fenced(fence).await;
    }

    /// The handle the run is driven through.
    pub fn control(&self) -> &RunControl {
        &self.control
    }

    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// The app's telemetry store.
    pub fn store(&self) -> &TraceStore {
        self.hub.store()
    }

    /// Where to read the run from to read all of it.
    pub fn opened_cursor(&self) -> u64 {
        self.opened_cursor
    }

    /// Whether the run has ended.
    pub fn is_closed(&self) -> bool {
        self.control.is_closed() || self.hub.done().is_cancelled()
    }

    /// Cancelled when the session has ended.
    pub fn done(&self) -> CancellationToken {
        self.hub.done().clone()
    }

    /// Attaches a client to the run and records it among the workspace's
    /// clients. `None` if the run has ended.
    pub async fn attach(&self, name: &str, attach: run::Attach) -> Option<run::Attached> {
        let (client, frontends) = (attach.client, attach.frontends);
        // Listed from the start, so the workspace is not thought idle while
        // the attach is under way.
        {
            let mut clients = self.clients.lock().expect("clients poisoned");
            if clients.closing {
                return None;
            }
            clients.attached.insert(
                client,
                ClientInfo {
                    name: name.to_string(),
                    frontends,
                    ..Default::default()
                },
            );
        }
        let Some(attached) = self.control.attach(attach).await else {
            self.clients
                .lock()
                .expect("clients poisoned")
                .attached
                .remove(&client);
            return None;
        };
        if let Some(info) = self
            .clients
            .lock()
            .expect("clients poisoned")
            .attached
            .get_mut(&client)
        {
            info.services.clone_from(&attached.services);
            info.environment = attached.env_differs.is_empty();
        }
        Some(attached)
    }

    /// Record the daemon's decision about who opened the session. A client
    /// that merely joined one can never stop it by pressing Ctrl+C.
    pub(crate) fn foreground(&self, client: u64, opened: bool, watch: bool) {
        if let Some(info) = self
            .clients
            .lock()
            .expect("clients poisoned")
            .attached
            .get_mut(&client)
        {
            info.foreground = Some(Foreground { opened, watch });
        }
    }

    /// Returns true once the app has stopped and released its port. Leave the
    /// checkout's separate test session and its databases alone.
    pub(crate) async fn finish_run(
        self: &Arc<Self>,
        client: u64,
        background: bool,
    ) -> Result<bool, Status> {
        // Once the decision is visible to other clients, the daemon must
        // finish it even if a second Ctrl+C cancels the RPC while the
        // driver's command queue is full. Only waiting belongs to the RPC.
        let workspace = self.clone();
        let finishing = {
            let mut clients = self.clients.lock().expect("clients poisoned");
            let info = clients
                .attached
                .get_mut(&client)
                .ok_or_else(|| Status::not_found("this run has ended"))?;
            let foreground = info
                .foreground
                .take()
                .ok_or_else(|| Status::failed_precondition("this client has no foreground run"))?;
            if background {
                info.name = "encore run -d".to_string();
                let stop = self.done().child_token();
                if foreground.watch {
                    self.watch_background(stop.clone());
                }
                let Some((old, stop)) = clients.background.replace((client, stop)) else {
                    return Ok(false);
                };
                stop.cancel();
                tokio::spawn(async move { workspace.detach(old).await })
            } else {
                if !foreground.opened || clients.attached.len() > 1 || clients.agent {
                    return Ok(false);
                }
                clients.closing = true;
                tokio::spawn(async move { workspace.stop().await })
            }
        };
        finishing
            .await
            .map_err(|err| Status::internal(format!("finish run: {err}")))?;
        Ok(!background)
    }

    /// Detaches a client unless it handed its work to the daemon.
    pub async fn detach(&self, client: u64) {
        {
            let mut clients = self.clients.lock().expect("clients poisoned");
            if clients
                .background
                .as_ref()
                .is_some_and(|(id, _)| *id == client)
                || clients.attached.remove(&client).is_none()
            {
                return;
            }
        }
        *self.last_needed.lock().expect("last_needed poisoned") = Instant::now();
        self.control.detach(client).await;
    }

    /// Where the session's app port is bound: its own until it closes. `None`
    /// for a test session until it serves.
    pub fn app_addr(&self) -> Option<std::net::SocketAddr> {
        self.app_addr
            .or_else(|| self.hub.with_state(|doc| url_addr(doc.proxy_url()?)))
    }

    /// Where the session serves the app (`http://127.0.0.1:4000`): its app
    /// port, as a URL. Empty for a test session until it serves.
    pub fn app_url(&self) -> String {
        self.app_addr()
            .map(|addr| format!("http://{}", encore_lib::settings::listen::advertised(addr)))
            .unwrap_or_default()
    }

    /// Why a client whose flags say `wanted` cannot have this session, if
    /// they name a port or an interface other than its app port's: where the
    /// session is instead, and how to replace it.
    pub fn elsewhere(&self, wanted: &port::Wanted) -> Option<String> {
        let addr = self.app_addr?;
        if !wanted.differs(addr) {
            return None;
        }
        let flags = wanted.flags.join(" ");
        Some(format!(
            "a session is already running for this checkout at {url}. \
             Sessions keep their app port until closed, so {flags} only applies when starting a new session. \
             Run `encore run` to attach to the existing session, or `encore run new {flags}` to replace it.",
            url = self.app_url(),
        ))
    }

    /// Stops every service and frontend and starts what the clients keep up
    /// again, in `env` — which from here on is `client`'s — redacting
    /// Sensitive Values as `redact` says (none keeps the app's setting).
    pub async fn reset(
        &self,
        client: u64,
        env: Option<Arc<BTreeMap<String, String>>>,
        redact: Option<bool>,
    ) {
        self.control.reset(env, redact).await;
        for (id, info) in self
            .clients
            .lock()
            .expect("clients poisoned")
            .attached
            .iter_mut()
        {
            info.environment = *id == client;
        }
    }

    /// What the app is doing right now.
    pub fn state(&self) -> WorkspaceState {
        self.state_at(&self.hub.state())
    }

    /// Reads the folded state of the run without copying it.
    pub fn with_state<T>(&self, read: impl FnOnce(&StateDoc) -> T) -> T {
        self.hub.with_state(read)
    }

    /// What the app was doing where `doc` was taken, for a caller that has
    /// other use for the same moment.
    pub fn state_at(&self, doc: &StateDoc) -> WorkspaceState {
        let mut state = self.id.state();
        state.open = !self.is_closed();
        doc.fill(&mut state);
        let clients = self.clients.lock().expect("clients poisoned");
        for (id, info) in clients.attached.iter() {
            state.clients.push(pb::WorkspaceClient {
                id: *id,
                name: info.name.clone(),
                // As the run last worked it out, which a change can alter.
                services: self
                    .control
                    .kept_up(*id)
                    .unwrap_or_else(|| info.services.clone()),
                frontends: info.frontends,
                environment: info.environment,
            });
        }
        state
    }

    /// Asks the run to stop and waits for it to have.
    pub async fn stop(&self) {
        self.control.stop().await;
        self.hub.done().cancelled().await;
    }

    /// Ends the session and what it would leave running for the next one:
    /// stops it, then its Postgres cluster, unless something else still has a
    /// connection to that. What is stored is kept. An error says the cluster
    /// could not be stopped; the session is stopped all the same.
    pub async fn tear_down(&self) -> Result<ClusterTornDown, String> {
        // Whether there is a Postgres cluster to stop, read while the session
        // still has the app parsed.
        let postgres = self.control.meta().await.is_some_and(|app| {
            app.data
                .resources
                .as_ref()
                .is_some_and(|r| !r.sql_databases.is_empty())
        });
        self.stop().await;
        // Its ClickHouse server too, unless another open session uses it — a
        // checkout sharing the namespace, whose run holds the server only
        // while a request is in flight — or something else holds it: a
        // server holds no connections, so nothing waits for them to close.
        let id = &self.id.cluster;
        let shared = self.registry.upgrade().is_some_and(|registry| {
            registry
                .sessions()
                .iter()
                .any(|ws| !std::ptr::eq(ws.as_ref(), self) && ws.id.cluster == *id)
        });
        let servers = crate::daemon::infra::clickhouse::servers::ClickHouseServers::global();
        if !shared
            && servers.running(id).is_some()
            && let Err(err) = servers.stop_now(id).await
        {
            tracing::warn!(app = %id.name, error = %err, "could not stop the session's ClickHouse server");
        }
        // A test session's cluster is the app's test cluster, which is kept
        // for the next run of its tests, and destroyed once none has used
        // it for a while: let go of, for [`Registry::tear_down_tests`] to
        // destroy now.
        if self.id.mode.is_test() {
            drop(
                self.test_cluster
                    .lock()
                    .expect("test cluster hold poisoned")
                    .take(),
            );
            return Ok(ClusterTornDown::None);
        }
        if !postgres {
            return Ok(ClusterTornDown::None);
        }
        let failed = |err: &dyn std::fmt::Display| {
            format!("the session stopped, but its Postgres cluster did not: {err}")
        };
        // With the driver the session ran its cluster with, which the app's
        // settings may no longer name.
        let infra = crate::daemon::infra::InfraManager::new(self.postgres.clone());
        // The session's own connections close as it winds down, a moment
        // after it has stopped: what still holds the cluster after that is
        // something else's.
        let deadline = Instant::now() + CONNECTIONS_CLOSE;
        loop {
            use crate::daemon::infra::postgres::usage::StopOutcome;
            let outcome = infra
                .stop_postgres_cluster(&self.id.cluster)
                .await
                .map_err(|err| failed(&err))?;
            return Ok(match outcome {
                StopOutcome::Stopped => ClusterTornDown::Stopped,
                StopOutcome::External => ClusterTornDown::External,
                StopOutcome::InUse if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
                StopOutcome::InUse => ClusterTornDown::InUse,
            });
        }
    }

    /// Ends the session because its checkout is no longer where it was.
    async fn end_because_gone(&self) {
        self.control
            .stop_because(format!(
                "{} is no longer an Encore app (deleted, moved, or renamed); ending this session",
                self.id.app_root.display()
            ))
            .await;
    }

    /// Closes the workspace once it has had no client and nothing running for
    /// long enough. Until then it costs little — a few listeners, and the
    /// parse it keeps going — and closing it loses what its in-memory
    /// emulators hold.
    ///
    /// Closes it too once its checkout is gone — deleted, or moved or renamed
    /// away — with a word to its clients: its services can no longer be
    /// started, and a checkout moved elsewhere is opened there as a session of
    /// its own.
    fn watch_idle(self: Arc<Self>) {
        // A test session is for its test processes: it closes a while after
        // the last of them left, whatever of it is still running.
        let test_session = self.id.mode.is_test();
        let idle = match test_session {
            false => duration_from_env("ENCORE_WORKSPACE_IDLE_SECS", WORKSPACE_IDLE),
            true => duration_from_env("ENCORE_TEST_SESSION_IDLE_SECS", TEST_SESSION_IDLE),
        };
        let check = (idle / 4)
            .clamp(Duration::from_millis(100), Duration::from_secs(60))
            .min(ROOT_CHECK);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(check);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Since when the checkout has been missing. Gone for a moment is
            // not gone: switching branches can delete a file and write it
            // again.
            let mut missing_since: Option<Instant> = None;
            loop {
                tokio::select! {
                    _ = self.hub.done().cancelled() => return,
                    _ = ticker.tick() => {}
                }
                if encore_lib::paths::is_app_root(&self.id.app_root) {
                    missing_since = None;
                } else if missing_since.get_or_insert_with(Instant::now).elapsed() >= ROOT_CHECK {
                    tracing::info!(app_root = %self.id.app_root.display(), "closing workspace: its checkout is gone");
                    self.end_because_gone().await;
                    return;
                }
                let needed = !self
                    .clients
                    .lock()
                    .expect("clients poisoned")
                    .attached
                    .is_empty()
                    || (!test_session && self.hub.with_state(StateDoc::anything_running));
                let expired = {
                    let mut last = self.last_needed.lock().expect("last_needed poisoned");
                    if needed {
                        *last = Instant::now();
                    }
                    last.elapsed() >= idle
                };
                if expired {
                    tracing::info!(app_root = %self.id.app_root.display(), "closing idle workspace");
                    self.control.request_stop().await;
                    return;
                }
            }
        });
    }
}

impl Registry {
    /// The state of a checkout with no session open: who it is, where its
    /// history ends, and what its parse found — its services, cold, its
    /// parse errors as a problem, its policy report. The parse is read if
    /// the checkout has one going; `start_parse` starts one if it has not.
    /// No session is opened.
    pub async fn closed_state(
        self: &Arc<Self>,
        app_root: &Path,
        start_parse: bool,
    ) -> WorkspaceState {
        let mut state = closed_state(app_root).await;
        let revision = match (start_parse, self.parse_if_any(app_root)) {
            (true, _) => self.revision(app_root).await.ok(),
            (false, Some(parse)) => parse.sync().await,
            (false, None) => None,
        };
        if let Some(revision) = revision {
            fill_from_parse(&mut state, &revision);
        }
        state
    }
}

/// Fills in what a parse found about a checkout with no session open: its
/// services, cold; its parse errors, as the problem a session would report
/// them as; its policy report.
fn fill_from_parse(state: &mut WorkspaceState, revision: &Revision) {
    use crate::daemon::pb::{RunProblem, RunProblemKind, RunServiceState, RunUnitState};
    use encore_lib::metapb::Lang;
    if let Some(resources) = revision.meta().data.resources.as_ref() {
        let mut services: Vec<_> = resources.services.iter().collect();
        services.sort_by(|a, b| a.0.cmp(b.0));
        for (name, service) in services {
            let lang = match service.def.as_ref().map(|def| def.language()) {
                Some(Lang::Go) => "go",
                Some(Lang::Typescript) => "ts",
                Some(Lang::Rust) => "rs",
                Some(Lang::Python) => "py",
                _ => "",
            };
            state.services.push(RunServiceState {
                name: name.clone(),
                state: RunUnitState::Inactive as i32,
                lang: lang.to_string(),
                ..Default::default()
            });
        }
    }
    let parsed = &revision.plain;
    if parsed.error_count > 0 {
        state.problems.push(RunProblem {
            id: "parse".to_string(),
            kind: RunProblemKind::Parse as i32,
            summary: match parsed.error_count {
                1 => "1 error".to_string(),
                n => format!("{n} errors"),
            },
            detail: parsed.diagnostics.join("\n\n"),
            ..Default::default()
        });
    }
    if parsed.policy.policies > 0 || !parsed.policy.findings.is_empty() {
        state.policy_report = Some(parsed.policy.clone());
    }
}

/// The state of an app that is not open: who it is, and where its history
/// ends. Opens the app's telemetry store to read the cursor, nothing else.
pub async fn closed_state(app_root: &Path) -> WorkspaceState {
    let id = WorkspaceId::resolve(app_root);
    let mut state = id.state();
    let path = run::resources::trace_db_path_for(&id.cluster);
    if path.exists()
        && let Ok(store) = TraceStore::open(&path).await
    {
        state.cursor = store.cursor();
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_has_no_styling_and_no_hyperlinks() {
        // As the parser renders an error code: colored, and linked to its docs.
        let rendered = "\u{1b}[1m\u{1b}[31merror[\u{1b}]8;;https://encore.dev/docs/errors/ENC0005\u{1b}\\ENC0005\u{1b}]8;;\u{1b}\\]\u{1b}[0m: bucket \"a\" is already defined";
        assert_eq!(
            plain(rendered),
            "error[ENC0005]: bucket \"a\" is already defined"
        );
        // A hyperlink ended with a bell instead.
        assert_eq!(plain("\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{7}"), "link");
        assert_eq!(plain("nothing to strip ╭▸"), "nothing to strip ╭▸");
        // A sequence cut off by the end of the text takes nothing with it.
        assert_eq!(plain("cut \u{1b}[3"), "cut ");
    }

    /// Removes an app on disk, and what the daemon kept for it, when dropped —
    /// which a test that fails does too.
    struct Cleanup(Vec<PathBuf>);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            for dir in &self.0 {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    /// An app on disk with one service that is never started, and what to
    /// drop to leave nothing of it behind.
    fn app_on_disk(tag: &str) -> (PathBuf, Cleanup) {
        let dir = std::env::temp_dir().join(format!("encore_ws_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let svc = dir.join("users");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(dir.join("encore.app.json"), "{}").unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        std::fs::write(
            svc.join("api.ts"),
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\");\n",
        )
        .unwrap();
        let id = WorkspaceId::resolve(&dir);
        // `<cache>/encore/{traces,objects}/<key>/<namespace>`: the key's
        // directory is the app's own.
        let kept = [
            run::resources::trace_db_path_for(&id.cluster)
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf),
            run::resources::objects_data_dir(&id.cluster)
                .parent()
                .map(Path::to_path_buf),
        ];
        let mut dirs = vec![dir.clone()];
        dirs.extend(kept.into_iter().flatten());
        (dir, Cleanup(dirs))
    }

    fn registry() -> Arc<Registry> {
        Registry::for_tests()
    }

    /// Live reload keeps a client of the workspace's own attached, which has
    /// a change parsed as it is made and is not one of the session's
    /// clients; turned off, it lets go.
    #[tokio::test]
    async fn a_session_that_live_reloads_takes_in_a_change_as_it_is_made() {
        let (dir, _cleanup) = app_on_disk("live");
        let registry = registry();
        let (workspace, _) = registry.open(&dir).await.unwrap();
        assert!(!workspace.live_reload().await);
        assert!(workspace.set_live_reload(true).await);
        assert!(workspace.set_live_reload(true).await, "on already");
        assert!(
            workspace.default_live_reload(false).await,
            "the default does not override what was asked"
        );
        assert!(workspace.live_reload().await);
        assert!(
            workspace.state().clients.is_empty(),
            "it keeps the session open no more than an agent does"
        );

        // Nobody looks: the change is parsed all the same, and its reload
        // reported.
        let cursor = workspace.store().cursor();
        let api = dir.join("users").join("api.ts");
        std::fs::write(
            &api,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\");\n\
             export const banners = new Bucket(\"banners\");\n",
        )
        .unwrap();
        registry.wrote(&dir, vec![api]).await;
        let mut following = query::follow(
            workspace.store().clone(),
            Some(workspace.hub().workspace().to_string()),
            Some(cursor),
            None,
            CancellationToken::new(),
        )
        .unwrap();
        let reloaded = tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(entry) = following.recv().await {
                let msg = entry.unwrap().message.and_then(|m| m.msg);
                if matches!(msg, Some(pb::run_message::Msg::Reload(r)) if r.ended) {
                    return true;
                }
            }
            false
        })
        .await;
        assert_eq!(reloaded, Ok(true), "the change was not parsed");

        assert!(!workspace.set_live_reload(false).await);
        assert!(!workspace.default_live_reload(true).await);
        assert!(!workspace.live_reload().await);
        workspace.stop().await;
        assert!(
            !workspace.set_live_reload(true).await,
            "an ended session cannot"
        );
    }

    /// A session whose checkout is deleted ends on its own, with a word to
    /// its clients, rather than staying open on nothing.
    #[tokio::test]
    async fn a_session_ends_when_its_checkout_is_deleted() {
        let (dir, _cleanup) = app_on_disk("deleted");
        let registry = registry();
        let (workspace, _) = registry.open(&dir).await.unwrap();
        assert!(!workspace.is_closed());

        std::fs::remove_dir_all(&dir).unwrap();
        let deadline = Instant::now() + ROOT_CHECK * 4;
        while !workspace.is_closed() {
            assert!(Instant::now() < deadline, "the session stayed open");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// A checkout moved while its session is open is opened where it went as
    /// a session of its own, and the one at the old place ends: two sessions
    /// of one workspace would read each other's history as their own.
    #[tokio::test]
    async fn a_checkout_moved_and_opened_again_ends_the_old_session() {
        let (dir, _cleanup) = app_on_disk("moved");
        // The same app wherever it is: one with an id.
        std::fs::write(
            dir.join("encore.app.json"),
            format!(r#"{{ "id": "moved-{}" }}"#, std::process::id()),
        )
        .unwrap();
        let id = WorkspaceId::resolve(&dir);
        let _kept = Cleanup(
            [
                run::resources::trace_db_path_for(&id.cluster)
                    .parent()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf),
                run::resources::objects_data_dir(&id.cluster)
                    .parent()
                    .map(Path::to_path_buf),
            ]
            .into_iter()
            .flatten()
            .collect(),
        );
        let registry = registry();
        let (old, _) = registry.open(&dir).await.unwrap();

        let to = dir.with_file_name(format!(
            "{}-moved",
            dir.file_name().unwrap().to_string_lossy()
        ));
        let _moved = Cleanup(vec![to.clone()]);
        std::fs::rename(&dir, &to).unwrap();
        let (new, opened) = registry.open(&to).await.unwrap();
        assert!(opened);
        assert!(old.is_closed(), "the session at the old place is ended");
        assert!(!new.is_closed());
        new.stop().await;
    }

    /// Two checkouts sharing a namespace share its ClickHouse server: one's
    /// session ending leaves the server to the other's, and the last one's
    /// stops it.
    #[tokio::test]
    async fn a_session_ending_leaves_a_shared_clickhouse_server_running() {
        use crate::daemon::infra::clickhouse::servers::{ClickHouseServers, tests::Fake};

        // Two checkouts of one app, each the namespace `default`.
        let (one, _one) = app_on_disk("ch-shared-one");
        let (two, _two) = app_on_disk("ch-shared-two");
        for dir in [&one, &two] {
            std::fs::write(
                dir.join("encore.app.json"),
                format!(r#"{{ "id": "ch-shared-{}" }}"#, std::process::id()),
            )
            .unwrap();
        }
        let cluster = WorkspaceId::resolve(&one).cluster;
        assert_eq!(WorkspaceId::resolve(&two).cluster, cluster);
        let _kept = Cleanup(
            [
                run::resources::trace_db_path_for(&cluster)
                    .parent()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf),
                run::resources::objects_data_dir(&cluster)
                    .parent()
                    .map(Path::to_path_buf),
            ]
            .into_iter()
            .flatten()
            .collect(),
        );
        let registry = registry();
        let (first, _) = registry.open(&one).await.unwrap();
        let (second, _) = registry.open(&two).await.unwrap();

        let fake = Arc::new(Fake::default());
        let driver: Arc<dyn crate::daemon::infra::clickhouse::Driver> = fake.clone();
        let servers = ClickHouseServers::global();
        servers.insert(&cluster, &driver, driver.start(&cluster).await.unwrap());

        first.tear_down().await.unwrap();
        assert!(
            servers.running(&cluster).is_some(),
            "stopped the ClickHouse server another session uses"
        );
        second.tear_down().await.unwrap();
        assert!(servers.running(&cluster).is_none());
    }

    /// A registry whose store remembers each workspace's app port, and the
    /// store.
    async fn registry_with_store() -> (Arc<Registry>, Arc<crate::daemon::store::DaemonStore>) {
        let store = Arc::new(
            crate::daemon::store::DaemonStore::in_memory()
                .await
                .unwrap(),
        );
        let registry = Registry::new(Deps {
            dashboard: None,
            secrets: Arc::new(crate::daemon::secrets::SecretManager::offline()),
            store: Some(store.clone()),
            test_runs: Arc::default(),
            shutdown: CancellationToken::new(),
        });
        (registry, store)
    }

    /// What only reads the app reads its checkout's parse, and opens no
    /// session for it: none is listed, and no app port is bound or chosen.
    #[tokio::test]
    async fn a_read_opens_no_session_and_binds_no_port() {
        let (dir, _cleanup) = app_on_disk("read-only");
        let (registry, store) = registry_with_store().await;

        let services = registry
            .read(&dir, |session| session.output().metadata.services.len())
            .await
            .unwrap();
        assert_eq!(services, 1);
        let meta = crate::daemon::app_meta(&registry, &dir).await.unwrap();
        assert!(
            meta.data
                .resources
                .is_some_and(|r| r.services.contains_key("users"))
        );
        let state = registry.closed_state(&dir, false).await;
        assert!(!state.open);
        assert_eq!(state.services.len(), 1, "what the parse found: {state:?}");

        assert!(registry.get(&dir).is_none(), "a read opened a session");
        assert!(registry.sessions().is_empty());
        let id = WorkspaceId::resolve(&dir);
        assert_eq!(
            store.app_port(&id.cluster.name, &id.worktree).unwrap(),
            None,
            "a read chose an app port"
        );
        let parse = registry
            .parse_if_any(&dir)
            .expect("the read started the parse");
        assert!(!parse.is_closed());

        // A session opened later follows that parse, and serves.
        let (workspace, opened) = registry.open(&dir).await.unwrap();
        assert!(opened);
        assert!(workspace.is_serving());
        assert!(Arc::ptr_eq(&registry.parse_if_any(&dir).unwrap(), &parse));
        assert_eq!(parse.current().unwrap().parse_seq, 1, "parsed once");
        workspace.stop().await;
    }

    /// A file the daemon wrote, or deleted, is taken in by the time `wrote`
    /// returns, however the caller spelled the app's root: through a symlink
    /// here, as on Windows by its 8.3 short name or in another case. Spelled
    /// other than from the parse's root, it was none of the app's files to
    /// the parse, which went on with what it had until the watcher said.
    #[tokio::test]
    async fn a_file_written_is_taken_in_however_its_root_is_spelled() {
        let (dir, _cleanup) = app_on_disk("wrote-spelled");
        #[cfg(unix)]
        let (other, _link) = {
            let link = dir.with_file_name(format!("encore_ws_wrote-link_{}", std::process::id()));
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            // Removes the link, not what it names.
            (link.clone(), Cleanup(vec![link]))
        };
        #[cfg(windows)]
        let other = PathBuf::from(dir.to_string_lossy().to_uppercase());
        let registry = registry();
        let parse = registry.parse(&dir);
        let mut follower = parse.follow().unwrap();
        follower.set_eager(true);
        parse.sync().await.unwrap();

        let api = other.join("users").join("api.ts");
        std::fs::write(
            &api,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const avatars = new Bucket(\"avatars\");\n\
             export const uploads = new Bucket(\"uploads\");\n",
        )
        .unwrap();
        registry.wrote(&other, vec![api.clone()]).await;
        // As `wrote` left it, the watcher not waited for.
        let buckets = || -> Vec<String> {
            parse
                .current()
                .unwrap()
                .meta()
                .data
                .resources
                .as_ref()
                .map(|r| r.buckets.keys().cloned().collect())
                .unwrap_or_default()
        };
        assert_eq!(buckets(), ["avatars", "uploads"]);

        // A file deleted is spelled from the nearest of it that is there.
        std::fs::remove_file(&api).unwrap();
        registry.wrote(&other, vec![api]).await;
        assert_eq!(buckets(), Vec::<String>::new());
    }

    /// A checkout's session and its test session follow one parse: the app
    /// is parsed once for both, and a change reaches each.
    #[tokio::test]
    async fn a_session_and_a_test_session_share_one_parse() {
        let (dir, _cleanup) = app_on_disk("shared-parse");
        let registry = registry();
        let (workspace, _) = registry.open(&dir).await.unwrap();
        let (tests, _) = registry.open_test_session(&dir).await.unwrap();
        let parse = registry.parse_if_any(&dir).unwrap();
        assert_eq!(
            parse.current().unwrap().parse_seq,
            1,
            "parsed once for both"
        );

        // A service added: each session takes the revision, and shows it.
        let orders = dir.join("orders");
        std::fs::create_dir_all(&orders).unwrap();
        let manifest = orders.join("encore.service.json");
        std::fs::write(
            &manifest,
            r#"{ "name": "orders", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        registry.wrote(&dir, vec![manifest]).await;
        for session in [&workspace, &tests] {
            session.control().sync().await;
            let services = session
                .control()
                .meta()
                .await
                .and_then(|m| m.data.resources)
                .map(|r| r.services.into_keys().collect::<Vec<_>>())
                .unwrap_or_default();
            assert!(services.contains(&"orders".to_string()), "{services:?}");
        }
        assert_eq!(
            parse.current().unwrap().parse_seq,
            2,
            "the change parsed once"
        );

        // One session ending leaves the parse to the other.
        tests.tear_down().await.unwrap();
        assert!(!parse.is_closed());
        workspace.stop().await;
    }

    /// A checkout's test session is a session of its own beside the one
    /// clients attach to: its own run and listeners, in test mode, with
    /// telemetry of its own, and gone without the other noticing.
    #[tokio::test]
    async fn a_checkout_has_a_test_session_beside_its_own() {
        let (dir, _cleanup) = app_on_disk("testsession");
        let registry = registry();
        let (workspace, _) = registry.open(&dir).await.unwrap();
        assert!(registry.test_session(&dir).is_none());

        let (session, opened) = registry.open_test_session(&dir).await.unwrap();
        assert!(opened);
        assert_eq!(session.id.mode, run::Mode::Test);
        assert_eq!(workspace.id.mode, run::Mode::Run);
        assert_ne!(session.session, workspace.session);
        // The same checkout and namespace, in the namespace's test cluster.
        assert_eq!(session.id.app_root, workspace.id.app_root);
        assert_eq!(session.id.cluster.namespace, workspace.id.cluster.namespace);
        assert_eq!(
            session.id.cluster.typ,
            crate::daemon::infra::postgres::ClusterType::Test
        );
        // Serving, on listeners that are not the workspace's.
        assert!(session.is_serving());
        let proxy = |ws: &Workspace| ws.state().started.map(|s| s.proxy_url);
        assert!(proxy(&session).is_some_and(|url| url.starts_with("http://127.0.0.1:")));
        assert_ne!(proxy(&session), proxy(&workspace));
        // Its telemetry is not the workspace's.
        assert_ne!(
            session.id.trace_db_path(),
            workspace.id.trace_db_path(),
            "a test session's telemetry is stored apart"
        );

        // Asked for again, it is the one that is open.
        let (again, opened) = registry.open_test_session(&dir).await.unwrap();
        assert!(!opened);
        assert!(Arc::ptr_eq(&session, &again));
        assert!(Arc::ptr_eq(&registry.test_session(&dir).unwrap(), &session));
        assert!(Arc::ptr_eq(&registry.get(&dir).unwrap(), &workspace));

        // Listed among the sessions, and found by its id; the workspaces
        // are the checkouts.
        let listed = |all: Vec<Arc<Workspace>>| -> Vec<String> {
            all.iter().map(|ws| ws.session.clone()).collect()
        };
        assert_eq!(listed(registry.list()), [&*workspace.session]);
        assert_eq!(
            listed(registry.sessions()),
            [workspace.session.clone(), session.session.clone()]
        );
        assert!(Arc::ptr_eq(
            &registry.session(&session.session).unwrap(),
            &session
        ));

        // It ends on its own: the workspace goes on.
        assert_eq!(session.tear_down().await, Ok(ClusterTornDown::None));
        assert!(session.is_closed());
        assert!(registry.test_session(&dir).is_none());
        assert!(!workspace.is_closed());
        workspace.stop().await;
    }

    /// A read sees the source as it is when asked, not as the watcher last
    /// reported it: what `encore test` run the moment after a save reads.
    #[tokio::test]
    async fn a_read_sees_a_change_made_just_before_it() {
        let (dir, _cleanup) = app_on_disk("fresh");
        let registry = registry();
        // Parsed, and so watching.
        registry.read(&dir, |_| ()).await.unwrap();

        let orders = dir.join("orders");
        std::fs::create_dir_all(&orders).unwrap();
        std::fs::write(
            orders.join("encore.service.json"),
            r#"{ "name": "orders", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        let services = registry
            .read(&dir, |session| {
                let out = session.output();
                out.metadata
                    .services
                    .iter()
                    .map(|svc| svc.name.clone())
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap();
        assert!(services.contains(&"orders".to_string()), "{services:?}");
    }

    #[tokio::test]
    async fn an_app_with_errors_is_open_with_them_and_serves_once_fixed() {
        let (dir, _cleanup) = app_on_disk("broken-open");
        let manifest = dir.join("users/encore.service.json");
        let fixed = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(&manifest, "{ not json").unwrap();
        let registry = registry();

        // A reader gets the parse, errors and all.
        let errors = registry
            .read(&dir, |session| session.output().diagnostics.len())
            .await
            .unwrap();
        assert!(errors > 0);
        assert!(crate::daemon::app_meta(&registry, &dir).await.is_err());

        // Asked to serve, it stays open with the errors, serving nothing.
        let (served, _) = registry.open(&dir).await.unwrap();
        assert!(!served.is_closed(), "errors don't end the run");
        assert!(served.control().parse_error().await.is_some());
        assert!(served.control().meta().await.is_none());
        assert!(!served.is_serving());
        // A client attaching is attached all the same, and kept up to date.
        let client = registry.client_id();
        served
            .attach(
                "test",
                run::Attach {
                    client,
                    service_set: None,
                    frontends: false,
                    env: None,
                    reset: false,
                    redact: None,
                },
            )
            .await
            .expect("the run is going");
        assert!(!served.is_serving());

        // The edit that fixes it is what serves it.
        std::fs::write(&manifest, fixed).unwrap();
        registry.wrote(&dir, vec![manifest]).await;
        let mut changed = served.hub().changes();
        while !served.is_serving() {
            changed.changed().await.unwrap();
        }
        assert!(served.control().parse_error().await.is_none());
        served.stop().await;
    }

    #[tokio::test]
    async fn an_app_is_opened_once_and_stays_open_between_clients() {
        let (dir, cleanup) = app_on_disk("open");
        let registry = registry();
        assert!(registry.get(&dir).is_none());

        let (workspace, opened) = registry.open(&dir).await.unwrap();
        assert!(opened, "the first to need it opens it");
        assert!(!workspace.is_closed());
        // Open is not running: the service exists, and nothing has needed it.
        let state = workspace.state();
        assert!(state.open);
        assert!(
            state
                .started
                .is_some_and(|s| s.proxy_url.starts_with("http://127.0.0.1:"))
        );
        // The gateways are announced, none: the app declares none.
        assert!(state.gateways.is_some_and(|g| g.urls.is_empty()));
        // Folded a moment after it is reported: give the hub that moment.
        let mut changed = workspace.hub().changes();
        while workspace.hub().with_state(|s| s.service("users").is_none()) {
            changed.changed().await.unwrap();
        }
        assert!(!workspace.hub().with_state(StateDoc::anything_running));
        assert!(workspace.state().cursor > workspace.opened_cursor());

        // The next client finds it open, and is not the one that opened it.
        let (again, opened) = registry.open(&dir).await.unwrap();
        assert!(!opened);
        assert!(Arc::ptr_eq(&workspace, &again));
        assert_eq!(registry.list().len(), 1);

        // A client is listed while it is attached, and gone when it leaves.
        let client = registry.client_id();
        let attached = workspace
            .attach(
                "test",
                run::Attach {
                    client,
                    service_set: None,
                    frontends: false,
                    env: None,
                    reset: false,
                    redact: None,
                },
            )
            .await
            .expect("the run is going");
        assert!(attached.services.is_empty());
        assert_eq!(workspace.state().clients.len(), 1);
        workspace.detach(client).await;
        assert!(workspace.state().clients.is_empty());

        // Stopped, it is closed, and the registry lets go of it — so that the
        // next client opens a fresh one rather than being handed a dead one.
        workspace.stop().await;
        assert!(workspace.is_closed());
        for _ in 0..100 {
            if registry.get(&dir).is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(registry.get(&dir).is_none());
        let (fresh, opened) = registry.open(&dir).await.unwrap();
        assert!(opened);
        assert!(!Arc::ptr_eq(&workspace, &fresh));
        fresh.stop().await;

        // Its history outlives it: what the runs said is in the store.
        let closed = closed_state(&dir).await;
        assert!(!closed.open);
        assert!(closed.cursor >= fresh.state().cursor);
        drop(cleanup);
    }

    #[tokio::test]
    async fn an_app_that_does_not_parse_is_open_with_what_went_wrong() {
        let (dir, cleanup) = app_on_disk("broken");
        // The same bucket twice: an error the parser reports.
        std::fs::write(
            dir.join("users/api.ts"),
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"avatars\");\n\
             export const b = new Bucket(\"avatars\");\n",
        )
        .unwrap();
        let registry = registry();
        let (workspace, opened) = registry.open(&dir).await.unwrap();
        assert!(opened);
        assert!(!workspace.is_closed(), "errors don't end the run");
        assert!(!workspace.is_serving());
        // What is wrong stays a problem, however far the output goes on.
        let mut changed = workspace.hub().changes();
        while workspace
            .hub()
            .with_state(|s| s.problems().next().is_none())
        {
            changed.changed().await.unwrap();
        }
        let problem = workspace
            .hub()
            .with_state(|s| s.problems().next().cloned())
            .unwrap();
        assert!(problem.detail.contains("already defined"), "{problem:?}");
        assert!(!problem.previous_build, "nothing serves meanwhile");
        // What needs it served is refused with that.
        let refused = call::attach_caller(&registry, &dir, &[], "test")
            .await
            .err()
            .expect("a call to an app that does not parse is refused");
        assert!(refused.message().contains("already defined"), "{refused:?}");
        assert!(!workspace.is_closed());
        workspace.stop().await;
        drop(cleanup);
    }

    #[test]
    fn a_url_names_the_address_behind_it() {
        assert_eq!(
            url_addr("http://127.0.0.1:4000"),
            Some(([127, 0, 0, 1], 4000).into())
        );
        assert_eq!(
            url_addr("http://127.0.0.1:4000/"),
            Some(([127, 0, 0, 1], 4000).into())
        );
        assert_eq!(url_addr(""), None);
        assert_eq!(url_addr("https://example.com"), None);
    }

    /// A port nothing listened on a moment ago.
    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// What `--port <port>` says.
    fn at_port(port: u16) -> port::Wanted {
        port::Wanted::parse("127.0.0.1:4000", &[], &[port.to_string()]).unwrap()
    }

    /// Opens the session of the app at `dir` on a port of its own, as
    /// `choice` says: another free one is tried if the one picked was taken
    /// in the meantime by a test running beside this one.
    async fn open_on_a_port(
        registry: &Arc<Registry>,
        dir: &Path,
        choice: Choice,
    ) -> (Arc<Workspace>, bool, u16) {
        for _ in 0..5 {
            let port = free_port();
            match registry.attach_session(dir, &at_port(port), choice).await {
                Ok((workspace, opened)) => return (workspace, opened, port),
                Err(status) if status.message().contains("could not listen") => continue,
                Err(status) => panic!("{status}"),
            }
        }
        panic!("no port could be had in five tries");
    }

    /// Waits for `port` to be free again: a stopped session's listener is
    /// closed a moment after the session ends.
    async fn freed(port: u16) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "port {port} stayed taken");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// A session listens on the app port it was opened with, and keeps it:
    /// a client that names another is told where the session is and how to
    /// replace it, and `New` does.
    #[tokio::test]
    async fn a_session_owns_the_app_port_it_was_opened_with() {
        let (dir, _cleanup) = app_on_disk("app-port");
        let registry = registry();
        let (workspace, opened, port) = open_on_a_port(&registry, &dir, Choice::Any).await;
        assert!(opened);
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        assert_eq!(workspace.app_addr(), Some(addr));
        assert_eq!(workspace.app_url(), format!("http://127.0.0.1:{port}"));
        assert_eq!(
            workspace.state().started.map(|s| s.proxy_url),
            Some(format!("http://127.0.0.1:{port}"))
        );
        tokio::net::TcpStream::connect(addr)
            .await
            .expect("the app port is bound");

        // A client without flags, or with the session's own port, attaches.
        for wanted in [port::Wanted::default(), at_port(port)] {
            let (again, opened) = registry
                .attach_session(&dir, &wanted, Choice::Any)
                .await
                .unwrap();
            assert!(!opened);
            assert!(Arc::ptr_eq(&workspace, &again));
        }
        let (again, _) = registry
            .attach_session(&dir, &port::Wanted::default(), Choice::Open)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&workspace, &again));

        // Another port is where the session is not.
        let elsewhere = port.wrapping_add(1).max(1);
        for choice in [Choice::Any, Choice::Open] {
            let Err(refused) = registry
                .attach_session(&dir, &at_port(elsewhere), choice)
                .await
            else {
                panic!("a client wanting another port attached");
            };
            assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
            let said = refused.message();
            assert!(said.contains(&format!("http://127.0.0.1:{port}")), "{said}");
            assert!(
                said.contains(&format!("`encore run new --port {elsewhere}`")),
                "{said}"
            );
        }
        assert!(!workspace.is_closed(), "refusing a client leaves it be");

        // `New` replaces it: the old one stopped, and a new one opened
        // where this client wants it.
        let (new, opened, new_port) = open_on_a_port(&registry, &dir, Choice::New).await;
        assert!(opened);
        assert!(workspace.is_closed());
        assert_ne!(new.session, workspace.session);
        assert_eq!(new.app_addr().map(|a| a.port()), Some(new_port));
        new.stop().await;

        // Nothing open: `Open` has nothing to attach to.
        let Err(none) = registry
            .attach_session(&dir, &port::Wanted::default(), Choice::Open)
            .await
        else {
            panic!("attached with nothing open");
        };
        assert_eq!(none.code(), tonic::Code::NotFound);
    }

    /// What read the app chose no port for it: the client that opens its
    /// session does, as it wants.
    #[tokio::test]
    async fn a_read_leaves_the_app_port_to_whoever_opens_the_session() {
        let (dir, _cleanup) = app_on_disk("app-port-read");
        let registry = registry();
        crate::daemon::app_meta(&registry, &dir).await.unwrap();

        let (workspace, opened, port) = open_on_a_port(&registry, &dir, Choice::Any).await;
        assert!(opened);
        assert_eq!(workspace.app_addr().map(|a| a.port()), Some(port));
        workspace.stop().await;
    }

    /// A workspace's next session takes the app port its last one had.
    #[tokio::test]
    async fn a_workspace_takes_its_last_sessions_port_again() {
        let (dir, _cleanup) = app_on_disk("app-port-last");
        let (registry, store) = registry_with_store().await;
        let (first, _, port) = open_on_a_port(&registry, &dir, Choice::Any).await;
        let id = &first.id;
        assert_eq!(
            store.app_port(&id.cluster.name, &id.worktree).unwrap(),
            Some(port),
            "remembered for the workspace"
        );
        first.stop().await;
        freed(port).await;

        let (next, opened) = registry.open(&dir).await.unwrap();
        assert!(opened);
        assert_eq!(next.app_addr().map(|a| a.port()), Some(port));
        next.stop().await;
    }
}
