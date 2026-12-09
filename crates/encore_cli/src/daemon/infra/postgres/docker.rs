//! A [`Driver`] that runs a local Postgres cluster as a Docker container.
//!
//! This shells out to the `docker` CLI, falling back to `podman` when Docker is
//! not installed — every command here is spelled identically by both.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use encore_docker_build::{Engine, engine};
use serde::Deserialize;
use sha2::Digest as _;
use tokio::process::Command;
use tokio_postgres::NoTls;

use super::{
    ClusterId, ClusterStatus, ConnConfig, CreateParams, DEFAULT_ROOT_DATABASE,
    DEFAULT_SUPERUSER_PASSWORD, DEFAULT_SUPERUSER_USERNAME, Driver, DriverMeta, Error, Result,
    Role, RoleType, Status,
};

/// The Docker image used for managed clusters.
pub const IMAGE: &str = "encoredotdev/postgres:18";

/// Overrides [`IMAGE`], for trying out a build of the image.
const IMAGE_ENV: &str = "ENCORE_POSTGRES_IMAGE";

/// The image clusters run: [`IMAGE`], unless overridden.
fn image() -> &'static str {
    static IMAGE_NAME: OnceLock<String> = OnceLock::new();
    IMAGE_NAME.get_or_init(|| {
        std::env::var(IMAGE_ENV)
            .ok()
            .filter(|image| !image.is_empty())
            .unwrap_or_else(|| IMAGE.to_string())
    })
}

const DEFAULT_DATA_DIR: &str = "/var/lib/postgresql/data";

/// Where an ephemeral cluster's container mounts the volume its data lives on,
/// when that is not memory. Each cluster keeps to a directory of its own there.
const EPHEMERAL_DATA_ROOT: &str = "/encore-pgdata";

/// A plain volume, shared by every ephemeral cluster, used when the container
/// engine's own volumes support reflinks.
const REFLINK_VOLUME: &str = "encore-ephemeral-pgdata";

/// A volume on an XFS filesystem Encore sets up itself, for an engine whose
/// volumes do not support reflinks: an image file in [`XFS_BACKING_VOLUME`],
/// attached to a loop device by [`XFS_HELPER`].
const XFS_VOLUME: &str = "encore-ephemeral-pgdata-xfs";
const XFS_BACKING_VOLUME: &str = "encore-ephemeral-pgdata-backing";

/// The program in the image that creates and attaches the XFS filesystem,
/// printing its device. Run in a privileged container: attaching a loop device
/// is the one step that needs it. An image without it has no XFS volume.
const XFS_HELPER: &str = "encore-xfs-volume";

/// A [`Driver`] backed by a local Docker (or Podman) daemon.
#[derive(Debug, Clone, Default)]
pub struct DockerDriver;

impl DockerDriver {
    /// Creates a new Docker driver.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Driver for DockerDriver {
    async fn create_cluster(&self, params: &CreateParams) -> Result<ClusterStatus> {
        // Ensure the docker image exists, pulling it if necessary.
        if !image_exists().await? {
            tracing::debug!(image = image(), "postgres image does not exist, pulling");
            pull_image().await?;
        }

        let id = &params.cluster_id;
        let cname = &container_name(id);

        let status = self.cluster_status(id).await?;
        match status.status {
            Status::Running => {
                tracing::debug!(container = cname, "cluster already running");
                Ok(status)
            }
            Status::Stopped => {
                tracing::debug!(container = cname, "cluster stopped, restarting");
                let out = docker(&["start", cname]).await?;
                if !out.status.success() {
                    return Err(Error::Docker(format!(
                        "could not start container: {}",
                        combined(&out)
                    )));
                }
                self.wait_for_running(id).await
            }
            Status::NotFound => {
                tracing::debug!(container = cname, "cluster not found, creating");
                self.run_container(params, cname).await?;
                self.wait_for_running(id).await
            }
        }
    }

    async fn cluster_status(&self, id: &ClusterId) -> Result<ClusterStatus> {
        let cname = container_name(id);
        let out = docker(&["container", "inspect", &cname]).await?;
        if out.status.success() {
            return parse_inspect(&out.stdout, &cname);
        }
        let combined = combined(&out).to_lowercase();
        if !combined.contains("no such container") {
            return Err(Error::Docker(format!(
                "container inspect failed: {combined}"
            )));
        }
        Ok(ClusterStatus {
            status: Status::NotFound,
            config: None,
        })
    }

