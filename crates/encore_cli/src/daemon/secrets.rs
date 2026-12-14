//! The team's secret values, fetched from Encore Cloud and kept while an app
//! runs.
//!
//! `encore secret set --type local` stores a value on the platform for everyone;
//! a user secret, in `secrets.user.toml`, overrides it on one machine. This
//! is the half that fetches the shared values, so a teammate who sets one does
//! not have to tell anybody.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use encore_lib::metapb::Secret;
use encore_lib::metapb::secret::Scope as Declared;
use encore_lib::secrets_user::{self, Editor, Scope, UserSecrets};
use encore_platform::secret_values::{self, Fetched, Reason, Values};
use encore_platform::secrets as cloud_secrets;
use encore_platform::{
    AuthError, CredentialStore, PlatformClient, PlatformConfig, PlatformError, TokenSource,
};
use tokio_util::sync::CancellationToken;

/// How often a running app's values are re-checked.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// How long a single fetch may take before it is abandoned.
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// What one app's values look like right now.
#[derive(Debug, Clone, Default)]
struct Entry {
    values: Values,
    etag: Option<String>,
}

/// The on-disk form, deliberately compatible with the Go daemon's.
///
/// Same path, and the two fields it wrote under the names it wrote them. The Go
/// daemon ignores fields it does not know, so `etag` is invisible to it, and
/// both implementations treat an unreadable file as absent — so the worst a
/// disagreement can cost is one extra fetch.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Cached {
    #[serde(rename = "Synced")]
    synced: chrono::DateTime<chrono::Utc>,
    #[serde(rename = "Values", default)]
    values: Values,
    /// v2 only; absent in anything the Go daemon wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
}

/// Why a fetch produced no values, when it produced none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missed {
    /// The app is not on Encore Cloud.
    NotLinked,
    /// Nobody is logged in.
    NotLoggedIn,
    /// The platform could not be reached, or refused.
    Unreachable(String),
}

impl Missed {
    /// Why no token could be had.
    ///
    /// Matched on the variant, not on the message: a reworded error must not
    /// silently reclassify a logged-out developer as an unreachable platform,
    /// and nothing would fail if it did.
    fn no_token(err: AuthError) -> Self {
        match err {
            // No credentials at all, or credentials the platform refused to
            // renew — which it then deleted, so this machine is logged out
            // either way and `encore auth login` is the fix for both.
            AuthError::NotLoggedIn | AuthError::SessionExpired => Missed::NotLoggedIn,
            // Anything else — an unreadable credential file, a platform that
            // could not be reached to refresh — names its own cause better than
            // a guess would.
            other => Missed::Unreachable(other.to_string()),
        }
    }

    /// Why the platform would not hand the values over.
    ///
    /// A refusal here is *not* being logged out: it arrives only after a token
    /// was obtained and refreshed, so the credentials are good and it is this
    /// app that is out of reach — no access to it, or an `encore.app.json` naming
    /// somebody else's. Saying "not logged in" would send the developer to log
    /// in again and get the identical warning back.
    fn refused(err: PlatformError) -> Self {
        if err.http_status() == Some(401) || err.http_status() == Some(403) {
            return Missed::Unreachable("access denied".to_owned());
        }
        Missed::Unreachable(err.to_string())
    }

    /// What to tell the developer, or `None` when there is nothing worth saying.
    pub fn warning(&self) -> Option<String> {
        match self {
            Missed::NotLinked => None,
            Missed::NotLoggedIn => Some(
                "not logged in to the Encore Platform, so only this machine's secret values are used"
                    .to_owned(),
            ),
            Missed::Unreachable(why) => Some(format!(
                "could not fetch shared secret values from the Encore Platform ({why}); using this machine's values"
            )),
        }
    }
}

/// Fetches and holds the values Encore Cloud supplies for local runs.
impl std::fmt::Debug for SecretManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretManager")
            .field("connected", &self.platform.is_some())
            .field("running", &self.polled())
            .finish_non_exhaustive()
    }
}

/// How many announced changes a slow listener may fall behind by before it
/// is told it missed some (and checks everything).
const CHANGES_BUFFER: usize = 16;

pub struct SecretManager {
    /// `None` when no platform client could be built at all, which makes every
    /// fetch a no-op rather than a repeated failure.
    platform: Option<Platform>,
    known: Mutex<HashMap<String, Entry>>,
    /// When each app's values were last fetched or found current.
    checked: Mutex<HashMap<String, chrono::DateTime<chrono::Utc>>>,
    /// Apps with a live run, and how many — two runs of one app must not
    /// un-enrol each other when the first ends.
    running: Mutex<HashMap<String, usize>>,
    /// One fetch of an app at a time ([`fetch_lock`](Self::fetch_lock)).
    fetching: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    cache_dir: Option<PathBuf>,
    /// Announces each app whose values have changed, so that what was
    /// started with the old ones can be told it is behind.
    changed: tokio::sync::broadcast::Sender<String>,
}

/// The client and credentials, when there are any.
struct Platform {
    client: PlatformClient,
    tokens: TokenSource,
}

impl SecretManager {
    /// Builds a manager for this machine.
    ///
    /// Never fails: a missing credential file or an unusable platform URL means
    /// shared values are unavailable, which is a warning at the point of use and
    /// not a reason the daemon cannot start.
    pub fn new(version: &str) -> Self {
        let platform = Self::connect(version);
        if platform.is_none() {
            tracing::debug!("no Encore Platform client; shared secret values are unavailable");
        }
        SecretManager {
            platform,
            known: Mutex::new(HashMap::new()),
            checked: Mutex::new(HashMap::new()),
            running: Mutex::new(HashMap::new()),
            fetching: Mutex::new(HashMap::new()),
            cache_dir: cache_dir(),
            changed: tokio::sync::broadcast::Sender::new(CHANGES_BUFFER),
        }
    }

    fn connect(version: &str) -> Option<Platform> {
        let config = PlatformConfig::from_env(version).ok()?;
        let client = PlatformClient::new(config).ok()?;
        let store = CredentialStore::from_env().ok()?;
        let tokens = TokenSource::new(store, client.clone());
        Some(Platform { client, tokens })
    }

    /// A manager with no platform and no cache, for tests and for a daemon
    /// running without an account.
    ///
    /// Every [`prime`](Self::prime) of a linked app answers
    /// [`Missed::NotLoggedIn`] without a request, and no cache file is read or
    /// written. Only Encore Cloud's half of the values is gone: an app still
    /// gets everything `secrets.user.toml` supplies, which
    /// [`SecretsForRun::current`] reads without asking this. The in-memory
    /// values work too, so a test can [`store`](Self::store) what it wants an
    /// app to see from the platform.
    pub fn offline() -> Self {
        SecretManager {
            platform: None,
            known: Mutex::new(HashMap::new()),
            checked: Mutex::new(HashMap::new()),
            running: Mutex::new(HashMap::new()),
            fetching: Mutex::new(HashMap::new()),
            cache_dir: None,
            changed: tokio::sync::broadcast::Sender::new(CHANGES_BUFFER),
        }
    }

