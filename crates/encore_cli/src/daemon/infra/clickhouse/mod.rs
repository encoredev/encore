//! The local ClickHouse server an app's ClickHouse databases run on.
//!
//! One server per app and infra namespace (a [`ClusterId`]), as for Postgres:
//! the single ClickHouse binary run as `clickhouse server` ([`native`]), or
//! Encore's ClickHouse image in Docker ([`docker`]), as the
//! `clickhouse.driver` setting says. The daemon starts it when something first needs one of its
//! databases, keeps it while it is used, and stops it once nothing has for a
//! while ([`servers`]).
//!
//! A server is a directory: `config.xml` and `users.xml`, which the daemon
//! writes as it starts the server, `password`, the `default` user's password,
//! made once and kept, and the server's data. A run server's directory is in
//! Encore's data directory, `<data>/clickhouse/<app>/<namespace>`
//! ([`encore_lib::paths::data_dir`]), as it holds what the developer has
//! built up; a test server's, which holds nothing that can't be made again,
//! is under its cache directory.
//!
//! On it, [`roles`] keeps the role hierarchy, [`setup`] creates and
//! migrates databases and answers the explorer's questions, and [`proxy`] is
//! what a session's services reach it through.

pub mod docker;
pub mod explore;
pub mod native;
pub mod proxy;
pub mod roles;
pub mod servers;
pub mod setup;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use encore_clickhouse::{Client, ClientConfig, Credentials};
use encore_lib::settings::ClickHouseDriver as DriverSetting;

use super::postgres::{ClusterId, ClusterType};
use crate::daemon::run::namespace::data_dir_name;

/// Names a ClickHouse binary to run instead of the component's: the single
/// binary, which is the server and the client.
pub const BIN_ENV: &str = "ENCORE_CLICKHOUSE_BIN";

/// The superuser: what migrations, the explorer and `encore clickhouse shell`
/// run as.
pub const SUPERUSER: &str = "default";

/// The password of every user the daemon makes on a server: the services',
/// and `encore_app`. Fixed, rather than the server's own, so that a service's
/// runtime config can name it before the server has been started; the server
/// listens on the loopback interface only.
pub const LOCAL_USER_PASSWORD: &str = "encore";

/// Errors running a local ClickHouse server.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The driver can't run a server here: no binary, or no Docker.
    #[error("{0}")]
    Requirements(String),
    /// The server failed to start or stop.
    #[error("{0}")]
    Server(String),
    /// A docker command failed.
    #[error("docker: {0}")]
    Docker(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// The `log_comment` of the requests the daemon makes of its own accord —
/// provisioning, the explorer's look at the catalog — which the explorer's
/// query history leaves out.
pub(crate) const INTERNAL_COMMENT: &str = "encore:internal";

/// A request the daemon makes of its own accord (see [`INTERNAL_COMMENT`]).
pub(crate) fn internal(sql: impl Into<String>) -> encore_clickhouse::Request {
    encore_clickhouse::Request::new(sql).setting("log_comment", INTERNAL_COMMENT)
}

/// A running server: how to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    /// The port of its HTTP interface, on 127.0.0.1.
    pub http_port: u16,
    /// The port of its native protocol, on 127.0.0.1: what `clickhouse
    /// client` speaks.
    pub tcp_port: u16,
    /// The `default` user's password.
    pub password: String,
    /// The driver that runs it ([`Driver::kind`]).
    pub driver: &'static str,
    /// Whether it clones databases and branches itself: Encore's build of
    /// ClickHouse, with `CREATE DATABASE … CLONE AS` and `SYSTEM BRANCH`
    /// (see [`supports_cloning`]). Stock ClickHouse has neither.
    pub clones: bool,
}

impl Server {
    /// The base URL of its HTTP interface.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.http_port)
    }

    /// The superuser's credentials.
    pub fn superuser(&self) -> Credentials {
        Credentials {
            user: SUPERUSER.to_string(),
            password: self.password.clone(),
        }
    }

    /// A client of the server, as the superuser.
    pub fn client(&self) -> Client {
        Client::new(ClientConfig {
            url: self.url(),
            tls: Default::default(),
            max_connections: 0,
            credentials: Some(self.superuser()),
        })
        .expect("a loopback URL is a valid ClickHouse URL")
    }
}

