//! Node.js, for the agents the ACP registry ships as npm packages.
//!
//! As Zed does: the `node` on the migration environment's `PATH` if it is
//! new enough and has `npm` beside it, else a Node.js of Encore's own,
//! downloaded once into the cache dir. Unlike Zed, the download is checked
//! against the sha256 Node.js published for it, built into this binary: what
//! runs is what Encore was released with, not whatever the server sends.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::Digest as _;

use super::agents::Env;

/// The oldest Node.js the agents run on (`claude-agent-acp` needs 22; so does
/// Zed).
pub const MIN_VERSION: (u64, u64, u64) = (22, 0, 0);

/// The Node.js downloaded when the environment has none new enough: the one
/// Zed downloads.
pub const MANAGED_VERSION: &str = "v24.21.0";

/// The sha256 of each platform's archive of [`MANAGED_VERSION`], from
/// <https://nodejs.org/dist/v24.21.0/SHASUMS256.txt>.
const MANAGED_SHA256: &[(&str, &str)] = &[
    (
        "node-v24.21.0-darwin-arm64.tar.gz",
        "bed7eea5325e1108f32ce5228ddd6a5f0f08a499ee42aa7442aea583702f6057",
    ),
    (
        "node-v24.21.0-darwin-x64.tar.gz",
        "1462cb3b3046b815cf8ea436d3da450ec1a9f11dac7e5a46b0ada5305d7e8097",
    ),
    (
        "node-v24.21.0-linux-arm64.tar.gz",
        "724282c3b43aec998aa9527380465b45d229e021b58035f5f4f63095eabfe5d5",
    ),
    (
        "node-v24.21.0-linux-x64.tar.gz",
        "6e1db87ef58b8819e5d5402eff1536491b18edd8eb7bee5ef7897876e88dc5ff",
    ),
    (
        "node-v24.21.0-win-arm64.zip",
        "8779b1bde1d39f8d420e3b57aa657b39891af434d3de44a919044cec06785921",
    ),
    (
        "node-v24.21.0-win-x64.zip",
        "158f7685b44de51f6c0df1d153526cbcd3e1bc739a8dfc607721cef75de9e541",
    ),
];

/// A Node.js to run npm and agents with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    /// The `node` executable.
    pub node: PathBuf,
    /// The command npm is run with: a program and the arguments before
    /// npm's own.
    pub npm: Vec<PathBuf>,
    /// Whether it is Encore's own, downloaded.
    pub managed: bool,
    /// Its version, as `node --version` says it ("v24.21.0").
    pub version: String,
}

impl Node {
    /// The Node.js to use in `env`: the environment's own if it will do,
    /// else Encore's, downloaded if it is not yet.
    pub async fn find_or_install(env: &Env) -> Result<Node, String> {
        if let Some(node) = Self::system(env).await {
            return Ok(node);
        }
        Self::managed().await
    }

    /// The environment's `node`, if it is new enough and has an `npm`.
    async fn system(env: &Env) -> Option<Node> {
        let node = env.which("node")?;
        let version = version_of(&node).await?;
        if parse(&version)? < MIN_VERSION {
            tracing::info!(
                "migration: {} is Node.js {version}, older than 22",
                node.display()
            );
            return None;
        }
        // npm beside node, else on PATH.
        let npm = node
            .parent()
            .map(|dir| dir.join(if cfg!(windows) { "npm.cmd" } else { "npm" }))
            .filter(|npm| npm.exists())
            .or_else(|| env.which("npm"))?;
        Some(Node {
            node,
            npm: vec![npm],
            managed: false,
            version,
        })
    }