    /// Fetches `app`'s values now, so a starting command has a complete set.
    ///
    /// Returns why not, when it could not. An empty `app` means an unlinked app.
    pub async fn prime(&self, app: &str, reason: Reason) -> Result<(), Missed> {
        if app.is_empty() {
            return Err(Missed::NotLinked);
        }

        // The disk cache is what makes an offline run work at all, so it is read
        // before the platform is tried rather than only after a failure.
        self.promote_from_disk(app);

        let platform = self.platform.as_ref().ok_or(Missed::NotLoggedIn)?;
        let token = tokio::time::timeout(FETCH_TIMEOUT, platform.tokens.access_token())
            .await
            .map_err(|_| Missed::Unreachable("timed out".to_owned()))?
            .map_err(Missed::no_token)?;

        // From the ETag sent to what the reply leaves, nobody else fetches
        // the app: a reply to an older request must not replace what a newer
        // one stored. Whoever waited sends the ETag that left, so the wait
        // costs them an unchanged reply.
        let lock = self.fetch_lock(app);
        let _fetching = lock.lock().await;
        let known = self.etag_of(app);
        let fetched = tokio::time::timeout(
            FETCH_TIMEOUT,
            secret_values::fetch(&platform.client, &token, app, known.as_deref(), reason),
        )
        .await
        .map_err(|_| Missed::Unreachable("timed out".to_owned()))?
        .map_err(Missed::refused)?;

        match fetched {
            // The values we have are current; nothing to store and nothing was
            // decrypted to tell us so.
            Fetched::Unchanged => {}
            Fetched::Values { values, etag } => self.store(app, Entry { values, etag }),
        }
        self.mark_checked(app, chrono::Utc::now());
        Ok(())
    }

    /// What a fetch of `app` holds while it is in flight. The run starting,
    /// the poller, a sync from the dashboard and a run following its app
    /// being linked may all fetch one app at once.
    fn fetch_lock(&self, app: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut fetching = self
            .fetching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(fetching.entry(app.to_owned()).or_default())
    }

    /// When `app`'s values were last fetched or found current: in this
    /// session, or else when the disk cache was written.
    pub fn checked_at(&self, app: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        self.checked.lock().ok()?.get(app).copied()
    }

    fn mark_checked(&self, app: &str, at: chrono::DateTime<chrono::Utc>) {
        if let Ok(mut checked) = self.checked.lock() {
            let last = checked.entry(app.to_owned()).or_insert(at);
            *last = (*last).max(at);
        }
    }

    /// The secret values known for `app`, by scope: app-wide ones by name, and
    /// each service's own under its service, as `secrets.user.toml` holds them.
    ///
    /// The platform keys a service's own value `<service>.<name>`
    /// ([`cloud_secrets::split_key`]). Infrastructure overrides
    /// (`sqldb::<database>`) ride along on the same reply, but they are not
    /// secrets and must not reach an app as one: they are
    /// [`external_databases`](Self::external_databases).
    pub fn cloud_values(&self, app: &str) -> UserSecrets {
        let mut by_scope = UserSecrets::default();
        for (key, value) in self.known(app) {
            if secret_values::is_infra_key(&key) {
                continue;
            }
            match cloud_secrets::split_key(&key) {
                (Some(service), name) => {
                    by_scope
                        .services
                        .entry(service.to_owned())
                        .or_default()
                        .insert(name.to_owned(), value);
                }
                (None, _) => {
                    by_scope.shared.insert(key, value);
                }
            }
        }
        by_scope
    }

    /// The connection strings of the databases `app`'s team points elsewhere
    /// for local development, by database: its `sqldb::<database>` values
    /// (see [`crate::daemon::external_databases`]).
    ///
    /// Contacts nothing. What the last fetch cached on disk is read when
    /// nothing is known yet, so that a command which doesn't fetch, such as
    /// `encore postgres shell`, still finds a database that isn't Encore's.
    pub fn external_databases(&self, app: &str) -> std::collections::BTreeMap<String, String> {
        if app.is_empty() {
            return Default::default();
        }
        self.promote_from_disk(app);
        self.known(app)
            .into_iter()
            .filter_map(|(key, value)| {
                let database = key.strip_prefix(secret_values::INFRA_PREFIX)?;
                Some((database.to_owned(), value))
            })
            .collect()
    }

    /// Has `app`'s values be `values`, as if Encore Cloud had given them.
    #[cfg(test)]
    pub(crate) fn store_values<'a>(
        &self,
        app: &str,
        values: impl IntoIterator<Item = (&'a str, String)>,
    ) {
        let values = values
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect();
        self.store(app, Entry { values, etag: None });
    }

    /// The values known for `app`, without contacting anything.
    ///
    /// What a service reads when it starts or restarts, which is why it must not
    /// block: a reload happens on a keystroke.
    pub fn known(&self, app: &str) -> Values {
        if app.is_empty() {
            return Values::new();
        }
        self.known
            .lock()
            .map(|known| {
                known
                    .get(app)
                    .map(|entry| entry.values.clone())
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }

    /// Marks `app` as running, so its values are kept current.
    ///
    /// A run takes [`SecretsForRun::enrolled`] instead, which withdraws when the
    /// run ends even if it ends by panicking.
    pub fn enroll(&self, app: &str) {
        if app.is_empty() {
            return;
        }
        if let Ok(mut running) = self.running.lock() {
            *running.entry(app.to_owned()).or_insert(0) += 1;
        }
    }

    /// Marks one run of `app` as finished.
    pub fn withdraw(&self, app: &str) {
        if let Ok(mut running) = self.running.lock()
            && let Some(count) = running.get_mut(app)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                running.remove(app);
            }
        }
    }

