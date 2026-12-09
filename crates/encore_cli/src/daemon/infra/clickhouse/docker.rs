//! A [`Driver`] that runs a server as a container of Encore's ClickHouse
//! image, `encoredotdev/clickhouse`: the default on Windows, which ClickHouse
//! publishes no binary for, and an option anywhere (`clickhouse.driver =
//! "docker"`). The image is the official `clickhouse/clickhouse-server` of the
//! same release with Encore's build of ClickHouse in it (encoredev/clickhouse's
//! `encore/docker`), so its entrypoint, configuration and ports are the
//! official image's.
//!
//! The container is named after the app and namespace, publishes its HTTP and
//! native ports on 127.0.0.1 at ports Docker picks, and keeps its data in the
//! server's directory (`docker/`, bind-mounted). The image's entrypoint makes
//! the `default` user's password the server's and lets it manage users and
//! roles; `encore.xml` in its `config.d` caps its memory and drops the system
//! logs but `query_log`, as the native driver's config does. A container
//! outlives the daemon, and is used again by the next one, unless it runs
//! another image than [`IMAGE`]: then it is stopped, as `stop` stops one, and
//! replaced over the same data.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use sha2::Digest as _;

use super::{
    Driver, Error, Result, Roots, Server, Started, password, remove_dir, wait_until_ready,
};
use crate::daemon::infra::postgres::{ClusterId, ClusterType};

/// The image servers run: the build of ClickHouse the `clickhouse` component
/// pins, by its version.
pub const IMAGE: &str = "encoredotdev/clickhouse:26.10.6.1-b0062278383b";

const START_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a connection to a running container's port may take to be
/// accepted: on loopback, a refusal comes at once.
const ALIVE_TIMEOUT: Duration = Duration::from_millis(250);

/// The directory, in a server's, the container keeps its data in.
const DATA_DIR: &str = "docker";

/// The system logs the image's config keeps, which a local server doesn't.
const SYSTEM_LOGS: &[&str] = &[
    "asynchronous_insert_log",
    "asynchronous_metric_log",
    "backup_log",
    "blob_storage_log",
    "crash_log",
    "error_log",
    "latency_log",
    "metric_log",
    "opentelemetry_span_log",
    "part_log",
    "processors_profile_log",
    "query_metric_log",
    "query_thread_log",
    "query_views_log",
    "s3queue_log",
    "session_log",
    "text_log",
    "trace_log",
    "zookeeper_log",
];

/// See the module docs.
#[derive(Debug, Clone)]
pub struct DockerDriver {
    roots: Roots,
}

impl DockerDriver {
    pub fn new() -> Self {
        Self {
            roots: Roots::standard(),
        }
    }

    /// The container of the server of `id`: readable parts of its app and
    /// namespace, which Docker's naming rules make lossy (`feature one` and
    /// `feature-one` read the same), then a hash of the whole identity and of
    /// the directory it mounts, which tells them apart, and the servers of
    /// daemons of two Encore homes (`ENCORE_HOME`) too: each mounts its own
    /// data, with its own password.
    pub fn container(&self, id: &ClusterId) -> String {
        let clean = |s: &str| -> String {
            s.chars()
                .map(|c| match c {
                    'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '.' | '-' => c,
                    _ => '-',
                })
                .collect()
        };
        let mut name = format!("encore-clickhouse-{}", clean(&id.name));
        if !id.is_default_namespace() {
            name.push('-');
            name.push_str(&clean(&id.namespace));
        }
        if id.typ != ClusterType::Run {
            name.push('-');
            name.push_str(id.typ.as_str());
        }
        let mut hasher = sha2::Sha256::new();
        for part in [id.name.as_str(), id.namespace.as_str(), id.typ.as_str()] {
            hasher.update(part.as_bytes());
            hasher.update(b"\0");
        }
        hasher.update(self.dir(id).as_os_str().as_encoded_bytes());
        name.push('-');
        name.push_str(&hex::encode(&hasher.finalize()[..4]));
        name
    }
}

impl Default for DockerDriver {
    fn default() -> Self {
        Self::new()
    }
}

/// The `config.d` file of a container.
pub(crate) fn config_xml() -> String {
    let removed: String = SYSTEM_LOGS
        .iter()
        .map(|log| format!("    <{log} remove=\"1\"/>\n"))
        .collect();
    format!(
        r#"<clickhouse>
    <max_server_memory_usage_to_ram_ratio>0.25</max_server_memory_usage_to_ram_ratio>
    <mark_cache_size>268435456</mark_cache_size>
    <query_log replace="1">
        <database>system</database>
        <table>query_log</table>
        <partition_by>event_date</partition_by>
        <ttl>event_date + INTERVAL 1 DAY DELETE</ttl>
        <flush_interval_milliseconds>1000</flush_interval_milliseconds>
    </query_log>
{removed}</clickhouse>
"#
    )
}