    /// Its volume outlives its container, which may have been removed (by
    /// `docker container prune`, say) without it.
    async fn has_data(&self, id: &ClusterId) -> Result<bool> {
        if self.cluster_status(id).await?.status != Status::NotFound {
            return Ok(true);
        }
        Ok(!id.typ.memfs() && volume_exists(&volume_name(id)).await?)
    }

    async fn can_destroy_cluster(&self, _id: &ClusterId) -> Result<()> {
        if !is_docker_running().await {
            let name = engine().map_or("docker", |e| e.binary());
            return Err(Error::Requirements(format!(
                "cannot delete cluster: {name} is not running"
            )));
        }
        Ok(())
    }

    async fn destroy_cluster(&self, id: &ClusterId) -> Result<()> {
        let cname = container_name(id);
        // An ephemeral cluster on a shared volume leaves its directory behind;
        // find the volume while the container can still say.
        let volume = ephemeral_volume_of(&cname).await;
        // `-v` removes the anonymous volume the image declares, and no named
        // one.
        let out = docker(&["rm", "-f", "-v", &cname]).await?;
        if let (true, Some(volume)) = (out.status.success(), volume) {
            remove_ephemeral_data(volume, &cname).await;
        }
        if !out.status.success() {
            let combined = combined(&out).to_lowercase();
            if !combined.contains("no such container") {
                return Err(Error::Docker(format!(
                    "could not delete cluster: {combined}"
                )));
            }
        }
        // Only a cluster that persists its data has a volume of its own.
        if !id.typ.memfs() {
            remove_volume(&volume_name(id)).await?;
        }
        Ok(())
    }

    async fn stop_cluster(&self, id: &ClusterId) -> Result<()> {
        let out = docker(&["stop", &container_name(id)]).await?;
        if !out.status.success() {
            let combined = combined(&out).to_lowercase();
            if !combined.contains("no such container") {
                return Err(Error::Docker(format!("could not stop cluster: {combined}")));
            }
        }
        Ok(())
    }

    async fn check_requirements(&self) -> Result<()> {
        match docker(&["info"]).await {
            Ok(out) if out.status.success() => Ok(()),
            Ok(_) => {
                let name = engine().map_or("Docker", |e| e.name());
                Err(Error::Requirements(format!(
                    "The {name} daemon is not running. Start it first."
                )))
            }
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(Error::Requirements(NOT_INSTALLED.to_string()))
            }
            Err(e) => Err(e),
        }
    }

    async fn clones_by_reflink(&self, id: &ClusterId) -> bool {
        ephemeral_volume_of(&container_name(id)).await.is_some()
    }

    fn meta(&self) -> DriverMeta {
        DriverMeta {
            cluster_isolation: true,
        }
    }

    fn kind(&self) -> &'static str {
        "docker"
    }
}

impl DockerDriver {
    /// Runs a fresh container for the cluster.
    async fn run_container(&self, params: &CreateParams, cname: &str) -> Result<()> {
        let mut args: Vec<String> = vec![
            "run".into(),
            "-d".into(),
            "-p".into(),
            "5432".into(),
            "--shm-size=1gb".into(),
            "-e".into(),
            format!("POSTGRES_USER={DEFAULT_SUPERUSER_USERNAME}"),
            "-e".into(),
            format!("POSTGRES_PASSWORD={DEFAULT_SUPERUSER_PASSWORD}"),
            "-e".into(),
            format!("POSTGRES_DB={DEFAULT_ROOT_DATABASE}"),
            "-e".into(),
            "AUTO_PG_UPGRADE=1".into(),
            "--name".into(),
            cname.to_string(),
        ];

        if params.memfs {
            // An ephemeral cluster: on a volume that clones databases by
            // reflink where there is one, in memory otherwise.
            match ephemeral_storage().await {
                EphemeralStorage::Reflink { volume } => {
                    tracing::debug!(
                        container = cname,
                        volume,
                        "ephemeral cluster on a reflink volume"
                    );
                    args.push("-e".into());
                    args.push(format!("PGDATA={EPHEMERAL_DATA_ROOT}/{cname}"));
                    args.push("-v".into());
                    args.push(format!("{volume}:{EPHEMERAL_DATA_ROOT}"));
                }
                EphemeralStorage::Memory => {
                    args.push("-e".into());
                    args.push(format!("PGDATA={DEFAULT_DATA_DIR}"));
                    args.push("--mount".into());
                    args.push(format!("type=tmpfs,destination={DEFAULT_DATA_DIR}"));
                }
            }
            args.push(image().into());
            // Disable fsync for ephemeral clusters to speed them up.
            args.push("-c".into());
            args.push("fsync=off".into());
        } else {
            let volume = volume_name(&params.cluster_id);
            create_volume_if_needed(&volume).await?;
            args.push("-e".into());
            args.push(format!("PGDATA={DEFAULT_DATA_DIR}"));
            args.push("-v".into());
            args.push(format!("{volume}:{DEFAULT_DATA_DIR}"));
            args.push(image().into());
        }

        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = docker(&arg_refs).await?;
        if !out.status.success() {
            return Err(Error::Docker(format!(
                "could not start postgres container: {}",
                combined(&out)
            )));
        }
        Ok(())
    }

