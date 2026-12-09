//! A [`Driver`] that runs a server as `clickhouse server`, the single
//! ClickHouse binary, as a child of the daemon.
//!
//! The binary is the one `ENCORE_CLICKHOUSE_BIN` names, else the
//! `clickhouse` component (installed when first needed), else `clickhouse`
//! on the `PATH` ([`binary`]).
//!
//! Each start writes the server's `config.xml` and `users.xml` again, with
//! ports free at the time: it listens on 127.0.0.1 only, keeps its users and
//! roles made with SQL in its data directory (`local_directory`), caps its
//! memory at a quarter of the machine's, and keeps no system log but
//! `query_log`, for a day. ClickHouse's watchdog is off, so the daemon's
//! child is the server itself.
//!
//! The server doesn't outlive the daemon on purpose, but one the daemon
//! didn't stop (it was killed) is found by its `server.pid` when the server
//! is next started: used if it answers, stopped otherwise.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use super::{
    BIN_ENV, Driver, Error, Result, Roots, Server, Started, free_ports, password, remove_dir, tail,
    wait_until_ready,
};
use crate::daemon::infra::postgres::ClusterId;

/// How long a server may take to answer once started.
const START_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a server may take to stop once asked to, before it is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// What to say to choose Docker instead.
const USE_DOCKER: &str =
    "or run ClickHouse in Docker: `encore settings set --user clickhouse.driver docker`";

/// See the module docs.
#[derive(Debug, Clone)]
pub struct NativeDriver {
    roots: Roots,
    /// The binary to run, when given rather than looked for.
    binary: Option<PathBuf>,
}

impl NativeDriver {
    pub fn new() -> Self {
        Self {
            roots: Roots::standard(),
            binary: None,
        }
    }

    /// A driver running the binary at `binary`, keeping servers under
    /// `roots`.
    pub fn with(binary: PathBuf, roots: Roots) -> Self {
        Self {
            roots,
            binary: Some(binary),
        }
    }

    async fn binary(&self) -> Result<PathBuf> {
        match &self.binary {
            Some(binary) => Ok(binary.clone()),
            None => binary().await,
        }
    }
}

impl Default for NativeDriver {
    fn default() -> Self {
        Self::new()
    }
}

/// The ClickHouse binary: `ENCORE_CLICKHOUSE_BIN`'s, else the `clickhouse`
/// component's, installed if it isn't, else `clickhouse` on the `PATH`.
pub async fn binary() -> Result<PathBuf> {
    if let Some(bin) = env_binary()? {
        return Ok(bin);
    }
    if let Some(bin) = component_binary() {
        return Ok(bin);
    }
    let manifest = encore_lib::components::Manifest::current();
    let host = encore_lib::components::Platform::host();
    let installed = match manifest.get("clickhouse") {
        Some(entry) if entry.supports(host) => Some(
            crate::components::Installer::global()
                .need("clickhouse", host)
                .await,
        ),
        _ => None,
    };
    match installed {
        Some(Ok(installed)) => {
            if let Some(bin) = in_component(&installed.dir) {
                return Ok(bin);
            }
        }
        Some(Err(err)) => {
            if let Some(bin) = path_binary() {
                return Ok(bin);
            }
            return Err(Error::Requirements(format!(
                "ClickHouse is not installed: {err}. Set {BIN_ENV} to a ClickHouse binary, \
                 {USE_DOCKER}."
            )));
        }
        None => {}
    }
    path_binary().ok_or_else(|| {
        Error::Requirements(format!(
            "no ClickHouse binary found (Encore installs one automatically on macOS and Linux). \
             Set {BIN_ENV} to a ClickHouse binary, add `clickhouse` to PATH, {USE_DOCKER}."
        ))
    })
}

/// The binary if it is at hand, without installing anything.
pub fn binary_now() -> Option<PathBuf> {
    env_binary()
        .ok()
        .flatten()
        .or_else(component_binary)
        .or_else(path_binary)
}