    /// Which apps are currently polled.
    fn polled(&self) -> Vec<String> {
        self.running
            .lock()
            .map(|running| running.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Re-checks every running app's values until `shutdown` is cancelled.
    pub fn spawn_poller(self: &Arc<Self>, shutdown: CancellationToken) {
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(POLL_INTERVAL);
            // The first tick fires immediately; every app was primed as it
            // started, so skip it.
            ticks.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = ticks.tick() => {}
                }
                for app in manager.polled() {
                    if let Err(missed) = manager.prime(&app, Reason::Polling).await {
                        tracing::warn!(app, ?missed, "could not refresh secret values");
                    }
                }
            }
        });
    }

    fn etag_of(&self, app: &str) -> Option<String> {
        self.known
            .lock()
            .ok()
            .and_then(|known| known.get(app).and_then(|entry| entry.etag.clone()))
    }

    fn store(&self, app: &str, entry: Entry) {
        let changed = match self.known.lock() {
            Ok(mut known) => {
                let changed = known.get(app).map(|old| &old.values) != Some(&entry.values);
                known.insert(app.to_owned(), entry.clone());
                changed
            }
            Err(_) => false,
        };
        self.write_to_disk(app, &entry);
        if changed {
            // Nobody listening is not an error.
            let _ = self.changed.send(app.to_owned());
        }
    }

    /// Each app whose values change from here on, as they do.
    pub fn changes(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.changed.subscribe()
    }

    /// Test-only: takes `values` as `app`'s, as a fetch that found them
    /// would — a sync from the dashboard, say.
    #[cfg(test)]
    pub(crate) fn supply(&self, app: &str, values: Values) {
        self.store(app, Entry { values, etag: None });
    }

    /// Reads the disk cache into memory when nothing is known yet.
    ///
    /// Only when nothing is known: what is in memory came from this session and
    /// is never older than the file.
    fn promote_from_disk(&self, app: &str) {
        if self.known.lock().is_ok_and(|known| known.contains_key(app)) {
            return;
        }
        let Some(cached) = self.read_from_disk(app) else {
            return;
        };
        if let Ok(mut known) = self.known.lock() {
            known.entry(app.to_owned()).or_insert(Entry {
                values: cached.values,
                etag: cached.etag,
            });
        }
        // The file is written whenever the values change, so they were current
        // then.
        self.mark_checked(app, cached.synced);
    }

    fn path_for(&self, app: &str) -> Option<PathBuf> {
        if app.is_empty() || app.contains('/') || app.contains('\\') || app.contains("..") {
            return None;
        }
        Some(self.cache_dir.as_ref()?.join(format!("{app}.json")))
    }

    fn read_from_disk(&self, app: &str) -> Option<Cached> {
        let path = self.path_for(app)?;
        let text = std::fs::read_to_string(path).ok()?;
        // An unreadable cache is treated as absent: it is an optimisation, and
        // failing a run over it would be absurd.
        serde_json::from_str(&text).ok()
    }

    fn write_to_disk(&self, app: &str, entry: &Entry) {
        let Some(path) = self.path_for(app) else {
            return;
        };
        let cached = Cached {
            synced: chrono::Utc::now(),
            values: entry.values.clone(),
            etag: entry.etag.clone(),
        };
        if let Err(err) = write_private(&path, &cached) {
            tracing::debug!(?err, "could not cache secret values");
        }
    }
}

/// Where the cache lives: the same directory the Go daemon used.
fn cache_dir() -> Option<PathBuf> {
    let dir = encore_lib::paths::cache_dir()?.join("secrets");
    if let Err(err) = std::fs::create_dir_all(&dir) {
        tracing::debug!(?err, "could not create the secret cache directory");
        return None;
    }
    // The directory holds plaintext secret values, so it is closed to other
    // users even if it already existed with looser permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Some(dir)
}