    /// Waits for the cluster to report a running status with a reachable host.
    async fn wait_for_running(&self, id: &ClusterId) -> Result<ClusterStatus> {
        // Wait for the published port to be assigned.
        let mut status = None;
        for _ in 0..40 {
            let st = self.cluster_status(id).await?;
            if let Some(cfg) = &st.config
                && !cfg.host.is_empty()
            {
                status = Some(st);
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let status = status
            .ok_or_else(|| Error::Timeout("timed out waiting for cluster to start".to_string()))?;

        // Wait for the server to actually accept connections, not merely for the
        // port to be open.
        match status.config.as_ref() {
            Some(conn) => wait_until_ready(conn).await?,
            None => {
                return Err(Error::Timeout(
                    "cluster reported running with no connection config".to_string(),
                ));
            }
        }

        Ok(status)
    }
}

/// The container CLI backing this driver: `docker`, or `podman` when Docker is
/// not installed. Every command this module runs is spelled the same by both.
fn cli() -> Result<Engine> {
    engine().ok_or_else(|| Error::Requirements(NOT_INSTALLED.to_string()))
}

const NOT_INSTALLED: &str = "No container runtime was found: neither the `docker` nor the \
     `podman` command is in PATH. Encore uses one to run local SQL databases; install Docker \
     or Podman, make sure it is running, then try again.";

/// Runs a container CLI command and returns its captured output.
async fn docker(args: &[&str]) -> Result<std::process::Output> {
    let cli = cli()?;
    let out = Command::new(cli.binary())
        .args(args)
        .output()
        .await
        .map_err(|e| {
            // Translate a missing binary into a clear requirements error rather
            // than a bare "No such file or directory", since this is the most
            // common reason a local run can't bring up its databases. This is
            // reachable despite the PATH probe above if the binary disappears
            // mid-session.
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::Requirements(NOT_INSTALLED.to_string())
            } else {
                Error::Io(e)
            }
        })?;
    Ok(out)
}

/// Combines a command's stdout and stderr into a single trimmed string.
fn combined(out: &std::process::Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.is_empty() {
        if !s.is_empty() {
            s.push('\n');
        }
        s.push_str(&err);
    }
    s.trim().to_string()
}

async fn image_exists() -> Result<bool> {
    let out = docker(&["image", "inspect", image()]).await?;
    if out.status.success() {
        return Ok(true);
    }
    let combined = combined(&out).to_lowercase();
    // Docker: "No such image"; Podman: "failed to find image" or "image not known".
    if combined.contains("no such image")
        || combined.contains("failed to find image")
        || combined.contains("image not known")
    {
        return Ok(false);
    }
    Err(Error::Docker(format!("image inspect failed: {combined}")))
}

async fn pull_image() -> Result<()> {
    let out = docker(&["pull", image()]).await?;
    if !out.status.success() {
        return Err(Error::Docker(format!(
            "could not pull image {}: {}",
            image(),
            combined(&out)
        )));
    }
    Ok(())
}

async fn is_docker_running() -> bool {
    matches!(docker(&["info"]).await, Ok(out) if out.status.success())
}

async fn create_volume_if_needed(name: &str) -> Result<()> {
    if docker(&["volume", "inspect", name])
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        return Ok(());
    }
    let out = docker(&["volume", "create", name]).await?;
    if !out.status.success() {
        return Err(Error::Docker(format!(
            "failed to create volume {name}: {}",
            combined(&out)
        )));
    }
    Ok(())
}