fn env_binary() -> Result<Option<PathBuf>> {
    let Some(bin) = std::env::var_os(BIN_ENV).filter(|b| !b.is_empty()) else {
        return Ok(None);
    };
    let bin = PathBuf::from(bin);
    if !bin.is_file() {
        return Err(Error::Requirements(format!(
            "{BIN_ENV} points to {}, which is not a file",
            bin.display()
        )));
    }
    Ok(Some(bin))
}

fn component_binary() -> Option<PathBuf> {
    in_component(&encore_lib::components::find("clickhouse")?)
}

/// The binary in an installed `clickhouse` component: `bin/clickhouse` in
/// Encore's build (encoredev/clickhouse's `encore/dist.sh`, beside its
/// `LICENSE` and `VERSION`), or `clickhouse` at the top in an official
/// build's.
fn in_component(dir: &std::path::Path) -> Option<PathBuf> {
    [
        dir.join("bin").join(exe("clickhouse")),
        dir.join(exe("clickhouse")),
    ]
    .into_iter()
    .find(|bin| bin.is_file())
}

fn path_binary() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(exe("clickhouse")))
        .find(|bin| bin.is_file())
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// The `config.xml` of a server in `dir`. See the module docs.
pub(crate) fn config_xml(dir: &Path, http_port: u16, tcp_port: u16) -> String {
    let d = xml_escape(&dir.to_string_lossy());
    format!(
        r#"<clickhouse>
    <logger>
        <level>warning</level>
        <log>{d}/log/clickhouse-server.log</log>
        <errorlog>{d}/log/clickhouse-server.err.log</errorlog>
        <size>10M</size>
        <count>2</count>
    </logger>
    <listen_host>127.0.0.1</listen_host>
    <http_port>{http_port}</http_port>
    <tcp_port>{tcp_port}</tcp_port>
    <path>{d}/data/</path>
    <tmp_path>{d}/data/tmp/</tmp_path>
    <user_files_path>{d}/data/user_files/</user_files_path>
    <user_directories>
        <users_xml><path>{d}/users.xml</path></users_xml>
        <local_directory><path>{d}/data/access/</path></local_directory>
    </user_directories>
    <max_server_memory_usage_to_ram_ratio>0.25</max_server_memory_usage_to_ram_ratio>
    <mark_cache_size>268435456</mark_cache_size>
    <query_log>
        <database>system</database>
        <table>query_log</table>
        <partition_by>event_date</partition_by>
        <ttl>event_date + INTERVAL 1 DAY DELETE</ttl>
        <flush_interval_milliseconds>1000</flush_interval_milliseconds>
    </query_log>
</clickhouse>
"#
    )
}