    /// Encore's own Node.js, downloaded the first time.
    async fn managed() -> Result<Node, String> {
        let file = archive_name().ok_or_else(|| {
            format!(
                "there is no Node.js 22 or newer on PATH, and none Encore can download for {} {}: \
                 install Node.js 22 or newer",
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        })?;
        let dir = encore_lib::paths::cache_dir()
            .ok_or("could not determine a cache directory for Node.js")?
            .join("node");
        let folder = file
            .trim_end_matches(".tar.gz")
            .trim_end_matches(".zip")
            .to_string();
        let home = dir.join(&folder);
        let (node, npm_cli) = match cfg!(windows) {
            true => (
                home.join("node.exe"),
                home.join("node_modules/npm/bin/npm-cli.js"),
            ),
            false => (
                home.join("bin/node"),
                home.join("lib/node_modules/npm/bin/npm-cli.js"),
            ),
        };
        if version_of(&node).await.as_deref() != Some(MANAGED_VERSION) || !npm_cli.exists() {
            install(&dir, &file).await?;
        }
        let version = version_of(&node).await.ok_or_else(|| {
            format!(
                "downloaded Node.js binary at {} failed to run",
                home.display()
            )
        })?;
        Ok(Node {
            npm: vec![node.clone(), npm_cli],
            node,
            managed: true,
            version,
        })
    }

    /// The directory `node` is in: put first on `PATH`, so that what an
    /// agent starts with `node` runs on this one.
    pub fn bin_dir(&self) -> Option<&Path> {
        self.node.parent()
    }

    /// `path` (a `PATH` value) with [`bin_dir`](Self::bin_dir) first.
    pub fn path_with_node(&self, path: Option<&str>) -> String {
        let sep = if cfg!(windows) { ";" } else { ":" };
        match (self.bin_dir(), path) {
            (Some(dir), Some(path)) if !path.is_empty() => {
                format!("{}{sep}{path}", dir.display())
            }
            (Some(dir), _) => dir.display().to_string(),
            (None, path) => path.unwrap_or_default().to_string(),
        }
    }
}

/// What `node --version` says, if it runs.
async fn version_of(node: &Path) -> Option<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(node)
            .arg("--version")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// "v22.3.1" as (22, 3, 1).
fn parse(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.trim().trim_start_matches('v').split('.');
    let mut next = || parts.next()?.split(['-', '+']).next()?.parse::<u64>().ok();
    Some((next()?, next().unwrap_or(0), next().unwrap_or(0)))
}

/// This platform's archive of [`MANAGED_VERSION`], if Node.js publishes one.
fn archive_name() -> Option<String> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "win",
        _ => return None,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        _ => return None,
    };
    let ext = if os == "win" { "zip" } else { "tar.gz" };
    let name = format!("node-{MANAGED_VERSION}-{os}-{arch}.{ext}");
    MANAGED_SHA256
        .iter()
        .any(|(known, _)| *known == name)
        .then_some(name)
}

/// Downloads `file`, checks it, and unpacks it into `dir`, replacing what is
/// there.
async fn install(dir: &Path, file: &str) -> Result<(), String> {
    let expected = MANAGED_SHA256
        .iter()
        .find(|(name, _)| *name == file)
        .map(|(_, sha)| *sha)
        .ok_or_else(|| format!("no checksum is known for {file}"))?;
    let url = format!("https://nodejs.org/dist/{MANAGED_VERSION}/{file}");
    tracing::info!("migration: downloading Node.js from {url}");
    let bytes = super::http()
        .get(&url)
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("download Node.js: {e}"))?
        .bytes()
        .await
        .map_err(|e| format!("download Node.js: {e}"))?;
    let got = hex::encode(sha2::Sha256::digest(&bytes));
    if got != expected {
        return Err(format!(
            "Node.js download from {url} failed checksum verification (got sha256 {got}, \
             expected {expected}); refusing to use it"
        ));
    }
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| format!("unpack Node.js: {e}"))?;
    let archive = dir.join(file);
    std::fs::write(&archive, &bytes).map_err(|e| format!("unpack Node.js: {e}"))?;
    super::agents::unpack(&archive, dir).await?;
    let _ = std::fs::remove_file(&archive);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_as_node_writes_them() {
        assert_eq!(parse("v22.3.1"), Some((22, 3, 1)));
        assert_eq!(parse("v24.21.0\n"), Some((24, 21, 0)));
        assert_eq!(parse("v23.0.0-nightly2026"), Some((23, 0, 0)));
        assert!(parse("v20.11.0").unwrap() < MIN_VERSION);
        assert!(parse("v22.0.0").unwrap() >= MIN_VERSION);
        assert_eq!(parse("not node"), None);
    }

    #[test]
    fn this_platform_has_a_known_download() {
        // The platforms the daemon is built for are the ones Node.js
        // publishes for.
        let name = archive_name().expect("a Node.js build for this platform");
        assert!(name.starts_with("node-v24.21.0-"));
    }

    #[tokio::test]
    async fn an_old_node_on_path_is_passed_over() {
        let bin = tempfile::tempdir().unwrap();
        // A command `name` that prints `says`, as this platform finds one on
        // `PATH`: on Windows, a `.cmd` script.
        let command = |name: &str, says: &str| {
            if cfg!(windows) {
                let path = bin.path().join(format!("{name}.cmd"));
                let echo = if says.is_empty() {
                    String::new()
                } else {
                    format!("echo {says}\r\n")
                };
                std::fs::write(&path, format!("@echo off\r\n{echo}")).unwrap();
                return path;
            }
            let path = bin.path().join(name);
            let echo = if says.is_empty() {
                String::new()
            } else {
                format!("echo {says}\n")
            };
            std::fs::write(&path, format!("#!/bin/sh\n{echo}")).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            path
        };
        command("node", "v20.11.0");
        let npm = command("npm", "");
        let env = Env::from_environ(&[format!("PATH={}", bin.path().display())]);
        assert_eq!(Node::system(&env).await, None);

        // A new enough one is taken, with the npm beside it.
        command("node", "v22.4.0");
        let node = Node::system(&env).await.unwrap();
        assert_eq!(node.version, "v22.4.0");
        assert_eq!(node.npm, vec![npm]);
        assert!(
            node.path_with_node(Some("/usr/bin"))
                .starts_with(&bin.path().display().to_string())
        );
    }
}