/// A server a driver has started, or found running.
pub struct Started {
    pub server: Server,
    /// The server's process, when it is the daemon's child.
    pub child: Option<tokio::process::Child>,
    /// The server's process id, when the driver runs it as a process: what
    /// tells whether it still runs, and what stops one an earlier daemon
    /// started.
    pub pid: Option<u32>,
    /// The server's directory, when it runs as a process: the one its
    /// process must have been started with to be taken for it, as its pid
    /// may since be another's.
    pub dir: Option<std::path::PathBuf>,
}

/// How a local ClickHouse server is run.
#[async_trait]
pub trait Driver: Send + Sync {
    /// Starts the server of `id`, or finds it running, and returns once it
    /// answers.
    async fn start(&self, id: &ClusterId) -> Result<Started>;

    /// Stops the server of `id`, keeping its data. `started` is what
    /// [`start`](Self::start) returned.
    async fn stop(&self, id: &ClusterId, started: Started) -> Result<()>;

    /// Whether the server `started` describes still runs, as far as can be
    /// told without asking it.
    fn alive(&self, started: &mut Started) -> bool;

    /// Removes the server's data. It must be stopped.
    async fn destroy(&self, id: &ClusterId) -> Result<()> {
        remove_dir(&self.dir(id))
    }

    /// The directory the server of `id` keeps everything in, whether or not
    /// it has been made.
    fn dir(&self, id: &ClusterId) -> PathBuf;

    /// Whether the server of `id` has been made: its data directory, in
    /// [`dir`](Self::dir), exists.
    fn has_data(&self, id: &ClusterId) -> bool {
        self.dir(id).join("data").is_dir()
    }

    /// Where the server of `id` runs, for a person: the binary, or the
    /// container.
    fn describe(&self, id: &ClusterId) -> String;

    /// The ClickHouse version it runs, when that is known without starting
    /// anything.
    fn version(&self) -> Option<String>;

    /// What kind of driver it is ("native", "docker").
    fn kind(&self) -> &'static str;
}

/// The driver the `clickhouse.driver` setting selects.
pub fn driver(setting: DriverSetting) -> Arc<dyn Driver> {
    match setting {
        DriverSetting::Native => Arc::new(native::NativeDriver::new()),
        DriverSetting::Docker => Arc::new(docker::DockerDriver::new()),
    }
}

/// The driver the app at `app_root` is set to use.
pub fn driver_for(app_root: &Path) -> std::result::Result<Arc<dyn Driver>, String> {
    let settings = encore_lib::settings::ResolvedSettings::for_app(app_root)
        .map_err(|e| format!("load app config: {e}"))?;
    let setting = settings.clickhouse_driver().map_err(|e| e.to_string())?;
    Ok(driver(setting))
}

/// Where servers are kept: run servers under `run_root`, test servers under
/// `ephemeral_root`.
#[derive(Debug, Clone)]
pub struct Roots {
    pub run: PathBuf,
    pub ephemeral: PathBuf,
}

impl Roots {
    /// In Encore's data and cache directories, as Postgres's clusters are
    /// ([`encore_lib::paths::data_dir`]): under `ENCORE_HOME` when it is set.
    pub fn standard() -> Self {
        let root = |dir: Option<PathBuf>| {
            dir.unwrap_or_else(|| std::env::temp_dir().join("encore"))
                .join("clickhouse")
        };
        Self {
            run: root(encore_lib::paths::data_dir()),
            ephemeral: root(encore_lib::paths::cache_dir()),
        }
    }

    /// The directory of the server of `id`.
    pub fn dir(&self, id: &ClusterId) -> PathBuf {
        let app = data_dir_name(&id.name);
        let namespace = data_dir_name(&id.namespace);
        match id.typ {
            ClusterType::Run => self.run.join(app).join(namespace),
            ClusterType::Shadow | ClusterType::Test => self
                .ephemeral
                .join(app)
                .join(namespace)
                .join(id.typ.as_str()),
        }
    }
}

