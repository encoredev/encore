//! A [`Driver`] that runs each cluster as a Postgres process of its own,
//! without Docker, on the Postgres Encore bundles: a build of
//! [encoredev/postgres](https://github.com/encoredev/postgres) with the page
//! store, which branches a cluster and clones a database by sharing files
//! rather than copying them.
//!
//! # Where clusters live
//!
//! A cluster is a directory: `data/`, the data directory, `postgres.log`,
//! what the server prints, and `build`, which build of Postgres it was last
//! started with. A run cluster's is in the user's data directory,
//! `<data>/encore/postgres/<app>/<namespace>`, as it holds what a developer
//! has built up; the cache directory may be emptied by the system. Test and
//! shadow clusters, which hold nothing that can't be made again, are under
//! `<cache>/encore/postgres/<app>/<namespace>/<type>`.
//!
//! # Running
//!
//! On Unix, the server listens on a Unix socket only, in a directory of its
//! own under the temporary directory that only the user can enter: macOS
//! allows socket paths of no more than 104 bytes, which a data directory's
//! path can exceed. Anyone who can reach the socket is let in (`trust`), as
//! with the password everyone knows on the Docker driver's published port.
//!
//! Elsewhere (Windows), where the database proxy can't reach a Unix socket
//! (see [`super::apply_host`]), it listens on TCP instead, on the loopback
//! interface only, on a port that was free when it started. Anyone on the
//! machine can connect there, as anyone can to the Docker driver's port.
//!
//! A cluster outlives the daemon, as a container did. The server runs in a
//! session of its own, and a daemon that starts again finds it from its
//! `postmaster.pid` and uses it. One started by another build of Postgres —
//! Encore was upgraded meanwhile — is restarted on this one.
//!
//! A data directory only starts on a Postgres of the catalog version it was
//! made with. A test or shadow cluster made by another is made again; a run
//! cluster is left alone, with an error saying so.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio_postgres::NoTls;

use super::{
    ClusterId, ClusterStatus, ClusterType, ConnConfig, CreateParams, DEFAULT_ROOT_DATABASE,
    DEFAULT_SUPERUSER_PASSWORD, DEFAULT_SUPERUSER_USERNAME, Driver, DriverMeta, Error, Result,
    Role, RoleType, Status,
};
use crate::daemon::run::namespace::data_dir_name;

/// What the name of a cluster's socket directory starts with.
const SOCKET_DIR_PREFIX: &str = "encore-pg-";

/// Whether `host`, a cluster's host as a connection names it, is a cluster
/// this driver runs: one whose socket directory it named, or whose TCP
/// address it handed out, which nothing in the address itself tells apart
/// from another server's. Such a cluster loads optional extensions from
/// components (see [`extension_dirs`]).
pub(crate) fn runs_host(host: &str) -> bool {
    let socket = Path::new(host)
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(SOCKET_DIR_PREFIX));
    socket || tcp_hosts().lock().unwrap().values().any(|h| h == host)
}

/// The TCP address of each cluster listening on TCP, by its directory, as
/// this daemon last found or started it: what [`runs_host`] knows them by.
fn tcp_hosts() -> &'static Mutex<HashMap<PathBuf, String>> {
    static HOSTS: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();
    HOSTS.get_or_init(Default::default)
}

/// The port every cluster on a Unix socket uses. It names the socket file in
/// the cluster's socket directory, which is the cluster's own, so they don't
/// collide.
const PORT: u16 = 5432;

/// The address a cluster listening on TCP listens on: the loopback
/// interface's, which only this machine reaches.
const LOOPBACK: &str = "127.0.0.1";

/// How long a server may take to accept connections once started.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a server may take to stop once asked to, before it is told to
/// stop at once.
const STOP_TIMEOUT: Duration = Duration::from_secs(60);

/// How to choose the Docker driver instead, for an error to suggest it.
const USE_DOCKER: &str = "use the Docker driver, with `encore settings set --user \
     postgres.driver.docker.type docker` and `encore settings set --user \
     postgres.default-driver docker`";

/// A [`Driver`] that runs clusters as local processes of the bundled Postgres.
#[derive(Debug, Clone)]
pub struct NativeDriver {
    /// The Postgres build: `bin/`, `lib/`, `share/` and `VERSION`.
    install: Install,
    /// Where run clusters are kept.
    run_root: PathBuf,
    /// Where test and shadow clusters are kept.
    ephemeral_root: PathBuf,
}

/// Where a driver's Postgres build comes from.
#[derive(Debug, Clone)]
enum Install {
    /// A build at a given place: `ENCORE_POSTGRES_ROOT`'s, or the one an
    /// installation bundles (a development checkout's, an older release's).
    /// Or why there is none.
    At(std::result::Result<PathBuf, String>),
    /// The `postgres` component, installed when a cluster first needs it.
    Component,
}

impl NativeDriver {
    /// A driver on the Postgres `ENCORE_POSTGRES_ROOT` names, or the one this
    /// installation bundles, or else the `postgres` component, keeping
    /// clusters in Encore's data and cache directories (see
    /// [`encore_lib::paths`]).
    pub fn new() -> Self {
        let install = match encore_lib::toolchain::postgres_path() {
            Ok(path) if path.join("bin").join(exe("postgres")).is_file() => Install::At(Ok(path)),
            // Set, and pointing at nothing: a mistake to report.
            Err(err @ encore_lib::toolchain::Error::Missing { .. }) => {
                Install::At(Err(err.to_string()))
            }
            _ => Install::Component,
        };
        let root = |dir: Option<PathBuf>| {
            dir.unwrap_or_else(|| std::env::temp_dir().join("encore"))
                .join("postgres")
        };
        Self {
            install,
            run_root: root(encore_lib::paths::data_dir()),
            ephemeral_root: root(encore_lib::paths::cache_dir()),
        }
    }

    /// A driver on the Postgres build at `install`, keeping run clusters under
    /// `run_root` and the others under `ephemeral_root`.
    pub fn with_dirs(
        install: std::result::Result<PathBuf, String>,
        run_root: PathBuf,
        ephemeral_root: PathBuf,
    ) -> Self {
        Self {
            install: Install::At(install),
            run_root,
            ephemeral_root,
        }
    }

    /// The Postgres build, installing the component if that is where it
    /// comes from and it isn't installed.
    async fn install(&self) -> Result<PathBuf> {
        let install = match &self.install {
            Install::At(at) => at.clone().map_err(|reason| {
                Error::Requirements(format!(
                    "{reason}. The native Postgres driver uses Encore's bundled Postgres build; \
                     set ENCORE_POSTGRES_ROOT to a valid build, or {USE_DOCKER}."
                ))
            })?,
            Install::Component => {
                crate::components::Installer::global()
                    .need("postgres", encore_lib::components::Platform::host())
                    .await
                    .map_err(|err| {
                        Error::Requirements(format!(
                            "Postgres is not installed: {err}. You can also {USE_DOCKER}."
                        ))
                    })?
                    .dir
            }
        };
        if !install.join("bin").join(exe("postgres")).is_file() {
            return Err(Error::Requirements(format!(
                "no Postgres build found at {}. The native Postgres driver uses Encore's \
                 bundled Postgres build; set ENCORE_POSTGRES_ROOT to a valid build (built with \
                 encoredev/postgres's encore/dist.sh), or {USE_DOCKER}.",
                install.display()
            )));
        }
        Ok(install)
    }

    /// The Postgres build if it is at hand, without installing anything.
    fn install_now(&self) -> Option<PathBuf> {
        match &self.install {
            Install::At(at) => at.clone().ok(),
            Install::Component => encore_lib::components::find("postgres"),
        }
    }

    /// The build `version` of Postgres, if this driver can run it: the
    /// `postgres` component of that version, installed if the manifest lists
    /// it. What a run cluster made by an earlier build is started with, so that
    /// it keeps working after Encore moves on.
    async fn install_version(&self, version: &str) -> Option<PathBuf> {
        if !matches!(self.install, Install::Component) {
            return None;
        }
        let installer = crate::components::Installer::global();
        let entry = installer.manifest().find("postgres", version)?.clone();
        let installed = installer
            .install_entry(&entry, encore_lib::components::Platform::host())
            .await
            .ok()?;
        Some(installed.dir)
    }

    /// A cluster's data directory, whether or not it has been made.
    pub fn data_dir(&self, id: &ClusterId) -> PathBuf {
        Cluster::new(self.cluster_dir(id)).data()
    }

    /// The directory a cluster's server listens in, where it listens on a
    /// Unix socket: on Unix (see [`Listen`]).
    pub fn socket_dir(&self, id: &ClusterId) -> Option<PathBuf> {
        cfg!(unix).then(|| Cluster::new(self.cluster_dir(id)).socket_dir())
    }

    /// The version of the Postgres build, if there is a usable one.
    pub fn version(&self) -> Option<String> {
        match self.install_now() {
            Some(install) => Some(Build::read(&install).ok()?.version),
            // What it will be once installed.
            None if matches!(self.install, Install::Component) => Some(
                encore_lib::components::Manifest::current()
                    .get("postgres")?
                    .version
                    .clone(),
            ),
            None => None,
        }
    }