async fn volume_exists(name: &str) -> Result<bool> {
    let out = docker(&["volume", "inspect", name]).await?;
    if out.status.success() {
        return Ok(true);
    }
    let combined = combined(&out);
    if is_no_such_volume(&combined) {
        return Ok(false);
    }
    Err(Error::Docker(format!("volume inspect failed: {combined}")))
}

/// Removes the volume, if it exists. Not forced: Podman's `-f` removes the
/// containers using the volume too.
async fn remove_volume(name: &str) -> Result<()> {
    let out = docker(&["volume", "rm", name]).await?;
    if out.status.success() {
        return Ok(());
    }
    let combined = combined(&out);
    if is_no_such_volume(&combined) {
        return Ok(());
    }
    Err(Error::Docker(format!(
        "could not delete volume {name}: {combined}"
    )))
}

/// Whether a failed command's output says the volume does not exist.
fn is_no_such_volume(output: &str) -> bool {
    output.to_lowercase().contains("no such volume")
}

/// Where an ephemeral cluster keeps its data.
enum EphemeralStorage {
    /// On a volume whose filesystem has reflinks, in a directory of the
    /// cluster's own: a database is cloned by sharing its blocks.
    Reflink { volume: &'static str },
    /// In memory (tmpfs): a database is cloned by copying it.
    Memory,
}

/// Picks the storage for a new ephemeral cluster: the engine's own volumes if
/// they support reflinks, else an XFS volume set up through the image's helper,
/// else memory.
///
/// Decided per cluster rather than once, because the XFS volume's loop device
/// does not survive a restart of the engine's VM and is re-attached here. That
/// neither is available is remembered: it does not change while the daemon runs.
async fn ephemeral_storage() -> EphemeralStorage {
    static UNAVAILABLE: AtomicBool = AtomicBool::new(false);
    if UNAVAILABLE.load(Ordering::Relaxed) {
        return EphemeralStorage::Memory;
    }
    if create_volume_if_needed(REFLINK_VOLUME).await.is_ok()
        && volume_reflinks(REFLINK_VOLUME).await
    {
        return EphemeralStorage::Reflink {
            volume: REFLINK_VOLUME,
        };
    }
    if ensure_xfs_volume().await {
        return EphemeralStorage::Reflink { volume: XFS_VOLUME };
    }
    tracing::debug!("no reflink storage for ephemeral clusters; keeping them in memory");
    UNAVAILABLE.store(true, Ordering::Relaxed);
    EphemeralStorage::Memory
}

/// Whether files on `volume` can be cloned by reflink, tried with a scratch file.
async fn volume_reflinks(volume: &str) -> bool {
    const PROBE: &str = "cd /probe && echo x > .reflink-a \
        && cp --reflink=always .reflink-a .reflink-b; status=$?; \
        rm -f .reflink-a .reflink-b; exit $status";
    let mount = format!("{volume}:/probe");
    let args = [
        "run",
        "--rm",
        "-v",
        &mount,
        "--entrypoint",
        "sh",
        image(),
        "-c",
        PROBE,
    ];
    matches!(docker(&args).await, Ok(out) if out.status.success())
}

/// Makes sure [`XFS_VOLUME`] exists on an attached XFS filesystem, by running
/// the image's helper. `false` if the image has none or the engine does not
/// let it attach a loop device (a rootless one does not).
async fn ensure_xfs_volume() -> bool {
    if create_volume_if_needed(XFS_BACKING_VOLUME).await.is_err() {
        return false;
    }
    let mount = format!("{XFS_BACKING_VOLUME}:/backing");
    let args = [
        "run",
        "--rm",
        "--privileged",
        "-v",
        &mount,
        "--entrypoint",
        XFS_HELPER,
        image(),
    ];
    let device = match docker(&args).await {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .last()
            .unwrap_or_default()
            .trim()
            .to_string(),
        Ok(out) => {
            tracing::debug!(output = %combined(&out), "the XFS volume helper is not available");
            return false;
        }
        Err(_) => return false,
    };
    if !device.starts_with("/dev/") {
        return false;
    }

    // The volume names the device, whose number can differ after a restart of
    // the engine's VM: keep it only if it still names this one.
    let inspect = [
        "volume",
        "inspect",
        "-f",
        "{{index .Options \"device\"}}",
        XFS_VOLUME,
    ];
    if let Ok(out) = docker(&inspect).await
        && out.status.success()
    {
        if String::from_utf8_lossy(&out.stdout).trim() == device {
            return true;
        }
        let _ = docker(&["volume", "rm", XFS_VOLUME]).await;
    }
    let device_opt = format!("device={device}");
    let create = [
        "volume",
        "create",
        "--driver",
        "local",
        "--opt",
        "type=xfs",
        "--opt",
        &device_opt,
        XFS_VOLUME,
    ];
    match docker(&create).await {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            tracing::warn!(output = %combined(&out), "could not create the XFS volume");
            false
        }
        Err(_) => false,
    }
}