/// The `default` user's password of the server in `dir`: made the first
/// time, readable only by the user, and kept.
pub(crate) fn password(dir: &Path) -> Result<String> {
    let path = dir.join("password");
    match std::fs::read_to_string(&path) {
        Ok(password) if !password.trim().is_empty() => return Ok(password.trim().to_string()),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    std::fs::create_dir_all(dir)?;
    let password = uuid::Uuid::new_v4().simple().to_string();
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    use std::io::Write;
    options.open(&path)?.write_all(password.as_bytes())?;
    Ok(password)
}

/// Whether the running `server` clones databases and branches itself: it
/// knows the `SYSTEM BRANCH` privilege, which Encore's build of ClickHouse
/// adds with `CREATE DATABASE … CLONE AS` and `SYSTEM BRANCH`. Asked once
/// per start of a server; an answer that can't be had is no.
pub async fn supports_cloning(server: &Server) -> bool {
    let probe = internal("SELECT count() FROM system.privileges WHERE privilege = 'SYSTEM BRANCH'");
    match server.client().query(probe).await {
        Ok(rows) => match rows.collect().await {
            Ok(rows) => rows
                .first()
                .and_then(|row| row.first())
                .is_some_and(|count| count.display_text() != "0"),
            Err(_) => false,
        },
        Err(_) => false,
    }
}

/// Two ports nothing listens on now, on 127.0.0.1: the server's HTTP and
/// native ones. Free when asked, not reserved: a server that finds one taken
/// fails to start, and is started again with others.
pub(crate) fn free_ports() -> Result<(u16, u16)> {
    let a = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let b = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok((a.local_addr()?.port(), b.local_addr()?.port()))
}

/// Waits until the server at `url` answers `/ping`, for at most `timeout`,
/// or until `exited` says it has stopped: then fails with what it said.
pub(crate) async fn wait_until_ready(
    url: &str,
    timeout: std::time::Duration,
    mut exited: impl FnMut() -> Option<String>,
) -> Result<()> {
    let client = Client::new(ClientConfig {
        url: url.to_string(),
        tls: Default::default(),
        max_connections: 0,
        credentials: None,
    })
    .map_err(|e| Error::Server(e.to_string()))?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if client.ping().await.is_ok() {
            return Ok(());
        }
        if let Some(why) = exited() {
            return Err(Error::Server(why));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::Server(format!(
                "ClickHouse server did not respond within {}s",
                timeout.as_secs()
            )));
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Removes `dir` and what is in it; one that isn't there is removed already.
pub(crate) fn remove_dir(dir: &Path) -> Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
        _ => Ok(()),
    }
}

/// The last lines of the file at `path`, for an error to show.
pub(crate) fn tail(path: &Path, lines: usize) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// Makes `to`, a server directory that must not have data yet, a branch of
/// the running native `server`: `SYSTEM BRANCH` copies every database, and
/// the users and roles, into `to`'s data directory as they are now, sharing
/// the tables' files until either side writes. The source keeps running.
/// The branch gets a config and a password of its own when it is first
/// started. Needs a server that [clones](Server::clones). Returns how long
/// the branch took.
pub async fn branch_server(
    server: &Server,
    to: &Path,
) -> std::result::Result<std::time::Duration, String> {
    std::fs::create_dir_all(to).map_err(|e| format!("make {}: {e}", to.display()))?;
    // The server compares the target's path with its own data directory's,
    // which it has resolved.
    let to = std::fs::canonicalize(to).map_err(|e| format!("resolve {}: {e}", to.display()))?;
    let data = to.join("data");
    let target = data
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('\'', "\\'");
    let started = std::time::Instant::now();
    server
        .client()
        .exec(internal(format!("SYSTEM BRANCH TO '{target}'")))
        .await
        .map_err(|e| format!("SYSTEM BRANCH: {e}"))?;
    Ok(started.elapsed())
}

/// Copies the server directory `from` to `to`, which must not exist: what
/// forking a namespace does to its ClickHouse server, which must be stopped.
/// Its files are cloned where the filesystem can (APFS's `clonefile`; on
/// Linux `std::fs::copy` reflinks where the filesystem does), else copied.
/// ClickHouse links its tables' data and metadata directories into its
/// `store/` with absolute symbolic links: one into `from` is made to point to
/// the same place in `to`. What the server writes as it starts — its config,
/// its pid file, its logs — is left behind.
pub fn copy_server_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    if to.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} exists", to.display()),
        ));
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !clone_dir(from, to) {
        copy_tree(from, to)?;
    }
    for left in ["server.pid", "config.xml", "users.xml"] {
        let _ = std::fs::remove_file(to.join(left));
    }
    let _ = std::fs::remove_dir_all(to.join("log"));
    relink(to, from, to)
}