/// Writes `cached` where only its owner can read it.
fn write_private(path: &std::path::Path, cached: &Cached) -> std::io::Result<()> {
    let json = serde_json::to_vec(cached)?;
    std::fs::write(path, json)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Keeps a run's app in the polled set for as long as the run holds this:
/// under the id the app has now, which moves when it is linked or unlinked
/// ([`SecretsForRun::relink`]).
pub struct Enrolled {
    secrets: Arc<SecretsForRun>,
}

impl Enrolled {
    fn new(secrets: Arc<SecretsForRun>) -> Self {
        {
            let mut link = secrets.link();
            secrets.manager.enroll(&link.app_id);
            link.enrolled += 1;
        }
        Enrolled { secrets }
    }
}

impl Drop for Enrolled {
    fn drop(&mut self) {
        let mut link = self.secrets.link();
        self.secrets.manager.withdraw(&link.app_id);
        link.enrolled = link.enrolled.saturating_sub(1);
    }
}

/// The app's id on Encore Cloud, to fetch its shared secret values with.
/// Empty when it is not linked, or when its settings turn the fetch off
/// (`secrets.cloud`): either way only `secrets.user.toml` supplies values, and
/// nothing warns about a login there was never going to be.
///
/// Settings that cannot be read leave the fetch on, the default: a run reports
/// them where it reads the rest of its settings. An Encore v1 checkout not yet
/// upgraded has its id in `encore.app`, also beside an `encore.app.json`.
pub(crate) fn cloud_app_id(app_root: &std::path::Path) -> String {
    let fetch = encore_lib::settings::ResolvedSettings::for_app(app_root)
        .map_err(|err| err.to_string())
        .and_then(|settings| settings.secrets_cloud().map_err(|err| err.to_string()))
        .unwrap_or_else(|err| {
            tracing::debug!(app_root = %app_root.display(), "secrets.cloud: {err}");
            true
        });
    if !fetch {
        return String::new();
    }
    use encore_lib::manifest::AppManifest;
    let legacy = app_root.join(AppManifest::LEGACY_RELATIVE_PATH);
    let v1 = legacy.is_file() && crate::v1::is_v1_upgrade_root(app_root);
    let manifest = match !v1 && app_root.join(AppManifest::RELATIVE_PATH).is_file() {
        true => AppManifest::load(app_root),
        false => AppManifest::load_file(&legacy),
    };
    manifest.map(|manifest| manifest.app_id).unwrap_or_default()
}

/// One app's secret values, for as long as a command needs them.
///
/// Everything a command does with secrets goes through this: fetch once at
/// startup ([`prime`](Self::prime)), stay in the poller's set while the app runs
/// ([`enrolled`](Self::enrolled)), and resolve the values a service starting now
/// should see ([`current`](Self::current)). Resolved on each call rather than
/// captured, so a value the poller picked up reaches the app at its next reload
/// — and so does an edit to `secrets.user.toml`, which is re-read here rather
/// than cached. Which app's values those are is read as the command starts,
/// and again whenever a run is told it may have changed
/// ([`relink`](Self::relink)).
#[derive(Debug)]
pub struct SecretsForRun {
    app_root: PathBuf,
    link: Mutex<Link>,
    manager: Arc<SecretManager>,
    /// Whether what it resolves for runs under test: a test session's
    /// services see the values a test process does.
    tests: bool,
}

/// Which app a command's values are Encore Cloud's for, and how many
/// [`Enrolled`] guards keep it polled.
#[derive(Debug, Default)]
struct Link {
    app_id: String,
    enrolled: usize,
}

impl Default for SecretsForRun {
    /// Resolves nothing: no app root to read a file from, so no cloud id to
    /// fetch with. What a test gets unless it says otherwise.
    fn default() -> Self {
        SecretsForRun::new(PathBuf::new(), Arc::new(SecretManager::offline()))
    }
}

impl SecretsForRun {
    pub fn new(app_root: PathBuf, manager: Arc<SecretManager>) -> Self {
        SecretsForRun {
            link: Mutex::new(Link {
                app_id: cloud_app_id(&app_root),
                enrolled: 0,
            }),
            app_root,
            manager,
            tests: false,
        }
    }

    /// The secrets of a test session of the app at `app_root`: what a
    /// service starting in it sees is what a test process does
    /// ([`for_tests`](Self::for_tests)).
    pub fn for_test_session(app_root: PathBuf, manager: Arc<SecretManager>) -> Self {
        SecretsForRun {
            tests: true,
            ..Self::new(app_root, manager)
        }
    }

    /// Fetches the shared values now, so a starting app has a complete set.
    pub async fn prime(&self) -> Option<String> {
        self.manager
            .prime(&self.app_id(), Reason::Starting)
            .await
            .err()?
            .warning()
    }

    /// The manager it resolves the values from.
    pub fn manager(&self) -> &SecretManager {
        &self.manager
    }

    /// The app's Encore Cloud id, as [`changes`](Self::changes) names it.
    /// Empty for an unlinked app.
    pub fn app_id(&self) -> String {
        self.link().app_id.clone()
    }

    /// Reads the app's Encore Cloud id again: it changes when the app is
    /// linked or unlinked (`encore.app.json`), or its fetch is turned on or
    /// off (`secrets.cloud`), while it runs. Returns whether it changed. The
    /// values resolved from then on are the new id's, and the poller polls
    /// it instead of the old one; but nothing has fetched them yet, which is
    /// [`prime`](Self::prime)'s.
    pub fn relink(&self) -> bool {
        let now = cloud_app_id(&self.app_root);
        let mut link = self.link();
        if link.app_id == now {
            return false;
        }
        // What an earlier fetch of the app left on disk, until the platform
        // says otherwise.
        self.manager.promote_from_disk(&now);
        for _ in 0..link.enrolled {
            self.manager.withdraw(&link.app_id);
            self.manager.enroll(&now);
        }
        link.app_id = now;
        true
    }

    fn link(&self) -> std::sync::MutexGuard<'_, Link> {
        self.link
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Each app whose Encore Cloud values change from here on: this one's,
    /// among others'. `secrets.user.toml` is the run's file watcher's.
    pub fn changes(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.manager.changes()
    }

    /// Keeps this app in the poller's set until the guard is dropped.
    pub fn enrolled(self: &Arc<Self>) -> Enrolled {
        Enrolled::new(Arc::clone(self))
    }

    /// The values a service starting now should see: a run's, or in a test
    /// session the ones a test process sees. A `secrets.test.toml` that does
    /// not parse is then treated as empty: the session checks it as it
    /// starts serving, with [`for_tests`](Self::for_tests), and says so.
    pub fn current(&self) -> encore_lib::secrets_user::UserSecrets {
        if self.tests {
            return self.for_tests().unwrap_or_else(|err| {
                tracing::error!("{err}");
                self.run_values()
            });
        }
        self.run_values()
    }

    /// The values a run's services see: `secrets.user.toml` over the ones
    /// Encore Cloud shares.
    fn run_values(&self) -> encore_lib::secrets_user::UserSecrets {
        // A malformed file is reported and treated as empty rather than failing
        // the run: the app's secret reads then fail individually, naming the
        // secret, which points at the problem far better than a dead run.
        let file = encore_lib::secrets_user::load(&self.app_root).unwrap_or_else(|err| {
            tracing::error!("{err}");
            Default::default()
        });
        file.over(self.cloud_base())
    }

    /// The values a test process should see: `secrets.test.user.toml` over
    /// `secrets.test.toml` over [`current`](Self::current). A secret the
    /// committed file holds has its value on every machine but one whose own
    /// test file says otherwise; one neither holds gets the value a run would.
    ///
    /// Unlike `secrets.user.toml`, a malformed test file is an error: a test
    /// run that went ahead without it would fail on values that only look
    /// wrong.
    pub fn for_tests(&self) -> Result<UserSecrets, secrets_user::Error> {
        Ok(secrets_user::load_test(&self.app_root)?.over(self.run_values()))
    }

    /// The connection strings of the databases the app's team points
    /// elsewhere for local development, by database, as a process starting
    /// now should reach them: none in a test session, whose databases are
    /// its own.
    pub fn external_databases(&self) -> std::collections::BTreeMap<String, String> {
        if self.tests {
            return Default::default();
        }
        self.manager.external_databases(&self.app_id())
    }

    /// The platform's values by scope, minus the things on that endpoint that
    /// are not secrets.
    fn cloud_base(&self) -> UserSecrets {
        self.manager.cloud_values(&self.app_id())
    }
}

/// Where one secret the app declares gets its value for local development.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Source {
    pub name: String,
    /// The service whose own secret it is; `None` for an app-wide one.
    pub service: Option<String>,
    /// Whether this machine's `secrets.user.toml` has a value for it.
    pub user: bool,
    /// Whether Encore Cloud's values have one.
    pub cloud: bool,
    /// Whether the secret is declared optional (`OptionalSecret`).
    pub optional: bool,
    /// For an optional secret, the envset expression of environments where it
    /// is still required to be set, if any.
    pub required_in: Option<String>,
}

/// Where each of `declared` gets its value, in the same order: from `user`,
/// this machine's file, or `cloud`, Encore Cloud's values.
pub(crate) fn sources(declared: &[Secret], user: &UserSecrets, cloud: &UserSecrets) -> Vec<Source> {
    declared
        .iter()
        .map(|secret| {
            let service = match &secret.scope {
                Some(Declared::Local(scope)) => Some(scope.service.clone()),
                _ => None,
            };
            Source {
                name: secret.name.clone(),
                user: user.get(service.as_deref(), &secret.name).is_some(),
                cloud: cloud.get(service.as_deref(), &secret.name).is_some(),
                optional: secret.optional,
                required_in: secret.required_in.as_ref().map(|e| e.source.clone()),
                service,
            }
        })
        .collect()
}