    /// The build of Postgres the run cluster `id` runs on, when that is an
    /// earlier one than this driver's: one made by a build whose catalog
    /// version this one can't start, which is started on the build it was
    /// made with (see `create_cluster`) until it is upgraded ([`Self::upgrade`]).
    pub fn earlier_build(&self, id: &ClusterId) -> Option<String> {
        if id.typ != ClusterType::Run {
            return None;
        }
        let started_by = Cluster::new(self.cluster_dir(id)).started_by()?;
        let current = self.version()?;
        (started_by != current).then_some(started_by)
    }

    /// Moves the run cluster `id`, made by an earlier build of Postgres whose
    /// catalog version this one can't start, onto this driver's build: its
    /// databases and roles are dumped with the earlier build running, and
    /// restored into a cluster this build makes, which then takes its place.
    /// Until then, nothing of the cluster is changed: a failure leaves it as
    /// it was, on the build it was made with.
    ///
    /// Dumped and restored rather than `pg_upgrade`d: pg_upgrade can't
    /// restore into a page store cluster (it recreates `template1` by OID,
    /// which the page store keeps the files of).
    pub async fn upgrade(&self, id: &ClusterId) -> Result<Upgrade> {
        let cluster = Cluster::new(self.cluster_dir(id));
        if !cluster.data().exists() {
            return Err(Error::Requirements(format!(
                "no Postgres cluster found at {} to upgrade",
                cluster.dir.display()
            )));
        }
        let install = self.install().await?;
        let build = Build::read(&install)?;
        let made_with = cluster.catalog_version(&install).await?;
        if made_with.is_none() || made_with == build.catalog_version {
            return Ok(Upgrade::Current(build.version));
        }
        let from_version = cluster.started_by().ok_or_else(|| {
            Error::Requirements(format!(
                "cannot determine which Postgres build created {}",
                cluster.dir.display()
            ))
        })?;
        let from_install = self.install_version(&from_version).await.ok_or_else(|| {
            Error::Requirements(format!(
                "cluster was created by Postgres {from_version}, which this version of Encore \
                 cannot install; dump its data with that build or reset it (`encore postgres reset`)"
            ))
        })?;
        let from_build = Build::read(&from_install)?;

        // Dumped from the cluster running on its own build, with this build's
        // pg_dumpall, which reads earlier servers.
        if let Some(server) = cluster.server() {
            cluster.stop(&server).await?;
        }
        // The dump holds the cluster's data and roles: kept in a directory
        // only the user can read, removed with it however the upgrade ends.
        let dump_dir = tempfile::Builder::new()
            .prefix(".upgrade-")
            .tempdir_in(&cluster.dir)?;
        let dump = dump_dir.path().join("upgrade.sql");
        let status = cluster.start(&from_install, &from_build, false).await?;
        let conn = status
            .config
            .clone()
            .expect("a running cluster has a config");
        let dumped = run_tool(
            install.join("bin").join(exe("pg_dumpall")),
            &conn,
            &[
                OsStr::new("--quote-all-identifiers"),
                OsStr::new("-f"),
                dump.as_os_str(),
            ],
        )
        .await;
        if let Some(server) = cluster.server() {
            cluster.stop(&server).await?;
        }
        dumped?;

        // Restored into a cluster beside it, made by this build.
        let next = Cluster::new(cluster.dir.join("upgrade"));
        let _ = next.remove();
        let restored = async {
            // Its extensions, as the dump creates them, installed first.
            let sql = tokio::fs::read_to_string(&dump).await?;
            let manifest = encore_lib::components::Manifest::current();
            let installer = crate::components::Installer::global();
            for extension in crate::daemon::components::created_extensions(&sql) {
                if let Some(entry) = manifest.providing(&extension) {
                    let entry = entry.clone();
                    installer
                        .need_entry(&entry, encore_lib::components::Platform::host())
                        .await
                        .map_err(|err| {
                            Error::Requirements(format!(
                                "failed to install extension {extension} used by cluster: {err}"
                            ))
                        })?;
                }
            }
            next.init(&install, false).await?;
            let status = next.start(&install, &build, false).await?;
            let conn = status
                .config
                .clone()
                .expect("a running cluster has a config");
            let out = run_tool(
                install.join("bin").join(exe("psql")),
                &conn,
                &[
                    OsStr::new("-X"),
                    OsStr::new("-q"),
                    OsStr::new("-d"),
                    OsStr::new(DEFAULT_ROOT_DATABASE),
                    OsStr::new("-f"),
                    dump.as_os_str(),
                ],
            )
            .await;
            if let Some(server) = next.server() {
                next.stop(&server).await?;
            }
            let stderr = out?;
            // The superuser exists in a new cluster already; anything else
            // that failed fails the upgrade.
            let errors: Vec<&str> = stderr
                .lines()
                .filter(|l| l.contains("ERROR:"))
                .filter(|l| {
                    !l.contains(&format!(
                        "role \"{DEFAULT_SUPERUSER_USERNAME}\" already exists"
                    ))
                })
                .collect();
            if !errors.is_empty() {
                return Err(Error::Server(format!(
                    "failed to restore cluster data on Postgres {}:\n{}",
                    build.version,
                    errors.join("\n")
                )));
            }
            Ok(())
        }
        .await;
        if let Err(err) = restored {
            let _ = next.remove();
            return Err(err);
        }

        // The swap: the new data directory takes the old one's place, and the
        // old one goes once it has.
        let old = cluster.dir.join(format!("data.{}", from_build.version));
        std::fs::rename(cluster.data(), &old)?;
        if let Err(err) = std::fs::rename(next.data(), cluster.data()) {
            std::fs::rename(&old, cluster.data())?;
            return Err(err.into());
        }
        std::fs::write(cluster.build_file(), &build.version)?;
        let _ = std::fs::remove_dir_all(&old);
        let _ = next.remove();
        Ok(Upgrade::Upgraded {
            from: from_build.version,
            to: build.version,
        })
    }

    /// The directory a cluster keeps everything in.
    fn cluster_dir(&self, id: &ClusterId) -> PathBuf {
        let app = data_dir_name(&id.name);
        let namespace = data_dir_name(&id.namespace);
        match id.typ {
            ClusterType::Run => self.run_root.join(app).join(namespace),
            ClusterType::Shadow | ClusterType::Test => self
                .ephemeral_root
                .join(app)
                .join(namespace)
                .join(id.typ.as_str()),
        }
    }
}

impl Default for NativeDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Driver for NativeDriver {
    async fn create_cluster(&self, params: &CreateParams) -> Result<ClusterStatus> {
        let mut install = self.install().await?;
        let cluster = Cluster::new(self.cluster_dir(&params.cluster_id));
        let mut build = Build::read(&install)?;

        let mut server = cluster.server();
        if let Some(server) = &server
            && cluster.started_by() == Some(build.version.clone())
        {
            tracing::debug!(dir = %cluster.dir.display(), "postgres cluster already running");
            let conn = cluster.conn_config(&server.host);
            wait_until_ready(&conn, None, &cluster, START_TIMEOUT).await?;
            return Ok(running(conn));
        }

        // Checked before a server of another build is stopped: a run cluster
        // this build can't start is left as it is, running if it was, so that
        // its data can still be dumped.
        if cluster.data().exists()
            && let Some(made_with) = cluster.catalog_version(&install).await?
            && build
                .catalog_version
                .as_ref()
                .is_some_and(|v| *v != made_with)
        {
            let incompatible = format!(
                "Postgres data directory {} was created with catalog version {made_with}, \
                         which is incompatible with this Postgres build ({}, catalog version {})",
                cluster.data().display(),
                build.version,
                build.catalog_version.as_deref().unwrap_or("unknown"),
            );
            if params.cluster_id.typ == ClusterType::Run {
                // Started on the build it was made with, if that is
                // to be had: its data stays usable until it is
                // upgraded.
                let made_by = cluster.started_by();
                let earlier = match &made_by {
                    Some(version) => self.install_version(version).await,
                    None => None,
                };
                let Some(earlier) = earlier else {
                    return Err(Error::Requirements(format!(
                        "{incompatible}. Dump its data with the Postgres version that \
                                 created it, or reset it (`encore postgres reset`)"
                    )));
                };
                tracing::warn!(
                    dir = %cluster.dir.display(),
                    build = made_by.as_deref().unwrap_or_default(),
                    "{incompatible}; running it on the build it was made with"
                );
                install = earlier;
                build = Build::read(&install)?;
                if let Some(server) = &server
                    && cluster.started_by() == Some(build.version.clone())
                {
                    let conn = cluster.conn_config(&server.host);
                    wait_until_ready(&conn, None, &cluster, START_TIMEOUT).await?;
                    return Ok(running(conn));
                }
            } else {
                tracing::info!("{incompatible}; making it again");
                if let Some(server) = server.take() {
                    cluster.stop(&server).await?;
                }
                cluster.remove()?;
            }
        }
        if let Some(server) = server {
            tracing::info!(
                dir = %cluster.dir.display(),
                build = %build.version,
                "restarting a postgres cluster started by another build of Postgres"
            );
            cluster.stop(&server).await?;
        }
        if !cluster.data().exists() {
            cluster.init(&install, params.memfs).await?;
        }
        cluster.start(&install, &build, params.memfs).await
    }