/// Clones directory `from` to `to` in one go, where the filesystem can.
#[cfg(target_os = "macos")]
fn clone_dir(from: &Path, to: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let (Ok(src), Ok(dst)) = (
        std::ffi::CString::new(from.as_os_str().as_bytes()),
        std::ffi::CString::new(to.as_os_str().as_bytes()),
    ) else {
        return false;
    };
    // SAFETY: two valid C strings; CLONE_NOFOLLOW leaves symlinks as they are.
    unsafe {
        libc::clonefile(src.as_ptr(), dst.as_ptr(), 0x0001 /* CLONE_NOFOLLOW */) == 0
    }
}

#[cfg(not(target_os = "macos"))]
fn clone_dir(_from: &Path, _to: &Path) -> bool {
    false
}

/// Copies `from` to `to` file by file, symbolic links as links.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let dst = to.join(entry.file_name());
        if kind.is_symlink() {
            symlink(&std::fs::read_link(entry.path())?, &dst)?;
        } else if kind.is_dir() {
            copy_tree(&entry.path(), &dst)?;
        } else {
            std::fs::copy(entry.path(), &dst)?;
        }
    }
    Ok(())
}

/// Points each symbolic link under `dir` that points into `from` at the same
/// place under `to`.
fn relink(dir: &Path, from: &Path, to: &Path) -> std::io::Result<()> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            let target = std::fs::read_link(entry.path())?;
            if let Ok(rest) = target.strip_prefix(from) {
                std::fs::remove_file(entry.path())?;
                symlink(&to.join(rest), &entry.path())?;
            }
        } else if kind.is_dir() {
            relink(&entry.path(), from, to)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

/// The idle time after which a server nothing has used is stopped: 30
/// minutes, or `ENCORE_CLICKHOUSE_IDLE_SECS`.
pub fn idle_time() -> std::time::Duration {
    const IDLE: std::time::Duration = std::time::Duration::from_secs(30 * 60);
    std::env::var("ENCORE_CLICKHOUSE_IDLE_SECS")
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map_or(IDLE, std::time::Duration::from_secs)
}

/// Every claim on every server's roles: as Postgres's
/// ([`claims`](super::postgres::claims)), each user of a server — a run, an
/// `encore exec` stream, a test run — claims what its parse says the
/// services use, and the roles are granted the union.
pub fn claims() -> &'static super::postgres::claims::AccessClaims {
    static CLAIMS: std::sync::OnceLock<super::postgres::claims::AccessClaims> =
        std::sync::OnceLock::new();
    CLAIMS.get_or_init(Default::default)
}

/// Makes `physical` — database `encore_name`, or an instance of it — ready
/// on the server of `id` for a process hosting every service (`encore test`,
/// `encore exec`), which reaches it directly as `encore_app`: the server
/// started, the roles granted what `claim` and every other claim on the
/// server need, the database created (dropped first if `fresh`) and
/// migrated. Returns the server, which the caller holds for as long as the
/// process may use it.
pub async fn prepare_for_process(
    driver: &Arc<dyn Driver>,
    id: &ClusterId,
    meta: &encore_parser::AppProto,
    encore_name: &str,
    physical: &str,
    fresh: bool,
    claim: &super::postgres::claims::AccessClaim,
) -> std::result::Result<Server, String> {
    if !database_names(meta).iter().any(|n| n == encore_name) {
        return Err(format!(
            "ClickHouse database {encore_name:?} is not declared by this app"
        ));
    }
    let server = servers::ClickHouseServers::global()
        .ensure(id, driver)
        .await
        .map_err(|e| format!("failed to start ClickHouse server: {e}"))?;
    let migrations = setup::migrations_for(meta, encore_name);
    let db = setup::Database {
        server: &server,
        encore_name,
        cloud_name: physical,
        migrations: migrations.as_ref(),
    };
    let _changing = servers::ClickHouseServers::global().changing(id).await;
    let _database = setup::lock_database(&server, physical).await;
    if fresh {
        setup::drop_database(&server, physical)
            .await
            .map_err(|e| e.to_string())?;
    }
    let grant = claim.union().await;
    setup::grant_services(&server, &grant.access)
        .await
        .map_err(|e| e.to_string())?;
    drop(grant);
    setup::provision(&db).await.map_err(|e| e.to_string())?;
    Ok(server)
}