/// The `users.xml` of a server whose `default` user's password is
/// `password`: the only user it defines, a superuser that may manage users
/// and roles with SQL.
pub(crate) fn users_xml(password: &str) -> String {
    let hash = hex::encode(Sha256::digest(password.as_bytes()));
    format!(
        r#"<clickhouse>
    <profiles><default/></profiles>
    <quotas><default/></quotas>
    <users>
        <default>
            <password_sha256_hex>{hash}</password_sha256_hex>
            <networks><ip>127.0.0.1</ip><ip>::1</ip></networks>
            <profile>default</profile>
            <quota>default</quota>
            <access_management>1</access_management>
            <named_collection_control>1</named_collection_control>
        </default>
    </users>
</clickhouse>
"#
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The ports `config_xml` gave a server, read back from its `config.xml`.
fn configured_ports(dir: &Path) -> Option<(u16, u16)> {
    let text = std::fs::read_to_string(dir.join("config.xml")).ok()?;
    let read = |tag: &str| -> Option<u16> {
        let open = format!("<{tag}>");
        let start = text.find(&open)? + open.len();
        let end = start + text[start..].find('<')?;
        text[start..end].trim().parse().ok()
    };
    Some((read("http_port")?, read("tcp_port")?))
}

#[async_trait]
impl Driver for NativeDriver {
    async fn start(&self, id: &ClusterId) -> Result<Started> {
        let dir = self.dir(id);
        std::fs::create_dir_all(dir.join("log"))?;
        std::fs::create_dir_all(dir.join("data"))?;
        // Its paths resolved: the server compares a branch's target, and its
        // tables' paths, with its data directory as it is configured.
        let dir = std::fs::canonicalize(&dir)?;
        let password = password(&dir)?;
        let pid_file = dir.join("server.pid");

        // One an earlier daemon started: used if it answers, else stopped,
        // as it holds the data directory.
        if let Some(pid) = read_pid(&pid_file).filter(|pid| serves(*pid, &dir)) {
            if let Some((http_port, tcp_port)) = configured_ports(&dir) {
                let server = Server {
                    http_port,
                    tcp_port,
                    password: password.clone(),
                    driver: self.kind(),
                    clones: false,
                };
                let answered =
                    wait_until_ready(&server.url(), Duration::from_secs(2), || None).await;
                if answered.is_ok() {
                    return Ok(Started {
                        server,
                        child: None,
                        pid: Some(pid),
                        dir: Some(dir),
                    });
                }
            }
            stop_pid(pid, &dir).await;
        }

        let binary = self.binary().await?;
        let (http_port, tcp_port) = free_ports()?;
        std::fs::write(
            dir.join("config.xml"),
            config_xml(&dir, http_port, tcp_port),
        )?;
        std::fs::write(dir.join("users.xml"), users_xml(&password))?;

        let out = std::fs::File::create(dir.join("log").join("stdout.log"))?;
        let mut command = tokio::process::Command::new(&binary);
        command
            .arg("server")
            .arg(format!(
                "--config-file={}",
                dir.join("config.xml").display()
            ))
            .current_dir(&dir)
            .env("CLICKHOUSE_WATCHDOG_ENABLE", "0")
            .stdin(std::process::Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out)
            .kill_on_drop(true);
        // Its own process group: a Ctrl-C to a daemon in a terminal is the
        // daemon's to handle, by stopping its servers.
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|err| {
            Error::Server(format!(
                "failed to start ClickHouse server {}: {err}",
                binary.display()
            ))
        })?;
        let pid = child.id();
        if let Some(pid) = pid {
            std::fs::write(&pid_file, pid.to_string())?;
        }

        let server = Server {
            http_port,
            tcp_port,
            password,
            driver: self.kind(),
            clones: false,
        };
        let log_dir = dir.join("log");
        let ready = wait_until_ready(&server.url(), START_TIMEOUT, || {
            let status = child.try_wait().ok().flatten()?;
            let mut said = tail(&log_dir.join("clickhouse-server.err.log"), 10);
            if said.trim().is_empty() {
                said = tail(&log_dir.join("stdout.log"), 10);
            }
            Some(format!(
                "the ClickHouse server exited ({status}) as it started:\n{said}"
            ))
        })
        .await;
        if let Err(err) = ready {
            let _ = child.start_kill();
            let _ = std::fs::remove_file(&pid_file);
            return Err(err);
        }
        tracing::info!(app = %id.name, namespace = %id.namespace, http_port, "started the ClickHouse server");
        Ok(Started {
            server,
            child: Some(child),
            pid,
            dir: Some(dir),
        })
    }

    async fn stop(&self, id: &ClusterId, started: Started) -> Result<()> {
        match (started.child, started.pid) {
            (Some(mut child), _) => {
                // Its id is gone once it has been reaped, after which the pid
                // may be another process's.
                if let Some(pid) = child.id() {
                    signal(pid, libc_sigterm());
                }
                if tokio::time::timeout(STOP_TIMEOUT, child.wait())
                    .await
                    .is_err()
                {
                    let _ = child.kill().await;
                }
            }
            (None, Some(pid)) => {
                let dir = self.dir(id);
                if serves(pid, &dir) {
                    stop_pid(pid, &dir).await;
                }
            }
            (None, None) => {}
        }
        let _ = std::fs::remove_file(self.dir(id).join("server.pid"));
        Ok(())
    }

    fn alive(&self, started: &mut Started) -> bool {
        match (&mut started.child, started.pid) {
            (Some(child), _) => matches!(child.try_wait(), Ok(None)),
            (None, Some(pid)) => match &started.dir {
                Some(dir) => serves(pid, dir),
                None => is_clickhouse(pid),
            },
            (None, None) => false,
        }
    }

    async fn destroy(&self, id: &ClusterId) -> Result<()> {
        let dir = self.dir(id);
        if let Some(pid) = read_pid(&dir.join("server.pid")).filter(|pid| serves(*pid, &dir)) {
            stop_pid(pid, &dir).await;
        }
        remove_dir(&dir)
    }

    fn dir(&self, id: &ClusterId) -> PathBuf {
        self.roots.dir(id)
    }

    fn describe(&self, _id: &ClusterId) -> String {
        match self.binary.clone().or_else(binary_now) {
            Some(bin) => bin.display().to_string(),
            None => "the clickhouse component, once installed".to_string(),
        }
    }

    fn version(&self) -> Option<String> {
        if self.binary.is_none()
            && std::env::var_os(BIN_ENV).is_none_or(|b| b.is_empty())
            && let Some(entry) = encore_lib::components::Manifest::current().get("clickhouse")
            && (component_binary().is_some() || path_binary().is_none())
        {
            return Some(entry.version.clone());
        }
        let bin = self.binary.clone().or_else(binary_now)?;
        let out = std::process::Command::new(bin)
            .arg("--version")
            .output()
            .ok()?;
        // "ClickHouse local version 26.10.1.362 (official build)."
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .find(|word| word.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .map(|v| v.trim_end_matches('.').to_string())
    }

    fn kind(&self) -> &'static str {
        "native"
    }
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether process `pid` runs, and is a ClickHouse server.
#[cfg(unix)]
fn is_clickhouse(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        return false;
    }
    std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("clickhouse"))
}