/// The shared reflink volume the container `cname` keeps its data on, if it is
/// an ephemeral cluster on one.
async fn ephemeral_volume_of(cname: &str) -> Option<&'static str> {
    let args = [
        "container",
        "inspect",
        "-f",
        "{{range .Mounts}}{{.Name}} {{end}}",
        cname,
    ];
    let out = docker(&args)
        .await
        .ok()
        .filter(|out| out.status.success())?;
    let mounts = String::from_utf8_lossy(&out.stdout);
    [REFLINK_VOLUME, XFS_VOLUME]
        .into_iter()
        .find(|volume| mounts.split_whitespace().any(|name| name == *volume))
}

/// Removes a destroyed ephemeral cluster's directory from the shared volume
/// (best effort), so finished clusters do not accumulate on it.
async fn remove_ephemeral_data(volume: &str, cname: &str) {
    let mount = format!("{volume}:{EPHEMERAL_DATA_ROOT}");
    let dir = format!("{EPHEMERAL_DATA_ROOT}/{cname}");
    let args = [
        "run",
        "--rm",
        "-v",
        &mount,
        "--entrypoint",
        "rm",
        image(),
        "-rf",
        &dir,
    ];
    match docker(&args).await {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            tracing::warn!(volume, output = %combined(&out), "could not remove ephemeral cluster data")
        }
        Err(e) => tracing::warn!(volume, error = %e, "could not remove ephemeral cluster data"),
    }
}