/// `instance`, a test instance's id, as a database name's suffix: as it is
/// when it is letters, digits, `_` and `-`, else with the others replaced and
/// a hash of it added, so that two ids stay apart.
pub fn instance_suffix(instance: &str) -> String {
    let plain = !instance.is_empty()
        && instance
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if plain {
        return instance.to_string();
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    instance.hash(&mut hasher);
    let clean: String = instance
        .chars()
        .map(|c| match c.is_ascii_alphanumeric() || c == '-' {
            true => c,
            false => '_',
        })
        .collect();
    format!("{clean}_{:x}", hasher.finish())
}

/// The app's ClickHouse databases, by Encore name, sorted.
pub fn database_names(meta: &encore_parser::AppProto) -> Vec<String> {
    let mut names: Vec<String> = meta
        .data
        .resources
        .as_ref()
        .map(|r| r.clickhouse_databases.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// The physical name of a test instance of database `cloud_name`: one
/// beside it on the same server.
pub fn instance_name(cloud_name: &str, instance: &str) -> String {
    format!("{cloud_name}__{instance}")
}

/// The Encore database a physical database on an app's server is, or is an
/// instance of: its own name, or the part before `__`.
pub fn encore_name_of(physical: &str) -> &str {
    physical.split_once("__").map_or(physical, |(name, _)| name)
}

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_servers_are_kept_apart_from_test_servers() {
        let roots = Roots {
            run: PathBuf::from("/data"),
            ephemeral: PathBuf::from("/cache"),
        };
        assert_eq!(
            roots.dir(&ClusterId::with_namespace(
                "app",
                "feature",
                ClusterType::Run
            )),
            Path::new("/data/app/feature")
        );
        assert_eq!(
            roots.dir(&ClusterId::new("app", ClusterType::Test)),
            Path::new("/cache/app/default/test")
        );
    }

    #[test]
    fn a_password_is_made_once() {
        let dir = tempfile::tempdir().unwrap();
        let first = password(dir.path()).unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(password(dir.path()).unwrap(), first);
    }

    #[cfg(unix)]
    #[test]
    fn a_copied_server_s_links_point_into_the_copy() {
        let root = tempfile::tempdir().unwrap();
        let from = root.path().join("from");
        std::fs::create_dir_all(from.join("data/store/abc")).unwrap();
        std::fs::create_dir_all(from.join("data/data/db")).unwrap();
        std::fs::create_dir_all(from.join("log")).unwrap();
        std::fs::write(from.join("data/store/abc/part"), "rows").unwrap();
        std::fs::write(from.join("password"), "pw").unwrap();
        std::fs::write(from.join("server.pid"), "1").unwrap();
        std::os::unix::fs::symlink(from.join("data/store/abc"), from.join("data/data/db/t"))
            .unwrap();
        let to = root.path().join("to");
        copy_server_dir(&from, &to).unwrap();
        assert_eq!(
            std::fs::read_to_string(to.join("data/data/db/t/part")).unwrap(),
            "rows"
        );
        assert_eq!(
            std::fs::read_link(to.join("data/data/db/t")).unwrap(),
            to.join("data/store/abc")
        );
        assert!(to.join("password").exists());
        assert!(!to.join("server.pid").exists());
        assert!(!to.join("log").exists());
        // Writing the copy leaves the original be.
        std::fs::write(to.join("data/store/abc/part"), "more").unwrap();
        assert_eq!(
            std::fs::read_to_string(from.join("data/store/abc/part")).unwrap(),
            "rows"
        );
        assert!(copy_server_dir(&from, &to).is_err());
    }

    #[test]
    fn an_instance_suffix_is_its_id_or_a_safe_spelling_of_it() {
        assert_eq!(instance_suffix("t-1_a"), "t-1_a");
        let odd = instance_suffix("suite/test 1");
        assert!(odd.starts_with("suite_test_1_"), "{odd}");
        assert_ne!(odd, instance_suffix("suite_test 1"));
    }

    #[test]
    fn an_instance_is_named_beside_its_database() {
        let name = instance_name("events", "t1");
        assert_eq!(name, "events__t1");
        assert_eq!(encore_name_of(&name), "events");
        assert_eq!(encore_name_of("events"), "events");
    }
}