    async fn cluster_status(&self, id: &ClusterId) -> Result<ClusterStatus> {
        let cluster = Cluster::new(self.cluster_dir(id));
        if let Some(server) = cluster.server() {
            return Ok(running(cluster.conn_config(&server.host)));
        }
        let status = if cluster.data().exists() {
            Status::Stopped
        } else {
            Status::NotFound
        };
        Ok(ClusterStatus {
            status,
            config: None,
        })
    }

    async fn can_destroy_cluster(&self, _id: &ClusterId) -> Result<()> {
        Ok(())
    }

    async fn destroy_cluster(&self, id: &ClusterId) -> Result<()> {
        let cluster = Cluster::new(self.cluster_dir(id));
        if let Some(server) = cluster.server() {
            cluster.stop(&server).await?;
        }
        cluster.remove()
    }

    async fn stop_cluster(&self, id: &ClusterId) -> Result<()> {
        let cluster = Cluster::new(self.cluster_dir(id));
        match cluster.server() {
            Some(server) => cluster.stop(&server).await,
            None => Ok(()),
        }
    }

    async fn fork_cluster(&self, from: &ConnConfig, to: &ClusterId) -> Result<()> {
        let cluster = Cluster::new(self.cluster_dir(to));
        if cluster.data().exists() {
            return Err(Error::Server(format!(
                "cannot fork into {}: a cluster already exists there",
                cluster.dir.display()
            )));
        }
        cluster.branch(from).await
    }

    fn forks_clusters(&self) -> bool {
        true
    }

    async fn check_requirements(&self) -> Result<()> {
        if is_root() {
            return Err(Error::Requirements(format!(
                "Postgres cannot run as root, so the native Postgres driver is unavailable. \
                 Run Encore as a non-root user, or {USE_DOCKER}."
            )));
        }
        match &self.install {
            // Not installed here: a cluster that starts installs it. Unless
            // nothing may be installed when it is needed.
            Install::Component => {
                if encore_lib::components::find("postgres").is_none()
                    && !crate::components::install::auto_install()
                {
                    return Err(Error::Requirements(format!(
                        "Postgres is not installed and automatic component installation is \
                         disabled (components.auto-install). Install it with \
                         `encore component add postgres`, or {USE_DOCKER}."
                    )));
                }
                Ok(())
            }
            Install::At(_) => self.install().await.map(|_| ()),
        }
    }

    async fn clones_by_reflink(&self, _id: &ClusterId) -> bool {
        // The page store clones a database by linking to its template's files.
        true
    }

    fn meta(&self) -> DriverMeta {
        DriverMeta {
            cluster_isolation: true,
        }
    }

    fn kind(&self) -> &'static str {
        "native"
    }
}

/// Whether the daemon runs as root, which Postgres refuses to run as.
#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(unix))]
fn is_root() -> bool {
    false
}

/// `name` as the platform names an executable.
fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// The status of a cluster that is running, reached through `conn`.
fn running(conn: ConnConfig) -> ClusterStatus {
    ClusterStatus {
        status: Status::Running,
        config: Some(conn),
    }
}

/// How to reach a cluster whose server is at `host`: its socket directory,
/// or its TCP address (see [`Listen::host`]).
fn conn_config(host: &str) -> ConnConfig {
    ConnConfig {
        host: host.to_string(),
        superuser: Role {
            typ: RoleType::Superuser,
            username: DEFAULT_SUPERUSER_USERNAME.to_string(),
            password: DEFAULT_SUPERUSER_PASSWORD.to_string(),
        },
        root_database: DEFAULT_ROOT_DATABASE.to_string(),
        tls: false,
    }
}

/// What a Postgres build's `VERSION` file says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Build {
    /// The build, as `<PostgreSQL version>-<commit>`.
    version: String,
    /// The catalog version of the data directories it starts.
    catalog_version: Option<String>,
}

impl Build {
    fn read(install: &Path) -> Result<Self> {
        let path = install.join("VERSION");
        let text = std::fs::read_to_string(&path).map_err(|err| {
            Error::Requirements(format!(
                "Postgres build at {} is missing a VERSION file ({err}); it is not an \
                 Encore-bundled build",
                install.display()
            ))
        })?;
        Self::parse(&text).ok_or_else(|| {
            Error::Requirements(format!("{} does not specify a version", path.display()))
        })
    }

    fn parse(text: &str) -> Option<Self> {
        let value = |key: &str| {
            text.lines().find_map(|line| {
                let (k, v) = line.trim().split_once('=')?;
                (k == key && !v.is_empty()).then(|| v.to_string())
            })
        };
        Some(Self {
            version: value("version")?,
            catalog_version: value("catalog_version"),
        })
    }
}

/// A running server, as its `postmaster.pid` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Server {
    pid: u32,
    /// Where it listens, as a connection names it: its socket directory, or
    /// its TCP address (see [`Listen::host`]).
    host: String,
}

/// Parses a `postmaster.pid`: the server's process id on the first line, and
/// the first socket directory on the fifth; or, for a server listening on TCP
/// alone, whose fifth line is empty, its first address on the sixth, and its
/// port on the fourth.
fn parse_postmaster_pid(text: &str) -> Option<Server> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let pid = lines.first()?.parse().ok()?;
    let line = |n: usize| lines.get(n).copied().filter(|s| !s.is_empty());
    let host = match line(4) {
        Some(socket_dir) => socket_dir.to_string(),
        None => format!("{}:{}", line(5)?, line(3)?.parse::<u16>().ok()?),
    };
    Some(Server { pid, host })
}

/// Where a server is to listen, which is how a connection reaches it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Listen {
    /// A Unix socket in this directory, on [`PORT`]: on Unix.
    Socket(PathBuf),
    /// TCP on [`LOOPBACK`], on this port: elsewhere, where the database proxy
    /// can't reach a Unix socket.
    Tcp(u16),
}

impl Listen {
    /// The cluster host a connection names: the socket directory, or
    /// `<address>:<port>`.
    fn host(&self) -> String {
        match self {
            Listen::Socket(dir) => dir.to_string_lossy().into_owned(),
            Listen::Tcp(port) => format!("{LOOPBACK}:{port}"),
        }
    }
}

/// One cluster's directory.
struct Cluster {
    dir: PathBuf,
}

impl Cluster {
    fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn data(&self) -> PathBuf {
        self.dir.join("data")
    }

    fn log(&self) -> PathBuf {
        self.dir.join("postgres.log")
    }

    /// What pg_ctl printed when it last started the server, where it does
    /// (see [`Self::start_by_pg_ctl`]).
    fn pg_ctl_log(&self) -> PathBuf {
        self.dir.join("pg_ctl.log")
    }

    /// Where the build the server was last started with is written.
    fn build_file(&self) -> PathBuf {
        self.dir.join("build")
    }

    /// The build the server was last started with.
    fn started_by(&self) -> Option<String> {
        std::fs::read_to_string(self.build_file())
            .ok()
            .map(|s| s.trim().to_string())
    }

    /// Where the server is to listen: in its socket directory on Unix, made
    /// if need be; elsewhere on TCP, on a port that is free now.
    fn listen(&self) -> Result<Listen> {
        if cfg!(unix) {
            let dir = self.socket_dir();
            create_private_dir(&dir)?;
            Ok(Listen::Socket(dir))
        } else {
            let port = std::net::TcpListener::bind((LOOPBACK, 0))?
                .local_addr()?
                .port();
            Ok(Listen::Tcp(port))
        }
    }

    /// How to reach the cluster's server at `host`. One on TCP is noted as
    /// this driver's, which is what [`runs_host`] knows it by.
    fn conn_config(&self, host: &str) -> ConnConfig {
        if !host.starts_with('/') {
            tcp_hosts()
                .lock()
                .unwrap()
                .insert(self.dir.clone(), host.to_string());
        }
        conn_config(host)
    }

    /// The directory the server listens in on Unix: one of its own, named for
    /// the data directory, under the temporary directory, which is short
    /// enough for a socket's path where the data directory may not be.
    fn socket_dir(&self) -> PathBuf {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(self.data().to_string_lossy().as_bytes());
        let name = format!("{SOCKET_DIR_PREFIX}{}", &hex::encode(digest)[..16]);
        std::env::temp_dir().join(name)
    }

    /// The server running on this cluster's data, if there is one. A
    /// `postmaster.pid` naming a process that is gone, or that is not this
    /// cluster's Postgres, is one left by a server that didn't stop cleanly:
    /// one naming another process — its id reused since, after a restart of
    /// the machine — is removed, as Postgres would refuse to start for it.
    fn server(&self) -> Option<Server> {
        let pid_file = self.data().join("postmaster.pid");
        let server = parse_postmaster_pid(&std::fs::read_to_string(&pid_file).ok()?)?;
        match process_state(server.pid, &self.data()) {
            ProcessState::Postgres => Some(server),
            ProcessState::Gone => None,
            ProcessState::Other => {
                tracing::debug!(pid = server.pid, file = %pid_file.display(), "removing a stale postmaster.pid");
                let _ = std::fs::remove_file(&pid_file);
                None
            }
        }
    }