/// Where in `secrets.user.toml` a value of `name` goes so that the services
/// declaring it read it: a secret a service declares for itself is read from
/// that service's table only, never from `[shared]`.
pub(crate) fn scope_to_set(
    declared: &[Secret],
    name: &str,
    service: Option<String>,
) -> Result<Scope, String> {
    let declarations: Vec<&Secret> = declared.iter().filter(|s| s.name == name).collect();
    if declarations.is_empty() {
        let mut names: Vec<&str> = declared.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        return Err(match names.as_slice() {
            [] => format!("the app does not declare any secrets (cannot set {name:?})"),
            names => format!(
                "secret {name:?} is not declared by this app; declared secrets: {}",
                names.join(", ")
            ),
        });
    }
    let services: Vec<&str> = declarations
        .iter()
        .filter_map(|s| match &s.scope {
            Some(Declared::Local(scope)) => Some(scope.service.as_str()),
            _ => None,
        })
        .collect();
    let app_wide = declarations.len() > services.len();
    match service {
        Some(service) if services.contains(&service.as_str()) => Ok(Scope::Service(service)),
        Some(service) if services.is_empty() => Err(format!(
            "{name} is an app-wide secret, not scoped to service {service}; omit `service`"
        )),
        Some(service) => Err(format!(
            "service {service} does not declare {name}; declared by {}",
            services.join(", ")
        )),
        None if app_wide => Ok(Scope::Shared),
        None => match services.as_slice() {
            [only] => Ok(Scope::Service(only.to_string())),
            many => Err(format!(
                "`service` is required: {name} is declared separately by {}",
                many.join(", ")
            )),
        },
    }
}

/// Held while the daemon edits a `secrets.user.toml`, which is read whole
/// and written back: two edits at once would lose one of them.
static USER_EDITS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Sets `name` to `value` in the app's `secrets.user.toml`, where `scope`
/// says, and keeps the file out of git. Returns whether it replaced a value,
/// and the file's path.
pub(crate) fn set_user(
    app_root: &std::path::Path,
    scope: &Scope,
    name: &str,
    value: &str,
) -> Result<(bool, PathBuf), String> {
    // An app made before the rule existed, or by something other than `encore
    // app init`, is the one at risk. The rule comes first: a value isn't
    // written where git would pick it up.
    crate::app::gitignore::ensure_entries(app_root, &[secrets_user::FILE]).map_err(|err| {
        format!(
            "could not add {} to .gitignore, so the value was not saved: {err}",
            secrets_user::FILE
        )
    })?;
    let _edit = USER_EDITS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut editor = Editor::open(app_root).map_err(|err| err.to_string())?;
    let replaced = editor.set(scope, name, value).is_some();
    editor.save().map_err(|err| err.to_string())?;
    Ok((replaced, editor.path().to_path_buf()))
}