/// What `docker inspect` is asked of an existing container: whether it runs,
/// and its image.
const INSPECT: &str = "{{.State.Running}} {{.Config.Image}}";

/// The container a server's name is already taken by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Existing {
    /// None.
    None,
    /// One of [`IMAGE`], running.
    Running,
    /// One of [`IMAGE`], stopped.
    Stopped,
    /// One of another image, as of an earlier Encore: stopped and replaced,
    /// its data being in the server's directory rather than the container.
    Outdated,
}

/// The container `inspected` ([`INSPECT`]'s output) says exists.
fn existing(inspected: &str) -> Existing {
    let (running, image) = inspected.split_once(' ').unwrap_or((inspected, ""));
    match (running, image == IMAGE) {
        (_, false) => Existing::Outdated,
        ("true", true) => Existing::Running,
        (_, true) => Existing::Stopped,
    }
}

async fn docker(args: &[&str]) -> Result<String> {
    let out = tokio::process::Command::new("docker")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => Error::Requirements(
                "ClickHouse is configured to use Docker, but Docker is not installed. Install \
                 Docker, or run ClickHouse natively with `encore settings set --user \
                 clickhouse.driver native`"
                    .to_string(),
            ),
            _ => Error::Io(err),
        })?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(Error::Docker(format!(
            "docker {}: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// The host port container port `port` is published at.
async fn published(container: &str, port: u16) -> Result<u16> {
    let out = docker(&["port", container, &format!("{port}/tcp")]).await?;
    out.lines()
        .filter_map(|line| line.rsplit(':').next()?.trim().parse().ok())
        .next()
        .ok_or_else(|| {
            Error::Docker(format!(
                "container {container} does not publish port {port}"
            ))
        })
}

#[async_trait]
impl Driver for DockerDriver {
    async fn start(&self, id: &ClusterId) -> Result<Started> {
        let dir = self.dir(id);
        let data = dir.join(DATA_DIR);
        std::fs::create_dir_all(&data)?;
        let password = password(&dir)?;
        let config = dir.join("docker-config.xml");
        std::fs::write(&config, config_xml())?;
        let container = self.container(id);

        let state = match docker(&["inspect", "-f", INSPECT, &container]).await {
            Ok(inspected) => existing(&inspected),
            Err(Error::Requirements(why)) => return Err(Error::Requirements(why)),
            Err(_) => Existing::None,
        };
        if state == Existing::Outdated {
            // Stopped as `stop` stops it, letting the server finish what it
            // is writing (Docker's SIGTERM, then its grace period), before it
            // is removed: the replacement opens the same data.
            docker(&["stop", &container]).await?;
            docker(&["rm", &container]).await?;
        }
        match state {
            Existing::Running => {}
            Existing::Stopped => {
                docker(&["start", &container]).await?;
            }
            Existing::None | Existing::Outdated => {
                docker(&[
                    "run",
                    "-d",
                    "--name",
                    &container,
                    "--ulimit",
                    "nofile=262144:262144",
                    "-p",
                    "127.0.0.1::8123",
                    "-p",
                    "127.0.0.1::9000",
                    "-e",
                    &format!("CLICKHOUSE_PASSWORD={password}"),
                    "-e",
                    "CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1",
                    "-v",
                    &format!("{}:/var/lib/clickhouse", data.display()),
                    "-v",
                    &format!(
                        "{}:/etc/clickhouse-server/config.d/encore.xml:ro",
                        config.display()
                    ),
                    IMAGE,
                ])
                .await?;
            }
        }
        let server = Server {
            http_port: published(&container, 8123).await?,
            tcp_port: published(&container, 9000).await?,
            password,
            driver: self.kind(),
            clones: false,
        };
        wait_until_ready(&server.url(), START_TIMEOUT, || None).await?;
        Ok(Started {
            server,
            child: None,
            pid: None,
            dir: None,
        })
    }

    async fn stop(&self, id: &ClusterId, _started: Started) -> Result<()> {
        docker(&["stop", &self.container(id)]).await.map(|_| ())
    }

    fn alive(&self, started: &mut Started) -> bool {
        // Docker publishes the port while the container runs, and stops once
        // it is stopped, by `docker stop` or Docker restarting: then the next
        // `ensure` starts it again.
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], started.server.http_port));
        std::net::TcpStream::connect_timeout(&addr, ALIVE_TIMEOUT).is_ok()
    }

    async fn destroy(&self, id: &ClusterId) -> Result<()> {
        let container = self.container(id);
        if docker(&["inspect", "-f", "{{.Id}}", &container])
            .await
            .is_ok()
        {
            docker(&["rm", "-f", &container]).await?;
        }
        remove_dir(&self.dir(id))
    }

    fn dir(&self, id: &ClusterId) -> PathBuf {
        self.roots.dir(id)
    }

    /// The container's data is in `docker/`, which it mounts.
    fn has_data(&self, id: &ClusterId) -> bool {
        self.dir(id).join(DATA_DIR).is_dir()
    }

    fn describe(&self, id: &ClusterId) -> String {
        format!("container {} ({IMAGE})", self.container(id))
    }

    fn version(&self) -> Option<String> {
        IMAGE.rsplit(':').next().map(str::to_string)
    }

    fn kind(&self) -> &'static str {
        "docker"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A namespace forks the server when it has data, which a container
    /// keeps in `docker/`, not where a native server does.
    #[test]
    fn a_server_has_data_once_its_container_has_kept_some() {
        let tmp = tempfile::tempdir().unwrap();
        let driver = DockerDriver {
            roots: Roots {
                run: tmp.path().join("run"),
                ephemeral: tmp.path().join("ephemeral"),
            },
        };
        let id = ClusterId::new("shop", ClusterType::Run);
        assert!(!driver.has_data(&id));
        std::fs::create_dir_all(driver.dir(&id).join(DATA_DIR)).unwrap();
        assert!(driver.has_data(&id));
    }

    /// A container that stopped no longer publishes its port.
    #[test]
    fn a_server_is_alive_while_its_port_is_published() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut started = Started {
            server: Server {
                http_port: listener.local_addr().unwrap().port(),
                tcp_port: 0,
                password: String::new(),
                driver: "docker",
                clones: false,
            },
            child: None,
            pid: None,
            dir: None,
        };
        let driver = DockerDriver::new();
        assert!(driver.alive(&mut started));
        drop(listener);
        assert!(!driver.alive(&mut started));
    }

    /// Two Encore homes keep their servers apart: each mounts its own data
    /// directory, with its own password.
    #[test]
    fn each_encore_home_has_containers_of_its_own() {
        let in_home = |home: &str| DockerDriver {
            roots: Roots {
                run: std::path::Path::new(home).join("run"),
                ephemeral: std::path::Path::new(home).join("cache"),
            },
        };
        let id = ClusterId::new("shop", ClusterType::Run);
        assert_eq!(in_home("/a").container(&id), in_home("/a").container(&id));
        assert_ne!(in_home("/a").container(&id), in_home("/b").container(&id));
    }

    #[test]
    fn a_container_is_named_after_its_app_and_namespace() {
        let run = ClusterId::new("my app", ClusterType::Run);
        let driver = DockerDriver::new();
        assert!(
            driver
                .container(&run)
                .starts_with("encore-clickhouse-my-app-")
        );
        let test = ClusterId::with_namespace("shop", "feature", ClusterType::Test);
        assert!(
            driver
                .container(&test)
                .starts_with("encore-clickhouse-shop-feature-test-")
        );
    }

    #[test]
    fn identities_that_read_alike_have_containers_of_their_own() {
        let pairs = [
            (
                ClusterId::with_namespace("shop", "feature one", ClusterType::Run),
                ClusterId::with_namespace("shop", "feature-one", ClusterType::Run),
            ),
            (
                ClusterId::with_namespace("a-b", "c", ClusterType::Run),
                ClusterId::with_namespace("a", "b-c", ClusterType::Run),
            ),
        ];
        for (a, b) in pairs {
            let driver = DockerDriver::new();
            assert_ne!(driver.container(&a), driver.container(&b));
        }
    }

    /// A container of the image an earlier Encore ran, such as the official
    /// one, is replaced rather than used again.
    #[test]
    fn a_container_of_another_image_is_replaced() {
        assert_eq!(existing(&format!("true {IMAGE}")), Existing::Running);
        assert_eq!(existing(&format!("false {IMAGE}")), Existing::Stopped);
        assert_eq!(
            existing("true clickhouse/clickhouse-server:26.8"),
            Existing::Outdated
        );
        assert_eq!(
            existing("false clickhouse/clickhouse-server:26.8"),
            Existing::Outdated
        );
        assert_eq!(existing("true"), Existing::Outdated);
    }

    #[test]
    fn the_container_keeps_only_the_query_log() {
        let config = config_xml();
        assert!(config.contains("<trace_log remove=\"1\"/>"));
        assert!(config.contains("INTERVAL 1 DAY"));
    }
}