#[cfg(not(unix))]
fn is_clickhouse(_pid: u32) -> bool {
    false
}

/// Whether process `pid` runs, and is the ClickHouse server of `dir`: a
/// ClickHouse started with `dir`'s config file. A pid file outlives its
/// server, and its pid may since be another process's, another namespace's
/// server's among them, which must be left alone.
#[cfg(unix)]
fn serves(pid: u32, dir: &Path) -> bool {
    if !is_clickhouse(pid) {
        return false;
    }
    let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let flag = format!("--config-file={}", dir.join("config.xml").display());
    std::process::Command::new("ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(&flag))
}

#[cfg(not(unix))]
fn serves(_pid: u32, _dir: &Path) -> bool {
    false
}

#[cfg(unix)]
fn libc_sigterm() -> i32 {
    libc::SIGTERM
}

#[cfg(not(unix))]
fn libc_sigterm() -> i32 {
    15
}

#[cfg(unix)]
fn signal(pid: u32, signal: i32) {
    // SAFETY: sends a signal to a process the daemon started.
    unsafe {
        libc::kill(pid as libc::pid_t, signal);
    }
}

#[cfg(not(unix))]
fn signal(_pid: u32, _signal: i32) {}

/// Stops process `pid`, the ClickHouse server of `dir` the daemon has no
/// handle on: asked to, then killed if it hasn't stopped in time.
async fn stop_pid(pid: u32, dir: &Path) {
    signal(pid, libc_sigterm());
    let deadline = tokio::time::Instant::now() + STOP_TIMEOUT;
    while serves(pid, dir) {
        if tokio::time::Instant::now() >= deadline {
            #[cfg(unix)]
            signal(pid, libc::SIGKILL);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_listens_on_loopback_and_keeps_only_the_query_log() {
        let config = config_xml(Path::new("/data/app/ns"), 18123, 19000);
        assert!(config.contains("<listen_host>127.0.0.1</listen_host>"));
        assert!(config.contains("<http_port>18123</http_port>"));
        assert!(config.contains("<path>/data/app/ns/data/</path>"));
        assert!(config.contains("<local_directory><path>/data/app/ns/data/access/</path>"));
        assert!(config.contains("INTERVAL 1 DAY"));
        assert!(!config.contains("trace_log"));
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.xml"), &config).unwrap();
        assert_eq!(configured_ports(dir.path()), Some((18123, 19000)));
    }

    #[test]
    fn the_default_user_s_password_is_hashed() {
        let users = users_xml("secret");
        assert!(!users.contains("secret"));
        assert!(users.contains(&hex::encode(Sha256::digest(b"secret"))));
        assert!(users.contains("<access_management>1</access_management>"));
    }
}