    /// The catalog version the data directory was made with, as
    /// `pg_controldata` reports it.
    async fn catalog_version(&self, install: &Path) -> Result<Option<String>> {
        let out = tokio::process::Command::new(install.join("bin").join(exe("pg_controldata")))
            .arg(self.data())
            .env("LC_ALL", "C")
            .output()
            .await?;
        if !out.status.success() {
            return Err(Error::Server(format!(
                "pg_controldata {}: {}",
                self.data().display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|line| {
                let value = line.strip_prefix("Catalog version number:")?;
                Some(value.trim().to_string())
            }))
    }

    /// Makes the data directory: in a directory beside it, renamed into place
    /// once done, so that one `initdb` didn't finish is never started.
    async fn init(&self, install: &Path, ephemeral: bool) -> Result<()> {
        encore_os::fs::create_user_dir(&self.dir)?;
        let staging = self.dir.join("data.init");
        if staging.exists() {
            std::fs::remove_dir_all(&staging)?;
        }
        let mut cmd = tokio::process::Command::new(install.join("bin").join(exe("initdb")));
        // `pg_branch` forks only a cluster with data checksums (or
        // `wal_log_hints`). The build defaults to them; asked for anyway, so
        // that forks don't depend on that default.
        cmd.arg("--pagestore")
            .arg("--data-checksums")
            .arg("-D")
            .arg(&staging)
            .args([
                "-U",
                DEFAULT_SUPERUSER_USERNAME,
                "--auth=trust",
                "-E",
                "UTF8",
            ])
            // The same collation on every machine, until the build has ICU.
            .args([
                "--locale=C",
                "--locale-provider=builtin",
                "--builtin-locale=C.UTF-8",
            ])
            .arg("--no-instructions")
            .env("LC_ALL", "C");
        if ephemeral {
            cmd.arg("--no-sync");
        }
        tracing::debug!(dir = %self.dir.display(), "creating postgres cluster");
        let out = cmd.output().await?;
        if !out.status.success() {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(Error::Server(format!(
                "initdb failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        std::fs::rename(&staging, self.data())?;
        Ok(())
    }

    /// Makes the data directory a branch of the running server `from`
    /// reaches (`pg_branch`), which shares the server's files rather than
    /// copying them. Made beside it and renamed into place, as [`Self::init`]
    /// does. The two directories are on one filesystem, being in one
    /// directory of the app's, which is what lets them share files.
    async fn branch(&self, from: &ConnConfig) -> Result<()> {
        encore_os::fs::create_user_dir(&self.dir)?;
        let staging = self.dir.join("data.branch");
        if staging.exists() {
            std::fs::remove_dir_all(&staging)?;
        }
        let target = staging
            .to_str()
            .ok_or_else(|| Error::Server(format!("{} is not UTF-8", staging.display())))?;

        let mut config = tokio_postgres::Config::new();
        config
            .user(&from.superuser.username)
            .password(&from.superuser.password)
            .dbname(&from.root_database);
        super::apply_host(&mut config, &from.host)
            .map_err(|e| Error::Requirements(e.to_string()))?;
        let failed = |err: tokio_postgres::Error| {
            let detail = err
                .as_db_error()
                .map_or_else(|| err.to_string(), |db| db.message().to_string());
            Error::Server(format!("pg_branch into {}: {detail}", staging.display()))
        };
        let (client, connection) = config.connect(NoTls).await.map_err(failed)?;
        let connection = tokio::spawn(connection);
        tracing::debug!(dir = %self.dir.display(), "branching postgres cluster");
        // Removes what it made of the target if it fails.
        let branched = client
            .execute("SELECT pg_branch($1)", &[&target])
            .await
            .map_err(failed);
        drop(client);
        let _ = connection.await;
        branched?;
        std::fs::rename(&staging, self.data())?;
        Ok(())
    }

    /// Starts the server, in a session of its own so that it outlives the
    /// daemon, and waits for it to accept connections.
    async fn start(&self, install: &Path, build: &Build, ephemeral: bool) -> Result<ClusterStatus> {
        self.start_within(install, build, ephemeral, START_TIMEOUT)
            .await
    }

    /// [`Self::start`], waiting up to `timeout` for the server to accept
    /// connections, and stopping it if it hasn't by then.
    async fn start_within(
        &self,
        install: &Path,
        build: &Build,
        ephemeral: bool,
        timeout: Duration,
    ) -> Result<ClusterStatus> {
        let listen = self.listen()?;
        let extensions = extension_dirs(&build.version);
        let stand_ins = write_stand_ins(&build.version);
        let settings = server_settings(&listen, ephemeral, &extensions, stand_ins.as_deref());
        tracing::debug!(dir = %self.dir.display(), "starting postgres cluster");
        if cfg!(windows) {
            let server = self
                .start_by_pg_ctl(install, &settings, &extensions, timeout)
                .await?;
            std::fs::write(self.build_file(), &build.version)?;
            let conn = self.conn_config(&server.host);
            wait_until_ready(&conn, None, self, timeout).await?;
            watch_for_stand_ins(self.log(), server.pid, self.data());
            return Ok(running(conn));
        }

        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log())?;
        let mut cmd = std::process::Command::new(install.join("bin").join(exe("postgres")));
        cmd.arg("-D").arg(self.data());
        for (name, value) in settings {
            cmd.arg("-c").arg(format!("{name}={value}"));
        }
        cmd.current_dir(&self.dir)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        let mut child = encore_os::process::spawn_detached(cmd)?;
        std::fs::write(self.build_file(), &build.version)?;

        let conn = self.conn_config(&listen.host());
        let ready = wait_until_ready(&conn, Some(&mut child), self, timeout).await;
        let still_running = matches!(child.try_wait(), Ok(None));
        let server = Server {
            pid: child.id(),
            host: conn.host.clone(),
        };
        // Reaped when it exits, so that it doesn't linger as a zombie for as
        // long as the daemon runs.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        if let Err(err) = ready {
            // One that didn't start in time is stopped, rather than left
            // running on its own, for a later start to find and take up.
            if still_running && let Err(stop_err) = self.stop(&server).await {
                tracing::warn!(dir = %self.dir.display(), error = %stop_err, "failed to stop a postgres cluster that didn't start");
            }
            return Err(err);
        }
        watch_for_stand_ins(self.log(), server.pid, self.data());
        Ok(running(conn))
    }

    /// Starts the server with `settings` as `pg_ctl` does, waiting up to
    /// `timeout` for it to accept connections. What the server prints goes to
    /// its log, which pg_ctl's shell opens itself, and what pg_ctl prints to
    /// [`Self::pg_ctl_log`]. How a server starts on Windows: Postgres refuses to run with
    /// administrative rights there, which an elevated shell or a CI runner
    /// has, and `pg_ctl` starts it without them (with a restricted token), as
    /// `initdb` runs itself.
    ///
    /// The server runs in a console of its own, which is hidden, and which the
    /// daemon's Ctrl-C doesn't reach: it outlives the daemon, as on Unix.
    ///
    /// `extensions` are the directories of the optional extensions it may
    /// load (see [`extension_dirs`]), whose `lib/` is put in its `PATH`:
    /// Windows looks there, not beside a module, for the libraries it loads.
    async fn start_by_pg_ctl(
        &self,
        install: &Path,
        settings: &[(&'static str, String)],
        extensions: &[PathBuf],
        timeout: Duration,
    ) -> Result<Server> {
        // Not the server's log: the shell would find it open, and fail to
        // open it too.
        let out = std::fs::File::create(self.pg_ctl_log())?;
        // Options for the server's command line, which pg_ctl runs through
        // the shell (CMD.EXE).
        let options = settings
            .iter()
            .flat_map(|(name, value)| ["-c".to_string(), format!("{name}={value}")])
            .map(|arg| quote_windows_arg(&arg))
            .collect::<Vec<_>>()
            .join(" ");
        let mut cmd = std::process::Command::new(install.join("bin").join(exe("pg_ctl")));
        cmd.arg("start")
            .arg("-w")
            .arg("-t")
            .arg(timeout.as_secs_f64().ceil().to_string())
            .arg("-D")
            .arg(self.data())
            .arg("-l")
            .arg(self.log())
            .arg("-o")
            .arg(options)
            .current_dir(&self.dir)
            .stdin(std::process::Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out);
        if let Some(path) = library_path(extensions, std::env::var_os("PATH")) {
            cmd.env("PATH", path);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let status = tokio::process::Command::from(cmd).status().await?;
        if !status.success() {
            let pg_ctl = std::fs::read_to_string(self.pg_ctl_log()).unwrap_or_default();
            let tail = format!("{}\n{}", pg_ctl.trim(), self.log_tail());
            // Still starting: one that didn't start in time is stopped, as
            // on Unix.
            if let Some(server) = self.server() {
                if let Err(stop_err) = self.stop(&server).await {
                    tracing::warn!(dir = %self.dir.display(), error = %stop_err, "failed to stop a postgres cluster that didn't start");
                }
                return Err(Error::Timeout(format!(
                    "postgres in {} did not accept connections in time:\n{tail}",
                    self.dir.display()
                )));
            }
            return Err(Error::Server(format!(
                "postgres failed to start ({status} from pg_ctl):\n{tail}"
            )));
        }
        self.server().ok_or_else(|| {
            Error::Server(format!(
                "pg_ctl started postgres, but {} does not contain its PID",
                self.data().join("postmaster.pid").display()
            ))
        })
    }

    /// Asks the server to stop, ending its sessions (`SIGINT`), and waits for
    /// it to. One that hasn't after [`STOP_TIMEOUT`] is told to stop at once.
    async fn stop(&self, server: &Server) -> Result<()> {
        tracing::debug!(dir = %self.dir.display(), pid = server.pid, "stopping postgres cluster");
        signal(server.pid, Signal::Stop)?;
        if wait_for_exit(server.pid, &self.data(), STOP_TIMEOUT).await {
            self.forget_host();
            return Ok(());
        }
        tracing::warn!(dir = %self.dir.display(), "postgres cluster didn't stop in time; stopping it at once");
        signal(server.pid, Signal::StopNow)?;
        if wait_for_exit(server.pid, &self.data(), Duration::from_secs(10)).await {
            self.forget_host();
            return Ok(());
        }
        Err(Error::Timeout(format!(
            "postgres server for {} (pid {}) did not stop",
            self.dir.display(),
            server.pid
        )))
    }

    /// Stops knowing the cluster's TCP address as this driver's: once its
    /// server has stopped, the port may go to another server, which
    /// [`runs_host`] must not take for one of these.
    fn forget_host(&self) {
        tcp_hosts().lock().unwrap().remove(&self.dir);
    }

    /// Removes the cluster's directory, and its socket's.
    fn remove(&self) -> Result<()> {
        self.forget_host();
        let _ = std::fs::remove_dir_all(self.socket_dir());
        match std::fs::remove_dir_all(&self.dir) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    /// The end of the server's log, to say why it didn't start.
    fn log_tail(&self) -> String {
        let text = std::fs::read_to_string(self.log()).unwrap_or_default();
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(10)..].join("\n")
    }
}

/// Where the optional extensions built for the Postgres build `version` are,
/// or would be once installed (`postgres/<extension>` components, see
/// `encore_lib::components`): each one's directory, holding
/// `share/extension/` (its control and script files) and `lib/` (its
/// libraries), as a Postgres installation does.
///
/// Every one the manifest lists for the build is given, installed or not:
/// Postgres skips a directory that doesn't exist and looks again on each
/// `CREATE EXTENSION`, so one installed while the server runs is found
/// without a restart or a reload. Those installed for the build that the
/// manifest no longer lists are given too.
pub(crate) fn extension_dirs(version: &str) -> Vec<PathBuf> {
    use encore_lib::components::{Manifest, Platform, Store};
    let host = Platform::host();
    let extends_build = |name: &str, extends: Option<&str>| {
        name.starts_with("postgres/") && extends == Some(version)
    };
    let stores: Vec<Store> = Store::system().into_iter().chain(Store::user()).collect();
    let mut dirs = Vec::new();
    for entry in Manifest::current().entries() {
        if extends_build(entry.name.as_str(), entry.extends.as_deref()) {
            dirs.extend(stores.iter().map(|store| store.dir(entry, host)));
        }
    }
    for store in &stores {
        for installed in store.list() {
            let m = &installed.metadata;
            if extends_build(&m.name, m.extends.as_deref()) && m.platform == host.to_string() {
                dirs.push(installed.dir);
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

/// What [`NativeDriver::upgrade`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Upgrade {
    /// Nothing: the cluster's data is of the build's catalog version
    /// already, which it is started on.
    Current(String),
    /// Moved from one build to another.
    Upgraded { from: String, to: String },
}

/// Runs one of the build's client programs, `tool`, against the server
/// `conn` reaches as the superuser, with `args`. Returns what it wrote to
/// stderr; fails when it fails.
async fn run_tool(tool: PathBuf, conn: &ConnConfig, args: &[&OsStr]) -> Result<String> {
    let port = PORT.to_string();
    let (host, port) = super::split_host_port(&conn.host).unwrap_or((&conn.host, &port));
    let out = tokio::process::Command::new(&tool)
        .args(["-h", host, "-p", port, "-U"])
        .arg(&conn.superuser.username)
        .args(args)
        .env("PGPASSWORD", &conn.superuser.password)
        .env("LC_ALL", "C")
        .output()
        .await?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(Error::Server(format!(
            "{} failed: {}",
            tool.file_name().unwrap_or_default().to_string_lossy(),
            stderr.trim()
        )));
    }
    Ok(stderr)
}

/// The `PATH` of a server that may load the optional extensions in
/// `extensions` (see [`extension_dirs`]) on Windows: each one's `lib/`, then
/// `path`, the daemon's. Windows finds the libraries a module loads in `PATH`,
/// and not beside the module, as other systems do with the paths the modules
/// name. `None` when there's no extension, or when `PATH` can't hold one of
/// the directories, which is left out, as `server_settings` leaves it out.
fn library_path(extensions: &[PathBuf], path: Option<OsString>) -> Option<OsString> {
    let libs: Vec<PathBuf> = extensions
        .iter()
        .map(|dir| dir.join("lib"))
        .filter(|dir| std::env::join_paths([dir]).is_ok())
        .collect();
    if libs.is_empty() {
        return None;
    }
    let rest = path.iter().flat_map(std::env::split_paths);
    std::env::join_paths(libs.into_iter().chain(rest)).ok()
}

/// What a stand-in's error says, before the component's name, so that
/// [`watch_for_stand_ins`] can find it in the server's log.
const STAND_IN_MARK: &str = "is an optional Encore component (";

/// Writes a stand-in for each optional extension the manifest lists for the
/// Postgres build `version` (see [`extension_dirs`]), and returns the
/// directory holding them, to be searched after the extensions themselves.
///
/// A stand-in is a control file whose script fails, saying which component
/// the extension is in and how to install it: what `CREATE EXTENSION` says
/// for one that isn't installed, rather than Postgres's "is not available".
/// It also lists the extension in `pg_available_extensions`, as not
/// installed. Once the component is installed, the real control file, found
/// first, takes its place.
fn write_stand_ins(version: &str) -> Option<PathBuf> {
    let manifest = encore_lib::components::Manifest::current();
    let auto_install = crate::components::install::auto_install();
    let mut extensions = Vec::new();
    for entry in manifest.currents() {
        if entry.name.as_str().starts_with("postgres/") && entry.extends.as_deref() == Some(version)
        {
            for provided in &entry.provides {
                extensions.push((provided.clone(), entry.name.to_string()));
            }
        }
    }
    if extensions.is_empty() {
        return None;
    }
    let base = encore_lib::paths::cache_dir()?
        .join("postgres")
        .join("extension-stand-ins")
        .join(data_dir_name(version));
    let dir = base.join("share").join("extension");
    std::fs::create_dir_all(&dir).ok()?;
    for (extension, component) in extensions {
        let (message, hint) = stand_in_text(&extension, &component, auto_install);
        let control = format!(
            "comment = 'an optional Encore component ({component}), not installed'\n\
             default_version = 'not-installed'\n\
             relocatable = true\n"
        );
        let script = format!(
            "DO $encore$ BEGIN RAISE EXCEPTION '{}' USING HINT = '{}', \
             ERRCODE = 'feature_not_supported'; END $encore$;\n",
            message.replace('\'', "''"),
            hint.replace('\'', "''"),
        );
        // Names a control file can't be named after aren't written.
        if extension.contains(['/', '\\', '\'']) {
            continue;
        }
        let _ = std::fs::write(dir.join(format!("{extension}.control")), control);
        let _ = std::fs::write(dir.join(format!("{extension}--not-installed.sql")), script);
    }
    Some(base)
}

/// What a stand-in for `extension`, in `component`, says, and its hint.
fn stand_in_text(extension: &str, component: &str, auto_install: bool) -> (String, String) {
    let message =
        format!("extension \"{extension}\" {STAND_IN_MARK}{component}), which isn't installed");
    let hint = if auto_install {
        format!(
            "It is being installed now; run the statement again once installation completes \
             (check with `encore component ls {component}`). Migrations that create it will wait \
             automatically."
        )
    } else {
        format!("Install it with `encore component add {component}`, then run the statement again.")
    };
    (message, hint)
}

/// Follows the log of the server `pid` runs on `data` while it runs, and
/// installs a component whose stand-in a statement ran into (see
/// [`write_stand_ins`]), when installing what is needed is allowed: for the
/// statement to succeed when run again.
fn watch_for_stand_ins(log: PathBuf, pid: u32, data: PathBuf) {
    if !encore_lib::components::Manifest::current()
        .currents()
        .any(|e| e.name.as_str().starts_with("postgres/"))
    {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let mut offset = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !matches!(process_state(pid, &data), ProcessState::Postgres) {
                break;
            }
            let Ok(text) = std::fs::read(&log) else {
                continue;
            };
            let len = text.len() as u64;
            if len < offset {
                offset = 0;
            }
            let new = String::from_utf8_lossy(&text[offset as usize..]).into_owned();
            offset = len;
            for component in stand_ins_hit(&new) {
                tracing::info!(%component, "installing an extension a statement asked for");
                crate::components::Installer::global()
                    .prefetch(&component, encore_lib::components::Platform::host());
            }
        }
    });
}

/// The components whose stand-ins the log text `text` shows a statement ran
/// into.
fn stand_ins_hit(text: &str) -> Vec<String> {
    let mut hit = Vec::new();
    for line in text.lines().filter(|l| l.contains("ERROR:")) {
        let Some(at) = line.find(STAND_IN_MARK) else {
            continue;
        };
        let rest = &line[at + STAND_IN_MARK.len()..];
        if let Some(component) = rest.split(')').next()
            && component.starts_with("postgres/")
            && !hit.iter().any(|c| c == component)
        {
            hit.push(component.to_string());
        }
    }
    hit
}

/// The settings a server is started with. On the command line rather than in
/// `postgresql.conf`, so that a daemon of a later Encore starts the clusters
/// an earlier one made as it would its own.
///
/// `extensions` are the directories of the optional extensions it may load
/// (see [`extension_dirs`]), searched after the build's own, and `stand_ins`
/// that of their stand-ins (see [`write_stand_ins`]), searched last, so that
/// an installed extension shadows its stand-in.
fn server_settings(
    listen: &Listen,
    ephemeral: bool,
    extensions: &[PathBuf],
    stand_ins: Option<&Path>,
) -> Vec<(&'static str, String)> {
    let mut settings = match listen {
        Listen::Socket(dir) => vec![
            ("listen_addresses", String::new()),
            ("port", PORT.to_string()),
            (
                "unix_socket_directories",
                dir.to_string_lossy().into_owned(),
            ),
            ("unix_socket_permissions", "0700".to_string()),
        ],
        Listen::Tcp(port) => vec![
            ("listen_addresses", LOOPBACK.to_string()),
            ("port", port.to_string()),
            ("unix_socket_directories", String::new()),
        ],
    };
    settings.extend([
        // Many clusters may run at once, one for each namespace in use.
        ("max_connections", "200".to_string()),
        ("shared_buffers", "64MB".to_string()),
    ]);
    // Both lists are separated by the platform's path separator, which a
    // directory can't hold then: one that does is left out.
    let separator = if cfg!(windows) { ';' } else { ':' };
    let usable = |dirs: &mut dyn Iterator<Item = &Path>| -> Vec<String> {
        dirs.map(|dir| dir.to_string_lossy().into_owned())
            .filter(|dir| !dir.contains(separator))
            .collect()
    };
    let libraries = usable(&mut extensions.iter().map(PathBuf::as_path));
    let controls = usable(&mut extensions.iter().map(PathBuf::as_path).chain(stand_ins));
    // An entry names the directory above `extension/`, which Postgres
    // appends. A control file found there loads its `$libdir/` module from
    // `dynamic_library_path`.
    let path = |base: &str, dirs: &[String], sub: &str| {
        std::iter::once(base.to_string())
            .chain(dirs.iter().map(|dir| format!("{dir}/{sub}")))
            .collect::<Vec<_>>()
            .join(&separator.to_string())
    };
    if !controls.is_empty() {
        settings.push((
            "extension_control_path",
            path("$system", &controls, "share"),
        ));
    }
    if !libraries.is_empty() {
        settings.push(("dynamic_library_path", path("$libdir", &libraries, "lib")));
    }
    if ephemeral {
        // What's in a test or shadow cluster can be made again.
        settings.push(("fsync", "off".to_string()));
        settings.push(("synchronous_commit", "off".to_string()));
        settings.push(("full_page_writes", "off".to_string()));
    }
    settings
}

/// `arg` quoted for a Windows command line, as a program's C runtime splits
/// it into arguments: in double quotes, with a quote in it escaped, and the
/// backslashes before one, or before the closing quote, doubled.
fn quote_windows_arg(arg: &str) -> String {
    let mut quoted = String::from('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                quoted.push_str(&"\\".repeat(backslashes));
                quoted.push(c);
                backslashes = 0;
            }
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    quoted
}

/// Makes `dir`, or makes sure it is, a directory only the user can enter.
fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Waits up to `timeout` until the server behind `conn` completes a
/// handshake. With the `child` just started, fails as soon as that exits,
/// with what it logged.
async fn wait_until_ready(
    conn: &ConnConfig,
    mut child: Option<&mut std::process::Child>,
    cluster: &Cluster,
    timeout: Duration,
) -> Result<()> {
    let mut config = tokio_postgres::Config::new();
    config
        .user(&conn.superuser.username)
        .dbname(&conn.root_database)
        .connect_timeout(Duration::from_secs(2));
    super::apply_host(&mut config, &conn.host).map_err(|e| Error::Requirements(e.to_string()))?;

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        // Failing while it starts, or recovers after a crash or a branch.
        let last_err = match config.connect(NoTls).await {
            Ok((client, connection)) => {
                drop(client);
                let _ = connection.await;
                return Ok(());
            }
            Err(err) => err.to_string(),
        };
        if let Some(child) = child.as_deref_mut()
            && let Some(status) = child.try_wait()?
        {
            return Err(Error::Server(format!(
                "postgres exited ({status}) before accepting connections:\n{}",
                cluster.log_tail()
            )));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::Timeout(format!(
                "postgres in {} did not accept connections in time: {last_err}\n{}",
                cluster.dir.display(),
                cluster.log_tail()
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What a process id names.
#[derive(Debug, PartialEq, Eq)]
enum ProcessState {
    /// The Postgres server of the data directory.
    Postgres,
    /// Some other process, which reused a server's id.
    Other,
    /// No process.
    Gone,
}

/// What `pid` names, for the server of the data directory `data`. A Postgres
/// server works in its data directory, which tells it from another's; where
/// the system doesn't say what a process's working directory is, a Postgres
/// is taken to be this one. Both are compared canonicalized, as each may
/// name the directory its own way: on Windows, by a short (8.3) name, or with
/// a trailing separator.
fn process_state(pid: u32, data: &Path) -> ProcessState {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let pid = Pid::from_u32(pid);
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always),
    );
    let Some(process) = system.process(pid) else {
        return ProcessState::Gone;
    };
    if process.name() != std::ffi::OsStr::new(&exe("postgres")) {
        return ProcessState::Other;
    }
    match (
        process.cwd().map(encore_lib::paths::canonicalize),
        encore_lib::paths::canonicalize(data),
    ) {
        (Some(Ok(cwd)), Ok(data)) if cwd != data => ProcessState::Other,
        _ => ProcessState::Postgres,
    }
}

/// How a server is asked to stop.
#[derive(Debug, Clone, Copy)]
enum Signal {
    /// Ending its sessions first (fast shutdown).
    Stop,
    /// At once, recovering on the next start (immediate shutdown).
    StopNow,
}

#[cfg(unix)]
fn signal(pid: u32, signal: Signal) -> Result<()> {
    let signal = match signal {
        Signal::Stop => libc::SIGINT,
        Signal::StopNow => libc::SIGQUIT,
    };
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return Ok(());
    };
    if pid <= 1 {
        return Ok(());
    }
    // SAFETY: kill has no memory-safety preconditions; the pid is a single
    // positive process id, never a group.
    if unsafe { libc::kill(pid, signal) } == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        // Gone already.
        Some(libc::ESRCH) => Ok(()),
        _ => Err(err.into()),
    }
}

/// Postgres on Windows has no signals of its own: a server takes them on a
/// pipe named for its pid, as a byte holding the Unix signal's number, which
/// it echoes back. `pg_ctl kill` sends them so.
#[cfg(windows)]
fn signal(pid: u32, signal: Signal) -> Result<()> {
    use std::io::{Read, Write};
    // ERROR_PIPE_BUSY: the server is taking another signal.
    const PIPE_BUSY: i32 = 231;
    let byte: u8 = match signal {
        Signal::Stop => 2,    // SIGINT
        Signal::StopNow => 3, // SIGQUIT
    };
    let pipe = format!(r"\\.\pipe\pgsignal_{pid}");
    for _ in 0..50 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pipe)
        {
            Ok(mut pipe) => {
                pipe.write_all(&[byte])?;
                let mut echo = [0u8];
                let _ = pipe.read(&mut echo);
                return Ok(());
            }
            // Gone already.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) if err.raw_os_error() == Some(PIPE_BUSY) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(Error::Timeout(format!(
        "postgres server (pid {pid}) did not accept the stop signal"
    )))
}

#[cfg(not(any(unix, windows)))]
fn signal(_pid: u32, _signal: Signal) -> Result<()> {
    Err(Error::Unsupported)
}

/// Waits up to `timeout` for the server `pid` of the data directory `data` to
/// exit, reporting whether it did.
async fn wait_for_exit(pid: u32, data: &Path, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if process_state(pid, data) != ProcessState::Postgres {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Links the directory `to` to `from`, as another build laid out beside
    /// the real one.
    fn link_dir(from: &Path, to: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(from, to).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(from, to).unwrap();
    }

    #[test]
    fn a_removed_cluster_s_tcp_address_is_no_longer_known_as_its() {
        let dir = tempfile::tempdir().unwrap();
        let cluster = Cluster::new(dir.path().join("cluster"));
        let host = "127.0.0.1:59999";
        let _ = cluster.conn_config(host);
        assert!(runs_host(host));
        cluster.remove().unwrap();
        assert!(!runs_host(host));
    }

    #[test]
    fn reads_the_server_from_postmaster_pid() {
        let text = "4242\n/data/encore/postgres/app/default/data\n1760000000\n5432\n\
                    /tmp/encore-pg-0123456789abcdef\n\n  1234567    65536\nready   \n";
        assert_eq!(
            parse_postmaster_pid(text),
            Some(Server {
                pid: 4242,
                host: "/tmp/encore-pg-0123456789abcdef".to_string(),
            })
        );
        // Listening on TCP alone: no socket directory, but an address.
        let text = "4242\r\nC:/encore/postgres/app/default/data\r\n1760000000\r\n54321\r\n\r\n\
                    127.0.0.1\r\n  1234567    65536\r\nready   \r\n";
        assert_eq!(
            parse_postmaster_pid(text),
            Some(Server {
                pid: 4242,
                host: "127.0.0.1:54321".to_string(),
            })
        );
        // Written in pieces as the server starts: where it listens not yet.
        assert_eq!(parse_postmaster_pid("4242\n/data\n1760000000\n"), None);
        assert_eq!(
            parse_postmaster_pid("4242\n/data\n1760000000\n5432\n\n"),
            None
        );
        assert_eq!(parse_postmaster_pid(""), None);
    }

    #[test]
    fn reads_the_build_from_version() {
        let build = Build::parse(
            "version=19beta4-f92153134937\npg_version=19beta4\n\
             catalog_version=202610123\ncommit=f92153134937c0300c04556839ed3dc3172f8316\n",
        )
        .unwrap();
        assert_eq!(build.version, "19beta4-f92153134937");
        assert_eq!(build.catalog_version.as_deref(), Some("202610123"));
        assert_eq!(Build::parse("pg_version=19\n"), None);
    }

    #[test]
    fn run_clusters_are_kept_apart_from_the_others() {
        let driver = NativeDriver::with_dirs(
            Err("none".to_string()),
            PathBuf::from("/data"),
            PathBuf::from("/cache"),
        );
        let dir = |namespace: &str, typ| {
            driver.cluster_dir(&ClusterId::with_namespace("app", namespace, typ))
        };
        assert_eq!(
            dir("default", ClusterType::Run),
            Path::new("/data/app/default")
        );
        assert_eq!(
            dir("default", ClusterType::Test),
            Path::new("/cache/app/default/test")
        );
        assert_eq!(
            dir("default", ClusterType::Shadow),
            Path::new("/cache/app/default/shadow")
        );
        // A namespace that is no plain name gets a directory of its own.
        assert_eq!(dir("a/b", ClusterType::Run), Path::new("/data/app/%612f62"));
    }

    #[test]
    fn a_socket_path_fits_where_a_data_directory_might_not() {
        let long = PathBuf::from("/Users/someone/Library/Application Support/encore/postgres")
            .join("a".repeat(60))
            .join("b".repeat(60));
        let socket = Cluster::new(long).socket_dir().join(".s.PGSQL.5432.lock");
        // macOS allows 104 bytes, of which its temporary directory takes up to 49.
        assert!(
            socket.to_string_lossy().len() <= 104,
            "{} is too long",
            socket.display()
        );
    }

    #[test]
    fn extensions_are_searched_after_the_build_s_own() {
        // The lists' separator: `;` on Windows, where `:` is in every path.
        let sep = if cfg!(windows) { ";" } else { ":" };
        let settings: std::collections::BTreeMap<_, _> = server_settings(
            &Listen::Socket(PathBuf::from("/tmp/s")),
            false,
            &[
                PathBuf::from("/store/postgres/postgis/3.6.1+19.1/darwin-arm64"),
                // Holds the separator, so can't be listed.
                PathBuf::from(format!("/a{sep}b")),
            ],
            Some(Path::new("/cache/stand-ins")),
        )
        .into_iter()
        .collect();
        assert_eq!(
            settings["extension_control_path"],
            [
                "$system",
                "/store/postgres/postgis/3.6.1+19.1/darwin-arm64/share",
                "/cache/stand-ins/share"
            ]
            .join(sep)
        );
        assert_eq!(
            settings["dynamic_library_path"],
            [
                "$libdir",
                "/store/postgres/postgis/3.6.1+19.1/darwin-arm64/lib"
            ]
            .join(sep)
        );
        // None: the build's own only.
        let plain = server_settings(&Listen::Socket(PathBuf::from("/tmp/s")), false, &[], None);
        assert!(!plain.iter().any(|(n, _)| *n == "extension_control_path"));
    }

    #[test]
    fn extensions_libraries_are_found_in_path_first() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let ext = PathBuf::from("/store/postgres/postgis/3.7.0+19.0/windows-amd64");
        let path = library_path(
            &[ext.clone(), PathBuf::from(format!("/a{sep}b"))],
            Some(OsString::from(format!("/usr/bin{sep}/bin"))),
        )
        .unwrap();
        let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        assert_eq!(
            dirs,
            [
                ext.join("lib"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/bin")
            ]
        );
        // Without extensions, PATH is the daemon's.
        assert_eq!(library_path(&[], Some(OsString::from("/bin"))), None);
        // And without a PATH, the extensions' alone.
        let alone = library_path(std::slice::from_ref(&ext), None).unwrap();
        assert_eq!(
            std::env::split_paths(&alone).collect::<Vec<_>>(),
            [ext.join("lib")]
        );
    }

    #[test]
    fn a_stand_in_s_error_names_the_component_to_install() {
        let (message, hint) = stand_in_text("postgis", "postgres/postgis", false);
        assert_eq!(
            message,
            "extension \"postgis\" is an optional Encore component (postgres/postgis), which \
             isn't installed"
        );
        assert!(hint.contains("encore component add postgres/postgis"));
        let log = format!(
            "2026-11-11 00:25:37.397 CET [71477] ERROR:  {message}\n\
             2026-11-11 00:25:37.397 CET [71477] HINT:  {hint}\n\
             2026-11-11 00:25:38.000 CET [71477] LOG:  {message}\n"
        );
        assert_eq!(stand_ins_hit(&log), ["postgres/postgis"]);
        assert!(stand_ins_hit("ERROR:  extension \"x\" is not available").is_empty());
    }

    #[test]
    fn a_cluster_of_this_driver_is_known_by_its_socket() {
        let cluster = Cluster::new(PathBuf::from("/data/app/default"));
        assert!(runs_host(&cluster.socket_dir().to_string_lossy()));
        assert!(!runs_host("127.0.0.1"));
        assert!(!runs_host("/var/run/postgresql"));
    }

    #[test]
    fn a_cluster_of_this_driver_on_tcp_is_known_by_the_address_it_was_given() {
        let cluster = Cluster::new(PathBuf::from("/data/app/tcp"));
        assert!(!runs_host("127.0.0.1:1"));
        let conn = cluster.conn_config(&Listen::Tcp(1).host());
        assert_eq!(conn.host, "127.0.0.1:1");
        assert!(runs_host("127.0.0.1:1"));
        // Started again, on another port: the one it had is no longer its.
        cluster.conn_config(&Listen::Tcp(2).host());
        assert!(runs_host("127.0.0.1:2"));
        assert!(!runs_host("127.0.0.1:1"));
    }

    #[test]
    fn an_argument_is_quoted_as_windows_splits_a_command_line() {
        assert_eq!(quote_windows_arg("-c"), r#""-c""#);
        assert_eq!(
            quote_windows_arg(r"dynamic_library_path=$libdir;C:\Program Files\x\lib"),
            r#""dynamic_library_path=$libdir;C:\Program Files\x\lib""#
        );
        assert_eq!(
            quote_windows_arg("unix_socket_directories="),
            r#""unix_socket_directories=""#
        );
        assert_eq!(quote_windows_arg(r"a\"), r#""a\\""#);
        assert_eq!(quote_windows_arg(r#"a\"b"#), r#""a\\\"b""#);
    }

    #[test]
    fn a_cluster_on_tcp_listens_on_the_loopback_interface_alone() {
        let settings: std::collections::BTreeMap<_, _> =
            server_settings(&Listen::Tcp(54321), false, &[], None)
                .into_iter()
                .collect();
        assert_eq!(settings["listen_addresses"], "127.0.0.1");
        assert_eq!(settings["port"], "54321");
        assert_eq!(settings["unix_socket_directories"], "");
    }

    #[test]
    fn only_ephemeral_clusters_skip_durability() {
        let settings = |ephemeral| {
            server_settings(
                &Listen::Socket(PathBuf::from("/tmp/s")),
                ephemeral,
                &[],
                None,
            )
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
        };
        assert!(settings(false).contains(&"listen_addresses=".to_string()));
        assert!(!settings(false).iter().any(|s| s.starts_with("fsync")));
        assert!(settings(true).contains(&"fsync=off".to_string()));
    }

    #[tokio::test]
    async fn without_a_build_the_requirements_say_where_to_get_one() {
        let dir = tempfile::tempdir().unwrap();
        let driver = NativeDriver::with_dirs(
            Ok(dir.path().join("nothing")),
            dir.path().join("run"),
            dir.path().join("cache"),
        );
        let err = driver.check_requirements().await.unwrap_err().to_string();
        assert!(err.contains("ENCORE_POSTGRES_ROOT"), "{err}");
    }

    /// Stops the servers of the clusters under `root` when dropped, so that a
    /// failing test doesn't leave them running.
    struct StopAll(PathBuf);

    impl Drop for StopAll {
        fn drop(&mut self) {
            for entry in walk(&self.0) {
                if entry.ends_with("postmaster.pid")
                    && let Some(server) = std::fs::read_to_string(&entry)
                        .ok()
                        .and_then(|text| parse_postmaster_pid(&text))
                {
                    let _ = signal(server.pid, Signal::StopNow);
                }
            }
        }
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                found.extend(walk(&path));
            } else {
                found.push(path);
            }
        }
        found
    }

    async fn query(status: &ClusterStatus, database: &str, sql: &str) -> Vec<String> {
        let conn = status.config.as_ref().expect("running");
        let mut config = tokio_postgres::Config::new();
        config.user(&conn.superuser.username).dbname(database);
        super::super::apply_host(&mut config, &conn.host).unwrap();
        let (client, connection) = config.connect(NoTls).await.expect("connect");
        tokio::spawn(connection);
        client
            .simple_query(sql)
            .await
            .expect(sql)
            .into_iter()
            .filter_map(|message| match message {
                tokio_postgres::SimpleQueryMessage::Row(row) => row.get(0).map(str::to_string),
                _ => None,
            })
            .collect()
    }

    fn server_pid(driver: &NativeDriver, id: &ClusterId) -> u32 {
        Cluster::new(driver.cluster_dir(id))
            .server()
            .expect("a server")
            .pid
    }

    /// A cluster's whole life on a real build of the bundled Postgres: made,
    /// used, stopped, started again, adopted by a daemon that started again,
    /// restarted on another build, and destroyed. Skipped without a build
    /// (`ENCORE_POSTGRES_ROOT`).
    #[tokio::test]
    async fn lifecycle() {
        let Some(install) = encore_lib::toolchain::postgres_path()
            .ok()
            .filter(|root| root.join("bin").join(exe("postgres")).is_file())
        else {
            eprintln!("skipping the native driver's lifecycle test: set ENCORE_POSTGRES_ROOT");
            return;
        };
        if is_root() {
            eprintln!("skipping the native driver's lifecycle test: running as root");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let _stop = StopAll(dir.path().to_path_buf());
        let driver = |install: &Path| {
            NativeDriver::with_dirs(
                Ok(install.to_path_buf()),
                dir.path().join("run"),
                dir.path().join("cache"),
            )
        };
        let native = driver(&install);
        native.check_requirements().await.expect("requirements");
        let id = ClusterId::new("app", ClusterType::Run);
        assert_eq!(
            native.cluster_status(&id).await.unwrap().status,
            Status::NotFound
        );

        // Made, on the page store, and used.
        let status = native
            .create_cluster(&CreateParams::new(id.clone()))
            .await
            .unwrap();
        assert_eq!(status.status, Status::Running);
        query(&status, "postgres", "CREATE TABLE t AS SELECT 1 AS a").await;
        assert_eq!(
            query(&status, "postgres", "SHOW pagestore_auto_freeze").await,
            ["on"]
        );
        // With checksums, which forking it with `pg_branch` needs.
        assert_eq!(
            query(&status, "postgres", "SHOW data_checksums").await,
            ["on"]
        );

        // A database cloned from a frozen template shares its files.
        query(&status, "postgres", "CREATE DATABASE tmpl").await;
        query(
            &status,
            "tmpl",
            "CREATE TABLE b AS SELECT g FROM generate_series(1, 1000) g",
        )
        .await;
        query(&status, "postgres", "SELECT pg_pagestore_freeze('tmpl')").await;
        query(
            &status,
            "postgres",
            "CREATE DATABASE c TEMPLATE tmpl STRATEGY = SNAPSHOT",
        )
        .await;
        assert_eq!(
            query(&status, "c", "SELECT count(*) FROM b").await,
            ["1000"]
        );

        // A fork has what the cluster had, and is its own from then on.
        let fork = ClusterId::with_namespace("app", "feature", ClusterType::Run);
        assert!(native.forks_clusters());
        native
            .fork_cluster(status.config.as_ref().unwrap(), &fork)
            .await
            .expect("fork");
        assert_eq!(
            native.cluster_status(&fork).await.unwrap().status,
            Status::Stopped
        );
        let forked = native
            .create_cluster(&CreateParams::new(fork.clone()))
            .await
            .unwrap();
        assert_eq!(
            query(&forked, "c", "SELECT count(*) FROM b").await,
            ["1000"]
        );
        query(&forked, "postgres", "INSERT INTO t VALUES (2)").await;
        assert_eq!(
            query(&status, "postgres", "SELECT count(*) FROM t").await,
            ["1"]
        );
        query(&status, "postgres", "DELETE FROM t WHERE a = 2").await;
        assert_eq!(
            query(&forked, "postgres", "SELECT count(*) FROM t").await,
            ["2"]
        );
        // Not over a cluster that is there already.
        let err = native
            .fork_cluster(status.config.as_ref().unwrap(), &fork)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("already exists"), "{err}");
        native.destroy_cluster(&fork).await.unwrap();

        // Another data directory's server isn't taken for this one's.
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        assert_eq!(
            process_state(server_pid(&native, &id), &elsewhere),
            ProcessState::Other
        );

        // A daemon that started again finds the server, and leaves it be.
        let pid = server_pid(&native, &id);
        let restarted = driver(&install);
        let again = restarted.cluster_status(&id).await.unwrap();
        assert_eq!(again, status);
        restarted
            .create_cluster(&CreateParams::new(id.clone()))
            .await
            .unwrap();
        assert_eq!(server_pid(&restarted, &id), pid);

        // Stopped, it keeps its data, and starts again.
        native.stop_cluster(&id).await.unwrap();
        assert_eq!(
            native.cluster_status(&id).await.unwrap().status,
            Status::Stopped
        );
        let status = native
            .create_cluster(&CreateParams::new(id.clone()))
            .await
            .unwrap();
        assert_eq!(query(&status, "postgres", "SELECT a FROM t").await, ["1"]);

        // Another build of the same catalog version restarts the server on it.
        let other = dir.path().join("other-build");
        std::fs::create_dir(&other).unwrap();
        for part in ["bin", "lib", "share"] {
            link_dir(&install.join(part), &other.join(part));
        }
        let version = std::fs::read_to_string(install.join("VERSION")).unwrap();
        let catalog = Build::parse(&version).unwrap().catalog_version.unwrap();
        std::fs::write(
            other.join("VERSION"),
            format!("version=19-other\ncatalog_version={catalog}\n"),
        )
        .unwrap();
        let pid = server_pid(&native, &id);
        let status = driver(&other)
            .create_cluster(&CreateParams::new(id.clone()))
            .await
            .unwrap();
        assert_ne!(server_pid(&native, &id), pid);
        assert_eq!(query(&status, "postgres", "SELECT a FROM t").await, ["1"]);

        // One of another catalog version: a run cluster is left alone, still
        // running, and a test cluster made again.
        let newer = dir.path().join("newer-build");
        std::fs::create_dir(&newer).unwrap();
        for part in ["bin", "lib", "share"] {
            link_dir(&install.join(part), &newer.join(part));
        }
        std::fs::write(
            newer.join("VERSION"),
            "version=20-newer\ncatalog_version=1\n",
        )
        .unwrap();
        let pid = server_pid(&native, &id);
        let err = driver(&newer)
            .create_cluster(&CreateParams::new(id.clone()))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("catalog version"), "{err}");
        assert_eq!(server_pid(&native, &id), pid);
        let test_id = ClusterId::new("app", ClusterType::Test);
        let status = native
            .create_cluster(&CreateParams::new(test_id.clone()))
            .await
            .unwrap();
        query(&status, "postgres", "CREATE TABLE made_before (a int)").await;
        native.stop_cluster(&test_id).await.unwrap();
        let status = driver(&newer)
            .create_cluster(&CreateParams::new(test_id.clone()))
            .await
            .unwrap();
        assert_eq!(
            query(
                &status,
                "postgres",
                "SELECT count(*) FROM pg_class WHERE relname = 'made_before'"
            )
            .await,
            ["0"]
        );
        assert_eq!(query(&status, "postgres", "SHOW fsync").await, ["off"]);

        // One that doesn't start in time is stopped, not left running.
        let slow = Cluster::new(native.cluster_dir(&test_id));
        let build = Build::read(&install).unwrap();
        native.stop_cluster(&test_id).await.unwrap();
        let err = slow
            .start_within(&install, &build, true, Duration::ZERO)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Timeout(_)), "{err}");
        // Given the time one left running would take to start.
        for _ in 0..40 {
            assert!(slow.server().is_none(), "the server was left running");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Destroyed, it's gone.
        for id in [&id, &test_id] {
            native.destroy_cluster(id).await.unwrap();
            assert_eq!(
                native.cluster_status(id).await.unwrap().status,
                Status::NotFound
            );
            assert!(!native.cluster_dir(id).exists());
        }
    }
}