/// Waits until the cluster completes a real PostgreSQL handshake, or times out.
///
/// A TCP connect is not a sufficient readiness signal. Podman publishes the port
/// from inside its VM, so the forward accepts connections before the server
/// behind it is listening — the socket opens, then the first real connection is
/// closed mid-handshake. Completing an actual handshake is the only reliable
/// signal, and it is strictly stronger on Docker too, where a container can also
/// have its port mapped a moment before Postgres finishes starting.
async fn wait_until_ready(conn: &ConnConfig) -> Result<()> {
    if conn.host.is_empty() {
        return Err(Error::Timeout("cluster has no host address".to_string()));
    }

    let mut config = tokio_postgres::Config::new();
    config
        .user(&conn.superuser.username)
        .password(&conn.superuser.password)
        .dbname(&conn.root_database);
    super::apply_host(&mut config, &conn.host)
        .map_err(|e| Error::Docker(format!("invalid cluster host: {}", e.0)))?;

    let mut last_err = None;
    for _ in 0..120 {
        match tokio::time::timeout(Duration::from_secs(2), config.connect(NoTls)).await {
            Ok(Ok((client, connection))) => {
                // The handshake is the signal; drop the probe connection. Its
                // task ends as soon as the client goes out of scope.
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                drop(client);
                return Ok(());
            }
            Ok(Err(e)) => last_err = Some(e.to_string()),
            Err(_) => last_err = Some("connection attempt timed out".to_string()),
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    Err(Error::Timeout(format!(
        "database at {} did not become ready in time{}",
        conn.host,
        last_err.map(|e| format!(": {e}")).unwrap_or_default()
    )))
}

/// How much of the app's and the namespace's names a cluster's name keeps.
/// A volume is a directory named after it, and a file name is at most 255
/// bytes.
const NAME_PART_MAX: usize = 40;

/// The container of the cluster `id`: readable parts of its app, namespace
/// and type, which Docker's naming rules make lossy (`feature one` and
/// `feature-one` read the same, as do namespace `api` of `shop` and the app
/// `shop-api`, and long names are cut short), then a hash of the whole
/// identity and of where Encore keeps its data, which tells them apart, and
/// the clusters of daemons of two Encore homes (`ENCORE_HOME`) too.
pub fn container_name(id: &ClusterId) -> String {
    container_name_in(id, encore_lib::paths::data_dir().as_deref())
}

fn container_name_in(id: &ClusterId, data_dir: Option<&std::path::Path>) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .take(NAME_PART_MAX)
            .map(|c| match c {
                'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '.' | '-' => c,
                _ => '-',
            })
            .collect()
    };
    let mut name = format!("encore-postgres-{}", clean(&id.name));
    if !id.is_default_namespace() {
        name.push('-');
        name.push_str(&clean(&id.namespace));
    }
    if id.typ != super::ClusterType::Run {
        name.push('-');
        name.push_str(id.typ.as_str());
    }
    let mut hasher = sha2::Sha256::new();
    for part in [id.name.as_str(), id.namespace.as_str(), id.typ.as_str()] {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    if let Some(dir) = data_dir {
        hasher.update(dir.as_os_str().as_encoded_bytes());
    }
    name.push('-');
    name.push_str(&hex::encode(&hasher.finalize()[..4]));
    name
}

/// The volume a cluster that persists its data keeps it on.
fn volume_name(id: &ClusterId) -> String {
    format!("{}-data", container_name(id))
}

/// Parses `docker container inspect` JSON output for the given container.
fn parse_inspect(stdout: &[u8], cname: &str) -> Result<ClusterStatus> {
    let containers: Vec<InspectContainer> = serde_json::from_slice(stdout)?;
    for c in containers {
        // Docker prefixes the name with '/', Podman does not.
        if c.name != format!("/{cname}") && c.name != *cname {
            continue;
        }

        let mut config = ConnConfig {
            host: String::new(),
            superuser: Role {
                typ: RoleType::Superuser,
                username: DEFAULT_SUPERUSER_USERNAME.to_string(),
                password: DEFAULT_SUPERUSER_PASSWORD.to_string(),
            },
            root_database: DEFAULT_ROOT_DATABASE.to_string(),
            tls: false,
        };

        let status = if c.state.running {
            Status::Running
        } else {
            Status::Stopped
        };

        // Resolve the published host:port for container port 5432.
        if let Some(Some(ports)) = c.network_settings.ports.get("5432/tcp")
            && let Some(p) = ports.first()
        {
            let mut host_ip = p.host_ip.clone();
            // Podman can leave HostIp empty or 0.0.0.0.
            if host_ip.is_empty() || host_ip == "0.0.0.0" {
                host_ip = "127.0.0.1".to_string();
            }
            config.host = format!("{host_ip}:{}", p.host_port);
        }

        // Read the postgres config from the container's environment.
        for env in &c.config.env {
            if let Some((name, value)) = env.split_once('=') {
                match name {
                    "POSTGRES_USER" => config.superuser.username = value.to_string(),
                    "POSTGRES_PASSWORD" => config.superuser.password = value.to_string(),
                    "POSTGRES_DB" => config.root_database = value.to_string(),
                    _ => {}
                }
            }
        }

        return Ok(ClusterStatus {
            status,
            config: Some(config),
        });
    }

    Ok(ClusterStatus {
        status: Status::NotFound,
        config: None,
    })
}

#[derive(Deserialize)]
struct InspectContainer {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "State")]
    state: InspectState,
    #[serde(rename = "Config")]
    config: InspectConfig,
    #[serde(rename = "NetworkSettings")]
    network_settings: InspectNetwork,
}

#[derive(Deserialize)]
struct InspectState {
    #[serde(rename = "Running")]
    running: bool,
}

#[derive(Deserialize)]
struct InspectConfig {
    #[serde(rename = "Env", default)]
    env: Vec<String>,
}

#[derive(Deserialize)]
struct InspectNetwork {
    #[serde(rename = "Ports", default)]
    ports: HashMap<String, Option<Vec<InspectPort>>>,
}

#[derive(Deserialize)]
struct InspectPort {
    #[serde(rename = "HostIp", default)]
    host_ip: String,
    #[serde(rename = "HostPort", default)]
    host_port: String,
}

#[cfg(test)]
mod tests {
    use super::{
        DockerDriver, IMAGE, container_name, container_name_in, create_volume_if_needed, docker,
        image, image_exists, is_no_such_volume, parse_inspect, volume_exists, volume_name,
    };
    use crate::daemon::infra::postgres::{ClusterId, ClusterType, CreateParams, Driver, Status};
    use std::time::Duration;
    use tokio::net::TcpStream;

    #[test]
    fn a_container_is_named_after_its_app_namespace_and_type() {
        let name = |id: &ClusterId| container_name_in(id, None);
        let run = ClusterId::new("my app", ClusterType::Run);
        assert!(name(&run).starts_with("encore-postgres-my-app-"));
        let test = ClusterId::with_namespace("shop", "feature", ClusterType::Test);
        assert!(name(&test).starts_with("encore-postgres-shop-feature-test-"));
        assert_eq!(
            volume_name(&test),
            format!("{}-data", container_name(&test))
        );
    }