/// Removes `name` from the app's `secrets.user.toml`, where `scope` says.
/// Returns whether there was a value to remove.
pub(crate) fn unset_user(
    app_root: &std::path::Path,
    scope: &Scope,
    name: &str,
) -> Result<bool, String> {
    let _edit = USER_EDITS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut editor = Editor::open(app_root).map_err(|err| err.to_string())?;
    let removed = editor.unset(scope, name).is_some();
    if removed {
        editor.save().map_err(|err| err.to_string())?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_platform::ApiError;

    fn values(pairs: &[(&str, &str)]) -> Values {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// An app directory linked to `app_id`, which is where [`SecretsForRun`]
    /// reads the id it fetches with.
    fn linked_app(app_id: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("encore.app.json"),
            format!("{{\"id\": \"{app_id}\"}}"),
        )
        .unwrap();
        dir
    }

    #[test]
    fn a_v1_app_takes_its_cloud_id_from_encore_app() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("encore.app"),
            r#"{"id": "v1-app", "lang": "typescript"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"dependencies": {"encore.dev": "^1.50.0"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("encore.app.json"), r#"{"id": "other"}"#).unwrap();
        assert_eq!(cloud_app_id(root), "v1-app");
        // Upgraded, the v2 manifest's.
        std::fs::remove_file(root.join("encore.app")).unwrap();
        assert_eq!(cloud_app_id(root), "other");
    }
    #[test]
    fn an_offline_manager_knows_nothing_and_never_fails() {
        let manager = SecretManager::offline();
        assert!(manager.known("shop-a4b2").is_empty());
    }

    #[tokio::test]
    async fn an_unlinked_app_is_not_a_failure_worth_reporting() {
        let manager = SecretManager::offline();
        let missed = manager.prime("", Reason::Starting).await.unwrap_err();
        assert_eq!(missed, Missed::NotLinked);
        assert_eq!(missed.warning(), None, "the normal state of a local app");
    }

    #[tokio::test]
    async fn being_logged_out_is_worth_saying_once() {
        let manager = SecretManager::offline();
        let missed = manager
            .prime("shop-a4b2", Reason::Starting)
            .await
            .unwrap_err();
        assert_eq!(missed, Missed::NotLoggedIn);
        assert!(missed.warning().unwrap().contains("this machine"));
    }

    #[test]
    fn an_unreachable_platform_says_so_without_blaming_the_developer() {
        let missed = Missed::Unreachable("connection refused".to_owned());
        let warning = missed.warning().unwrap();
        assert!(warning.contains("connection refused"), "{warning}");
        assert!(warning.contains("using this machine's values"), "{warning}");
    }

    /// Both ways of having no usable credentials, which `encore auth login`
    /// fixes. A session the platform refused to renew has been deleted, so the
    /// machine is as logged out as one that never had credentials.
    #[test]
    fn having_no_usable_credentials_is_being_logged_out() {
        assert_eq!(
            Missed::no_token(AuthError::NotLoggedIn),
            Missed::NotLoggedIn
        );
        assert_eq!(
            Missed::no_token(AuthError::SessionExpired),
            Missed::NotLoggedIn
        );
    }

    /// Anything else that stopped a token from being issued names its own
    /// cause, rather than being reported as a state the developer is in.
    #[test]
    fn another_reason_for_no_token_is_reported_as_it_is() {
        let missed = Missed::no_token(AuthError::TimedOut);
        assert_eq!(missed, Missed::Unreachable(AuthError::TimedOut.to_string()));
        assert!(missed.warning().unwrap().contains("in time"));
    }

    /// A refusal arrives only after a token was issued, so the credentials are
    /// good and it is the app that is out of reach. Reporting "not logged in"
    /// would send the developer to log in again for nothing.
    #[test]
    fn a_refused_request_is_not_reported_as_being_logged_out() {
        for status in [401, 403] {
            let missed = Missed::refused(PlatformError::Api(ApiError {
                status,
                code: "permission_denied".to_owned(),
                detailed_error: String::new(),
                detail: None,
            }));
            assert_eq!(missed, Missed::Unreachable("access denied".to_owned()));
            assert_ne!(missed, Missed::NotLoggedIn, "{status}");
        }
    }

    /// The commonest one in practice: an `encore.app.json` naming an app this
    /// account cannot see. The platform's own words are the useful part.
    #[test]
    fn any_other_refusal_carries_what_the_platform_said() {
        let missed = Missed::refused(PlatformError::Api(ApiError {
            status: 404,
            code: "not_found".to_owned(),
            detailed_error: "app not found".to_owned(),
            detail: None,
        }));
        let warning = missed.warning().expect("worth saying");
        assert!(warning.contains("app not found"), "{warning}");
    }

    /// Two fetches of one app take turns, so the reply to the older cannot
    /// land after the newer's; fetches of two apps do not wait on each other.
    #[tokio::test]
    async fn one_app_is_fetched_once_at_a_time() {
        let manager = SecretManager::offline();
        let first = manager.fetch_lock("shop-a4b2");
        let _fetching = first.lock().await;
        assert!(manager.fetch_lock("shop-a4b2").try_lock().is_err());
        assert!(manager.fetch_lock("blog-c3d4").try_lock().is_ok());
    }

    /// The set v1 never shrank. An app that stopped running must leave it.
    #[test]
    fn only_running_apps_are_polled() {
        let manager = SecretManager::offline();
        assert!(manager.polled().is_empty());

        manager.enroll("shop-a4b2");
        manager.enroll("other-app");
        assert_eq!(manager.polled().len(), 2);

        manager.withdraw("shop-a4b2");
        assert_eq!(manager.polled(), vec!["other-app".to_owned()]);

        manager.withdraw("other-app");
        assert!(manager.polled().is_empty());
    }

    /// Two runs of one app are common — a second terminal, a worktree — and the
    /// first to end must not stop the other's refreshes.
    #[test]
    fn a_second_run_keeps_the_app_enrolled() {
        let manager = SecretManager::offline();
        manager.enroll("shop-a4b2");
        manager.enroll("shop-a4b2");
        assert_eq!(manager.polled().len(), 1);

        manager.withdraw("shop-a4b2");
        assert_eq!(
            manager.polled(),
            vec!["shop-a4b2".to_owned()],
            "one run ended, the other is still going"
        );

        manager.withdraw("shop-a4b2");
        assert!(manager.polled().is_empty());
    }

    /// An unbalanced withdraw must not make the count wrap around and pin the
    /// app in the set forever.
    #[test]
    fn withdrawing_more_than_was_enrolled_is_harmless() {
        let manager = SecretManager::offline();
        manager.withdraw("never-enrolled");
        manager.enroll("shop-a4b2");
        manager.withdraw("shop-a4b2");
        manager.withdraw("shop-a4b2");
        assert!(manager.polled().is_empty());
    }

    /// The guard is what makes the withdrawal happen however the run ends.
    #[test]
    fn the_guard_withdraws_when_the_run_ends() {
        let manager = Arc::new(SecretManager::offline());
        let dir = linked_app("shop-a4b2");
        let secrets = Arc::new(SecretsForRun::new(
            dir.path().to_path_buf(),
            Arc::clone(&manager),
        ));
        {
            let _held = secrets.enrolled();
            assert_eq!(manager.polled(), vec!["shop-a4b2".to_owned()]);
        }
        assert!(manager.polled().is_empty());
    }

    /// An app linked while it runs is that app from then on: its values are
    /// the platform's for it, and it is that id the poller keeps current —
    /// until the run ends, however its id has moved meanwhile.
    #[test]
    fn a_run_follows_its_app_being_linked_and_unlinked() {
        let manager = Arc::new(SecretManager::offline());
        manager.store(
            "shop-a4b2",
            Entry {
                values: values(&[("Shared", "from-cloud")]),
                etag: None,
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(SecretsForRun::new(
            dir.path().to_path_buf(),
            Arc::clone(&manager),
        ));
        let held = secrets.enrolled();
        assert_eq!(secrets.app_id(), "");
        assert!(!secrets.current().shared.contains_key("Shared"));
        assert!(!secrets.relink(), "nothing changed");

        let manifest = dir.path().join("encore.app.json");
        std::fs::write(&manifest, r#"{"id": "shop-a4b2"}"#).unwrap();
        assert!(secrets.relink());
        assert_eq!(secrets.app_id(), "shop-a4b2");
        assert_eq!(secrets.current().shared["Shared"], "from-cloud");
        assert_eq!(manager.polled(), vec!["shop-a4b2".to_owned()]);
        assert!(!secrets.relink(), "linked already");

        std::fs::write(&manifest, "{}").unwrap();
        assert!(secrets.relink());
        assert_eq!(secrets.app_id(), "");
        assert!(!secrets.current().shared.contains_key("Shared"));
        assert!(manager.polled().is_empty());

        std::fs::write(&manifest, r#"{"id": "shop-a4b2"}"#).unwrap();
        assert!(secrets.relink());
        drop(held);
        assert!(manager.polled().is_empty(), "withdrawn under the id it has");
    }

    /// Priming reports what to tell the developer instead of only logging it,
    /// which is what lets the caller show it wherever the terminal is.
    #[tokio::test]
    async fn priming_a_linked_app_reports_what_to_say() {
        let dir = linked_app("shop-a4b2");
        let secrets =
            SecretsForRun::new(dir.path().to_path_buf(), Arc::new(SecretManager::offline()));
        let warning = secrets.prime().await.expect("logged out is worth saying");
        assert!(warning.contains("Encore Platform"), "{warning}");
    }

    #[tokio::test]
    async fn priming_an_unlinked_app_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let secrets =
            SecretsForRun::new(dir.path().to_path_buf(), Arc::new(SecretManager::offline()));
        assert_eq!(secrets.prime().await, None);
    }

    /// CI with no login turns the fetch off: a linked app then says nothing
    /// about Encore Cloud and runs on its file alone, whatever the platform
    /// would have supplied.
    #[tokio::test]
    async fn a_linked_app_with_the_cloud_off_uses_its_file_alone() {
        let manager = Arc::new(SecretManager::offline());
        manager.store(
            "shop-a4b2",
            Entry {
                values: values(&[("Shared", "from-cloud")]),
                etag: None,
            },
        );
        let dir = linked_app("shop-a4b2");
        std::fs::create_dir(dir.path().join(".encore")).unwrap();
        std::fs::write(
            dir.path().join(".encore/settings.toml"),
            "[secrets]\ncloud = false\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::FILE),
            "[shared]\nMine = \"m\"\n",
        )
        .unwrap();

        let secrets = SecretsForRun::new(dir.path().to_path_buf(), Arc::clone(&manager));
        assert_eq!(secrets.prime().await, None);
        assert_eq!(secrets.app_id(), "");
        let current = secrets.current();
        assert_eq!(current.shared["Mine"], "m");
        assert!(!current.shared.contains_key("Shared"), "{current:?}");
    }

    #[test]
    fn an_unlinked_app_is_never_enrolled() {
        let manager = SecretManager::offline();
        manager.enroll("");
        assert!(manager.polled().is_empty());
    }

    /// The values reach a service through this, and infrastructure overrides
    /// riding along on the same endpoint are not secrets.
    #[test]
    fn infrastructure_overrides_are_kept_out_of_the_secret_values() {
        let manager = Arc::new(SecretManager::offline());
        manager.store(
            "shop-a4b2",
            Entry {
                values: values(&[
                    ("SigningKey", "hunter2"),
                    ("sqldb::mydb", r#"{"connection_string":"x"}"#),
                ]),
                etag: None,
            },
        );

        let dir = linked_app("shop-a4b2");
        let secrets = SecretsForRun::new(dir.path().to_path_buf(), Arc::clone(&manager));

        let base = secrets.cloud_base();
        assert_eq!(base.shared["SigningKey"], "hunter2");
        assert!(!base.shared.contains_key("sqldb::mydb"));
        assert!(base.services.is_empty());
    }

    /// The whole feature, end to end at this layer: the platform supplies a
    /// value and the file wins where it has one.
    #[test]
    fn the_file_overrides_what_the_platform_supplied() {
        let manager = Arc::new(SecretManager::offline());
        manager.store(
            "shop-a4b2",
            Entry {
                values: values(&[("Shared", "from-cloud"), ("Both", "from-cloud")]),
                etag: None,
            },
        );

        let dir = linked_app("shop-a4b2");
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::FILE),
            "[shared]\nBoth = \"mine\"\n[users]\nAPIKey = \"svc\"\n",
        )
        .unwrap();

        let current = SecretsForRun::new(dir.path().to_path_buf(), Arc::clone(&manager)).current();

        assert_eq!(current.shared["Shared"], "from-cloud");
        assert_eq!(current.shared["Both"], "mine");
        assert_eq!(current.services["users"]["APIKey"], "svc");
    }

    /// A service's own value on Encore Cloud is that service's alone, under the
    /// name its code reads, and the file's entry for the service wins over it.
    #[test]
    fn a_service_gets_its_own_value_from_the_platform() {
        let manager = Arc::new(SecretManager::offline());
        manager.store(
            "shop-a4b2",
            Entry {
                values: values(&[
                    ("users.APIKey", "users-cloud"),
                    ("billing.APIKey", "billing-cloud"),
                    ("billing.Token", "token-cloud"),
                ]),
                etag: None,
            },
        );

        let dir = linked_app("shop-a4b2");
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::FILE),
            "[billing]\nToken = \"mine\"\n",
        )
        .unwrap();

        let current = SecretsForRun::new(dir.path().to_path_buf(), Arc::clone(&manager)).current();

        assert_eq!(current.services["users"]["APIKey"], "users-cloud");
        assert_eq!(current.services["billing"]["APIKey"], "billing-cloud");
        assert_eq!(current.services["billing"]["Token"], "mine");
        assert!(current.shared.is_empty());
    }

    /// Under test, `secrets.test.toml` wins over both the user file and the
    /// platform, and a secret it leaves out gets the value a run would.
    #[test]
    fn a_test_reads_the_test_values_over_a_runs() {
        let manager = Arc::new(SecretManager::offline());
        manager.store(
            "shop-a4b2",
            Entry {
                values: values(&[
                    ("Cloud", "from-cloud"),
                    ("Both", "from-cloud"),
                    ("billing.Token", "token-cloud"),
                ]),
                etag: None,
            },
        );

        let dir = linked_app("shop-a4b2");
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::FILE),
            "[shared]\nUser = \"mine\"\nBoth = \"mine\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::TEST_FILE),
            "[shared]\nBoth = \"test\"\n[billing]\nToken = \"test-token\"\n",
        )
        .unwrap();

        let secrets = SecretsForRun::new(dir.path().to_path_buf(), Arc::clone(&manager));
        let tests = secrets.for_tests().unwrap();

        assert_eq!(tests.shared["Both"], "test");
        assert_eq!(tests.services["billing"]["Token"], "test-token");
        assert_eq!(tests.shared["User"], "mine");
        assert_eq!(tests.shared["Cloud"], "from-cloud");
        // A run is unaffected.
        assert_eq!(secrets.current().shared["Both"], "mine");
    }

    /// `secrets.test.user.toml` wins over everything under test, the
    /// committed test values included, and leaves a run alone.
    #[test]
    fn a_test_reads_this_machines_test_values_over_the_apps() {
        let manager = Arc::new(SecretManager::offline());
        manager.store(
            "shop-a4b2",
            Entry {
                values: values(&[("Cloud", "from-cloud"), ("billing.Token", "token-cloud")]),
                etag: None,
            },
        );

        let dir = linked_app("shop-a4b2");
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::FILE),
            "[shared]\nUser = \"mine\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::TEST_FILE),
            "[shared]\nPlaceholder = \"test\"\n[billing]\nToken = \"test-token\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::TEST_USER_FILE),
            "[shared]\nCloud = \"my-test\"\n[billing]\nToken = \"real-token\"\n",
        )
        .unwrap();

        let secrets = SecretsForRun::new(dir.path().to_path_buf(), Arc::clone(&manager));
        let tests = secrets.for_tests().unwrap();

        assert_eq!(tests.services["billing"]["Token"], "real-token");
        assert_eq!(tests.shared["Cloud"], "my-test");
        assert_eq!(tests.shared["Placeholder"], "test");
        assert_eq!(tests.shared["User"], "mine");
        // A run is unaffected.
        let run = secrets.current();
        assert_eq!(run.services["billing"]["Token"], "token-cloud");
        assert_eq!(run.shared["Cloud"], "from-cloud");
    }

    /// No `secrets.test.toml` is no test values: a test sees what a run would.
    #[test]
    fn without_test_values_a_test_reads_a_runs() {
        let dir = linked_app("shop-a4b2");
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::FILE),
            "[shared]\nUser = \"mine\"\n",
        )
        .unwrap();
        let secrets =
            SecretsForRun::new(dir.path().to_path_buf(), Arc::new(SecretManager::offline()));
        assert_eq!(secrets.for_tests().unwrap(), secrets.current());
    }

    /// A malformed `secrets.test.toml` is an error naming the file, not an
    /// empty one: the test run would otherwise go ahead on the wrong values.
    #[test]
    fn a_malformed_test_file_is_an_error() {
        let dir = linked_app("shop-a4b2");
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::TEST_FILE),
            "[billing]\nToken = 5\n",
        )
        .unwrap();
        let secrets =
            SecretsForRun::new(dir.path().to_path_buf(), Arc::new(SecretManager::offline()));
        let err = secrets.for_tests().unwrap_err().to_string();
        assert!(err.contains(encore_lib::secrets_user::TEST_FILE), "{err}");
        assert!(err.contains("not a string"), "{err}");
    }

    /// Re-read per call, so a poll's result and an edit to the file both reach
    /// the next service start without the run being restarted.
    #[test]
    fn each_call_sees_the_latest_of_both_sources() {
        let manager = Arc::new(SecretManager::offline());
        let dir = linked_app("shop-a4b2");
        let secrets = SecretsForRun::new(dir.path().to_path_buf(), Arc::clone(&manager));

        assert!(secrets.current().is_empty());

        manager.store(
            "shop-a4b2",
            Entry {
                values: values(&[("Shared", "arrived")]),
                etag: None,
            },
        );
        assert_eq!(secrets.current().shared["Shared"], "arrived");

        std::fs::write(
            dir.path().join(encore_lib::secrets_user::FILE),
            "[shared]\nShared = \"edited\"\n",
        )
        .unwrap();
        assert_eq!(secrets.current().shared["Shared"], "edited");
    }

    /// An unlinked run — no `encore.app.json` id to fetch with — still reads its
    /// file; it just has no base.
    #[test]
    fn an_unlinked_run_still_reads_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(encore_lib::secrets_user::FILE),
            "[shared]\nMine = \"m\"\n",
        )
        .unwrap();

        let current =
            SecretsForRun::new(dir.path().to_path_buf(), Arc::new(SecretManager::offline()))
                .current();
        assert_eq!(current.shared["Mine"], "m");
    }

    /// The cache is keyed by app id and the path is built from it, so anything
    /// that could escape the directory is refused rather than trusted.
    #[test]
    fn a_cache_path_cannot_escape_its_directory() {
        let mut manager = SecretManager::offline();
        manager.cache_dir = Some(PathBuf::from("/tmp/encore-test-cache"));
        for bad in ["", "../escape", "a/b", "..", "a\\b"] {
            assert!(manager.path_for(bad).is_none(), "{bad:?} was accepted");
        }
        assert!(manager.path_for("shop-a4b2").is_some());
    }

    /// The Go daemon's file must stay readable by it: same two field names, and
    /// the field we added has to be optional.
    #[test]
    fn the_cache_file_keeps_the_shape_the_go_daemon_wrote() {
        let written = serde_json::to_string(&Cached {
            synced: chrono::Utc::now(),
            values: values(&[("A", "b")]),
            etag: Some(r#"W/"1""#.to_owned()),
        })
        .unwrap();
        assert!(written.contains("\"Synced\""), "{written}");
        assert!(written.contains("\"Values\""), "{written}");

        // What the Go daemon writes: no etag at all.
        let theirs: Cached =
            serde_json::from_str(r#"{"Synced":"2024-01-01T00:00:00Z","Values":{"A":"b"}}"#)
                .unwrap();
        assert_eq!(theirs.values["A"], "b");
        assert_eq!(theirs.etag, None);
    }

    #[test]
    fn values_that_change_are_announced_and_values_that_do_not_are_not() {
        let manager = SecretManager::offline();
        let mut changes = manager.changes();
        let entry = |value: &str| Entry {
            values: values(&[("SigningKey", value)]),
            etag: None,
        };
        manager.store("shop-a4b2", entry("one"));
        assert_eq!(changes.try_recv().unwrap(), "shop-a4b2");
        // Fetched again, the same: nothing to tell.
        manager.store("shop-a4b2", entry("one"));
        assert!(changes.try_recv().is_err());
        manager.store("shop-a4b2", entry("two"));
        assert_eq!(changes.try_recv().unwrap(), "shop-a4b2");
    }

    fn secret(name: &str, service: Option<&str>) -> Secret {
        use encore_lib::metapb::secret::{GlobalScope, ServiceScope};
        Secret {
            name: name.to_string(),
            scope: Some(match service {
                Some(service) => Declared::Local(ServiceScope {
                    service: service.to_string(),
                }),
                None => Declared::Global(GlobalScope {}),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_value_goes_where_the_services_declaring_it_read_it() {
        let declared = [
            secret("Global", None),
            secret("Own", Some("store")),
            secret("Twice", Some("a")),
            secret("Twice", Some("b")),
        ];
        let scope = |name, service: Option<&str>| {
            scope_to_set(&declared, name, service.map(str::to_string))
        };
        assert_eq!(scope("Global", None), Ok(Scope::Shared));
        assert_eq!(scope("Own", None), Ok(Scope::Service("store".to_string())));
        assert_eq!(
            scope("Own", Some("store")),
            Ok(Scope::Service("store".to_string()))
        );
        assert_eq!(
            scope("Twice", Some("b")),
            Ok(Scope::Service("b".to_string()))
        );
        assert!(
            scope("Twice", None)
                .unwrap_err()
                .contains("`service` is required")
        );
        assert!(
            scope("Own", Some("other"))
                .unwrap_err()
                .contains("does not declare")
        );
        assert!(
            scope("Global", Some("store"))
                .unwrap_err()
                .contains("app-wide")
        );
        assert!(
            scope("Nope", None)
                .unwrap_err()
                .contains("declared secrets: Global, Own, Twice")
        );
    }

    /// A value comes from the table for the secret's scope, on this machine and
    /// on Encore Cloud alike: an app-wide value is never a service's own.
    #[test]
    fn a_secret_s_value_comes_from_its_scope() {
        let declared = [
            secret("Both", None),
            secret("CloudOnly", None),
            secret("Own", Some("store")),
            secret("Nowhere", None),
        ];
        let mut user = UserSecrets::default();
        user.shared.insert("Both".into(), "x".into());
        // In the wrong table for a service's own secret: not its value.
        user.shared.insert("Own".into(), "x".into());
        let mut cloud = UserSecrets::default();
        for name in ["Both", "CloudOnly", "Own"] {
            cloud.shared.insert(name.into(), "y".into());
        }
        let found = sources(&declared, &user, &cloud);
        let found: Vec<(&str, bool, bool)> = found
            .iter()
            .map(|s| (s.name.as_str(), s.user, s.cloud))
            .collect();
        assert_eq!(
            found,
            [
                ("Both", true, true),
                ("CloudOnly", false, true),
                ("Own", false, false),
                ("Nowhere", false, false),
            ]
        );

        user.services
            .entry("store".into())
            .or_default()
            .insert("Own".into(), "x".into());
        let own = &sources(&declared, &user, &cloud)[2];
        assert_eq!(own.service.as_deref(), Some("store"));
        assert!(own.user && !own.cloud);

        cloud
            .services
            .entry("store".into())
            .or_default()
            .insert("Own".into(), "y".into());
        assert!(sources(&declared, &user, &cloud)[2].cloud);
    }
}