    #[test]
    fn identities_that_read_alike_have_containers_of_their_own() {
        let run = |app: &str, ns: &str| ClusterId::with_namespace(app, ns, ClusterType::Run);
        let pairs = [
            (run("shop", "feature one"), run("shop", "feature-one")),
            (run("shop", "Feature"), run("shop", "feature")),
            (run("shop", "api"), run("shop-api", "default")),
            (run("shop", "日本"), run("shop", "中文")),
            // An app's test cluster, its namespace `test`, and the app
            // `shop-test`.
            (
                ClusterId::new("shop", ClusterType::Test),
                run("shop", "test"),
            ),
            (
                ClusterId::new("shop", ClusterType::Test),
                run("shop-test", "default"),
            ),
        ];
        for (a, b) in pairs {
            assert_ne!(container_name_in(&a, None), container_name_in(&b, None));
        }
    }

    /// However long an app's and a namespace's names, a volume's name is
    /// one a file can have, and names that differ only past the cut differ.
    #[test]
    fn long_names_are_cut_short() {
        let long = "n".repeat(250);
        let id = ClusterId::with_namespace(&long, &long, ClusterType::Shadow);
        let volume = volume_name(&id);
        assert!(volume.len() <= 128, "{} bytes: {volume}", volume.len());
        let other = ClusterId::with_namespace(&long, format!("{long}x"), ClusterType::Shadow);
        assert_ne!(container_name(&id), container_name(&other));
    }

    /// Two Encore homes keep their clusters apart.
    #[test]
    fn each_encore_home_has_containers_of_its_own() {
        let id = ClusterId::new("shop", ClusterType::Run);
        let home = |dir: &str| container_name_in(&id, Some(std::path::Path::new(dir)));
        assert_eq!(home("/a/data"), home("/a/data"));
        assert_ne!(home("/a/data"), home("/b/data"));
    }

    #[test]
    fn a_container_name_is_one_docker_takes() {
        let id = ClusterId::with_namespace("my app", "fix/ünïcode", ClusterType::Run);
        let name = container_name(&id);
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
        );
    }

    #[test]
    fn a_missing_volume_is_told_from_other_failures() {
        for output in [
            // Docker's `volume rm`, then Podman's, and Podman's inspect.
            "Error response from daemon: get shop-data: no such volume",
            "Error: no volume with name \"shop-data\" found: no such volume",
            "[]\nError: no such volume \"shop-data\"",
        ] {
            assert!(is_no_such_volume(output), "{output}");
        }
        assert!(!is_no_such_volume(
            "Error response from daemon: remove shop-data: volume is in use - [f895b35c287e]"
        ));
    }

    /// A container that never starts Postgres, holding the cluster's volume
    /// as a real one does: what destroying removes is what is tested.
    async fn create_stub(id: &ClusterId) {
        let (cname, volume) = (container_name(id), volume_name(id));
        create_volume_if_needed(&volume).await.unwrap();
        let mount = format!("{volume}:/var/lib/postgresql/data");
        let out = docker(&["create", "--name", &cname, "-v", &mount, image()])
            .await
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// Whether the engine runs and has the image: pulling it is not these
    /// tests' to do.
    async fn available() -> bool {
        DockerDriver::new().check_requirements().await.is_ok()
            && matches!(image_exists().await, Ok(true))
    }

    #[tokio::test]
    async fn destroying_a_cluster_removes_its_volumes() {
        if !available().await {
            eprintln!("skipping: docker, or the postgres image, is not available");
            return;
        }
        let driver = DockerDriver::new();
        let app = format!("encore-volume-it-{}", std::process::id());
        let id = ClusterId::with_namespace(&app, "feature", ClusterType::Run);
        let volume = volume_name(&id);

        create_stub(&id).await;
        let mounts = docker(&[
            "container",
            "inspect",
            "-f",
            "{{range .Mounts}}{{.Name}} {{end}}",
            &container_name(&id),
        ])
        .await
        .unwrap();
        let mounts = String::from_utf8(mounts.stdout).unwrap();
        assert!(mounts.contains(&volume), "{mounts}");

        // The named one, and the anonymous one the image declares.
        driver.destroy_cluster(&id).await.unwrap();
        for mount in mounts.split_whitespace() {
            assert!(!volume_exists(mount).await.unwrap(), "{mount} is left");
        }
        assert!(!driver.has_data(&id).await.unwrap());

        // A volume whose container is gone is data too, and is removed.
        create_volume_if_needed(&volume).await.unwrap();
        assert!(driver.has_data(&id).await.unwrap());
        driver.destroy_cluster(&id).await.unwrap();
        assert!(!driver.has_data(&id).await.unwrap());

        // Nothing left, it is destroyed all the same.
        driver.destroy_cluster(&id).await.unwrap();
    }

    #[test]
    fn parse_inspect_extracts_host_and_env() {
        let json = br#"[
            {
                "Name": "/encore-postgres-myapp-test",
                "State": {"Running": true},
                "Config": {"Env": [
                    "POSTGRES_USER=admin",
                    "POSTGRES_PASSWORD=secret",
                    "POSTGRES_DB=appdb",
                    "PGDATA=/var/lib/postgresql/data"
                ]},
                "NetworkSettings": {"Ports": {"5432/tcp": [
                    {"HostIp": "0.0.0.0", "HostPort": "55123"}
                ]}}
            }
        ]"#;

        let status = parse_inspect(json, "encore-postgres-myapp-test").unwrap();
        assert_eq!(status.status, Status::Running);
        let cfg = status.config.expect("config");
        // 0.0.0.0 is rewritten to 127.0.0.1 so clients can connect.
        assert_eq!(cfg.host, "127.0.0.1:55123");
        assert_eq!(cfg.superuser.username, "admin");
        assert_eq!(cfg.superuser.password, "secret");
        assert_eq!(cfg.root_database, "appdb");
    }

    #[test]
    fn parse_inspect_reports_stopped_without_ports() {
        let json = br#"[
            {
                "Name": "encore-postgres-myapp",
                "State": {"Running": false},
                "Config": {"Env": []},
                "NetworkSettings": {"Ports": {}}
            }
        ]"#;

        let status = parse_inspect(json, "encore-postgres-myapp").unwrap();
        assert_eq!(status.status, Status::Stopped);
        assert_eq!(status.config.unwrap().host, "");
    }

    /// Exercises the real Docker lifecycle. Skipped (not failed) when Docker is
    /// not available, so `cargo test` passes in environments without Docker.
    #[tokio::test]
    async fn full_lifecycle() {
        let driver = DockerDriver::new();
        assert!(driver.meta().cluster_isolation);
        assert_eq!(IMAGE, "encoredotdev/postgres:18");

        if driver.check_requirements().await.is_err() {
            eprintln!("skipping docker full_lifecycle: docker is not available");
            return;
        }

        // Use a Test cluster (memfs, no persistent volume) with a unique-ish
        // name so we don't collide with a developer's real clusters.
        let id = ClusterId::new("encore-daemon-it", ClusterType::Test);

        // Ensure a clean slate, even if a previous run left something behind.
        let _ = driver.destroy_cluster(&id).await;
        let pre = driver.cluster_status(&id).await.unwrap();
        assert_eq!(pre.status, Status::NotFound);

        // Create and start the cluster.
        let status = driver
            .create_cluster(&CreateParams::new(id.clone()))
            .await
            .expect("create cluster");
        assert_eq!(status.status, Status::Running);
        let cfg = status.config.clone().expect("running config");
        assert!(!cfg.host.is_empty(), "expected a published host:port");

        // The published port should be reachable.
        let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(&cfg.host))
            .await
            .expect("connect did not time out")
            .expect("tcp connect to postgres");
        drop(stream);

        // Status should report Running and the same connection details.
        let again = driver.cluster_status(&id).await.unwrap();
        assert_eq!(again.status, Status::Running);
        assert_eq!(again.config.unwrap().host, cfg.host);

        // create_cluster should be idempotent for an already-running cluster.
        let recreated = driver
            .create_cluster(&CreateParams::new(id.clone()))
            .await
            .expect("recreate cluster");
        assert_eq!(recreated.status, Status::Running);

        // We should be allowed to destroy it, and afterwards it's gone.
        driver.can_destroy_cluster(&id).await.unwrap();
        driver.destroy_cluster(&id).await.expect("destroy cluster");
        let post = driver.cluster_status(&id).await.unwrap();
        assert_eq!(post.status, Status::NotFound);
    }
}
