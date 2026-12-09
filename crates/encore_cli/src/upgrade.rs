//! `encore version upgrade`: installs the latest release on this CLI's channel.
//!
//! The latest release is asked of encore.dev, at `/api/releases/<channel>`.
//! A CLI Homebrew installed is upgraded by Homebrew. Any other installation is
//! replaced whole by the release's archive, checked against the SHA-256
//! published beside it. Then a running daemon, which is still the old
//! version's, is restarted on the new one.
//!
//! Windows doesn't let the installation's directory be renamed while this
//! executable, or the daemon's, runs from it, nor a running executable be
//! deleted. It does let a running executable be renamed: there the
//! installation is moved aside entry by entry, and what is left of it is
//! removed once this process has exited.

use std::io::{self, IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use encore_daemon_api as v3;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::version::{RELEASE_CHANNEL, RELEASE_TAG, ReleaseChannel};

/// Where the latest release on each channel is published.
const RELEASES_URL: &str = "https://encore.dev/api/releases";

/// Overrides [`RELEASES_URL`], for a mirror or a local copy of the website.
const RELEASES_URL_ENV: &str = "ENCORE_RELEASES_URL";

/// The Homebrew tap Encore's formulas are in.
const HOMEBREW_TAP: &str = "encoredev/tap";

/// The latest release on a channel, as `/api/releases/<channel>` describes it.
#[derive(Debug, Deserialize)]
struct LatestRelease {
    version: String,
    /// Whether the channel has an archive for this platform.
    #[serde(default)]
    supported: bool,
    url: Option<String>,
    sha256_url: Option<String>,
    #[serde(default)]
    security_update: bool,
    security_notes: Option<String>,
}

/// How this CLI was installed, which decides how it is upgraded.
#[derive(Debug, PartialEq)]
enum Installation {
    /// By Homebrew, from `formula` in [`HOMEBREW_TAP`].
    Homebrew { prefix: PathBuf, formula: String },
    /// From a release archive, unpacked at `root`.
    Archive { root: PathBuf },
}

impl Installation {
    /// The `encore` executable of this installation once it is upgraded.
    fn executable(&self) -> PathBuf {
        let exe = format!("encore{}", std::env::consts::EXE_SUFFIX);
        match self {
            // The `opt` link follows the installed version; the keg the
            // running CLI is in is removed by the upgrade.
            Self::Homebrew { prefix, formula } => prefix
                .join("opt")
                .join(formula)
                .join("libexec")
                .join("bin")
                .join(exe),
            Self::Archive { root } => root.join("bin").join(exe),
        }
    }
}

pub(crate) fn run() -> anyhow::Result<()> {
    if *RELEASE_CHANNEL == ReleaseChannel::Dev || encore_lib::toolchain::source_checkout().is_some()
    {
        bail!("this is a development build of Encore and cannot be upgraded");
    }
    let exe = std::env::current_exe().context("determine location of encore executable")?;
    let exe = encore_lib::paths::canonicalize(&exe).unwrap_or(exe);
    let installation = installation(&exe)?;

    let current = RELEASE_TAG.trim_start_matches('v');
    let runtime = crate::runtime()?;
    let client = encore_platform::tls::http_client()
        .build()
        .context("create HTTP client")?;
    let latest = runtime.block_on(latest_release(&client, *RELEASE_CHANNEL, current))?;

    if !is_newer(&latest.version, current)? {
        println!("Encore is already up to date ({current}).");
        return Ok(());
    }
    if latest.security_update {
        println!("This is a security update.");
        if let Some(notes) = &latest.security_notes {
            println!("{notes}");
        }
    }
    println!("Upgrading Encore from {current} to {}...", latest.version);

    // The old installation, kept until the daemon no longer runs from it.
    let mut replaced = None;
    match &installation {
        Installation::Homebrew { prefix, formula } => upgrade_with_homebrew(prefix, formula)?,
        Installation::Archive { root } => {
            replaced = Some(runtime.block_on(upgrade_from_archive(&client, &latest, root))?);
        }
    }

    // What is installed now, as the new executable reports it.
    let new_exe = installation.executable();
    let installed = Command::new(&new_exe)
        .arg("--version")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string());
    // `encore 2.0.0-alpha.17`, or `encore 2.0.0-alpha.17+abc123` from earlier
    // releases, or `encore v2.0.0` should --version gain the tag's `v`: the
    // version without its `v` or commit.
    let installed_version = |installed: &str| {
        let version = installed.split_whitespace().last().unwrap_or_default();
        let version = version.strip_prefix('v').unwrap_or(version);
        version.split('+').next().unwrap_or_default().to_string()
    };
    match installed {
        Some(installed) if installed_version(&installed) == latest.version => {
            println!("Encore was upgraded to {}.", latest.version);
        }
        Some(installed) => bail!(
            "the upgrade completed, but {} still reports `{installed}` instead of {}",
            new_exe.display(),
            latest.version
        ),
        None => bail!(
            "the upgrade completed, but {} failed to run",
            new_exe.display()
        ),
    }

    let restarted = restart_daemon(&runtime, &new_exe, &latest.version);
    if let Some(replaced) = replaced {
        remove_replaced(replaced);
    }
    restarted?;
    refresh_components(&new_exe);
    Ok(())
}

/// Has `exe`, the new version, install its versions of the components the
/// old one had installed, while the machine is known to be online: so that
/// the next `encore run` doesn't wait on them, and works offline. A failure
/// leaves them to be installed when needed, and fails no upgrade.
fn refresh_components(exe: &Path) {
    let refreshed = Command::new(exe)
        .args(["component", "refresh"])
        .status()
        .is_ok_and(|status| status.success());
    if !refreshed {
        eprintln!(
            "Some Encore components could not be updated; they will be downloaded when needed \
             (or run `encore component add`)."
        );
    }
}

/// Asks encore.dev for the latest release on `channel`.
async fn latest_release(
    client: &reqwest::Client,
    channel: ReleaseChannel,
    current: &str,
) -> anyhow::Result<LatestRelease> {
    let base = std::env::var(RELEASES_URL_ENV)
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| RELEASES_URL.to_string());
    let url = format!("{}/{channel}", base.trim_end_matches('/'));
    let (os, arch) = platform();
    let response = client
        .get(&url)
        .query(&[("os", os), ("arch", arch), ("current", current)])
        .send()
        .await
        .with_context(|| format!("check {url} for the latest release"))?;
    let status = response.status();
    let body = response
        .bytes()
        .await
        .with_context(|| format!("read the latest release from {url}"))?;
    if !status.is_success() {
        // The website explains a channel it doesn't know or has nothing on.
        #[derive(Deserialize)]
        struct Error {
            error: String,
        }
        let reason = serde_json::from_slice::<Error>(&body)
            .map(|err| err.error)
            .unwrap_or_else(|_| status.to_string());
        bail!("could not check for the latest release: {reason}");
    }
    serde_json::from_slice(&body).with_context(|| format!("read the latest release from {url}"))
}

/// This platform as the releases API names it.
fn platform() -> (&'static str, &'static str) {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        arch => arch,
    };
    (os, arch)
}

/// Whether `latest` is a later release than `current`.
fn is_newer(latest: &str, current: &str) -> anyhow::Result<bool> {
    let parse = |v: &str| {
        semver::Version::parse(v).with_context(|| format!("invalid release version {v:?}"))
    };
    Ok(parse(latest)? > parse(current)?)
}

/// How the executable at `exe`, which is canonical, was installed.
fn installation(exe: &Path) -> anyhow::Result<Installation> {
    if let Some((prefix, formula)) = homebrew_keg(exe) {
        return Ok(Installation::Homebrew { prefix, formula });
    }
    // An archive installation: `<root>/bin/encore`.
    let root = exe
        .parent()
        .and_then(Path::parent)
        .filter(|root| encore_lib::toolchain::is_installation(root))
        .ok_or_else(|| {
            anyhow!(
                "could not determine how Encore was installed: {} is neither a Homebrew \
                 installation nor an Encore release archive",
                exe.display()
            )
        })?;
    Ok(Installation::Archive {
        root: root.to_path_buf(),
    })
}

/// The Homebrew prefix and formula of an executable installed in a keg:
/// `<prefix>/Cellar/<formula>/<version>/...`.
fn homebrew_keg(exe: &Path) -> Option<(PathBuf, String)> {
    let components: Vec<_> = exe.components().collect();
    let cellar = components
        .iter()
        .position(|c| *c == Component::Normal("Cellar".as_ref()))?;
    let Some(Component::Normal(formula)) = components.get(cellar + 1) else {
        return None;
    };
    let formula = formula.to_str()?;
    if formula != "encore" && !formula.starts_with("encore-") {
        return None;
    }
    let prefix: PathBuf = components[..cellar].iter().collect();
    Some((prefix, formula.to_string()))
}

fn upgrade_with_homebrew(prefix: &Path, formula: &str) -> anyhow::Result<()> {
    // The prefix's own brew, rather than whichever comes first on the PATH.
    let brew = Some(prefix.join("bin").join("brew"))
        .filter(|brew| brew.is_file())
        .or_else(|| which::which("brew").ok())
        .ok_or_else(|| {
            anyhow!("Encore was installed via Homebrew, but `brew` was not found in PATH")
        })?;
    let formula = format!("{HOMEBREW_TAP}/{formula}");
    // The tap is not in Homebrew's API: only an update fetches its formulas.
    for args in [&["update"][..], &["upgrade", &formula]] {
        let status = Command::new(&brew)
            .args(args)
            .status()
            .with_context(|| format!("run {}", brew.display()))?;
        if !status.success() {
            bail!("`brew {}` failed ({status})", args.join(" "));
        }
    }
    Ok(())
}

/// The prefix of the directory an upgrade stages in, beside the installation.
const STAGING_PREFIX: &str = ".encore-upgrade-";

/// Replaces the installation at `root` with the release's archive. Returns
/// the staging directory, which holds the old installation.
async fn upgrade_from_archive(
    client: &reqwest::Client,
    release: &LatestRelease,
    root: &Path,
) -> anyhow::Result<tempfile::TempDir> {
    let (Some(url), Some(sha256_url)) = (&release.url, &release.sha256_url) else {
        let (os, arch) = platform();
        if release.supported {
            bail!(
                "release {} is missing a checksum for its archive",
                release.version
            );
        }
        bail!("release {} has no archive for {os}/{arch}", release.version);
    };

    // Staged beside the installation, so the swap is a rename.
    let parent = root
        .parent()
        .ok_or_else(|| anyhow!("{} has no parent directory", root.display()))?;
    remove_earlier_staging(parent);
    let staging = tempfile::Builder::new()
        .prefix(STAGING_PREFIX)
        .tempdir_in(parent)
        .with_context(|| format!("create a directory in {} to unpack into", parent.display()))?;

    let archive = staging.path().join("encore.tar.gz");
    let actual = download(client, url, &archive).await?;
    let checksum = client
        .get(sha256_url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("download {sha256_url}"))?
        .text()
        .await
        .with_context(|| format!("download {sha256_url}"))?;
    let expected = checksum
        .split_whitespace()
        .next()
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| anyhow!("{sha256_url} has no checksum"))?;
    if actual != expected {
        bail!("{url} doesn't match its checksum: expected SHA-256 {expected}, got {actual}");
    }

    let unpacked = staging.path().join("encore");
    std::fs::create_dir(&unpacked)?;
    let status = Command::new(tar())
        .arg("-xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&unpacked)
        .status()
        .context("run tar")?;
    if !status.success() {
        bail!("could not unpack {url} ({status})");
    }
    let exe = format!("encore{}", std::env::consts::EXE_SUFFIX);
    if !unpacked.join("bin").join(&exe).is_file() {
        bail!("archive from {url} is not a valid Encore release (missing bin/{exe})");
    }

    swap(root, &unpacked, &staging.path().join("old"))?;
    Ok(staging)
}

/// The `tar` to unpack with. On Windows, the one Windows ships: a GNU tar
/// earlier on the PATH, as Git for Windows has, reads `C:\...` as a remote
/// host.
fn tar() -> PathBuf {
    if cfg!(windows)
        && let Some(root) = std::env::var_os("SystemRoot")
    {
        let tar = Path::new(&root).join("System32").join("tar.exe");
        if tar.is_file() {
            return tar;
        }
    }
    PathBuf::from("tar")
}

/// Replaces the installation at `root` with the one at `new`, moving the old
/// one to `old`, which doesn't exist. All three are on one filesystem.
///
/// The installation is renamed whole where it can be. Where it can't, on
/// Windows while an executable in it runs, its entries are moved one by one.
/// If that fails partway, what was moved is moved back.
fn swap(root: &Path, new: &Path, old: &Path) -> anyhow::Result<()> {
    if std::fs::rename(root, old).is_ok() {
        if let Err(err) = std::fs::rename(new, root) {
            let _ = std::fs::rename(old, root);
            return Err(err).with_context(|| format!("move the new release to {}", root.display()));
        }
        return Ok(());
    }
    swap_entries(root, new, old)
}

/// [`swap`], entry by entry.
fn swap_entries(root: &Path, new: &Path, old: &Path) -> anyhow::Result<()> {
    std::fs::create_dir(old).with_context(|| format!("create {}", old.display()))?;
    if let Err(err) = move_entries(root, old) {
        let _ = move_entries(old, root);
        return Err(err).with_context(|| format!("move {} aside", root.display()));
    }
    if let Err(err) = move_entries(new, root) {
        let _ = move_entries(root, new);
        let _ = move_entries(old, root);
        return Err(err).with_context(|| format!("move the new release to {}", root.display()));
    }
    Ok(())
}

/// Moves every entry of the directory `from` into the directory `to`.
fn move_entries(from: &Path, to: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        move_entry(&entry.path(), &to.join(entry.file_name()))?;
    }
    Ok(())
}

/// Moves `from` to `to`. A directory that can't be renamed, or whose
/// destination is a directory already, is moved entry by entry, and removed
/// once empty if it can be.
fn move_entry(from: &Path, to: &Path) -> io::Result<()> {
    let is_dir = std::fs::symlink_metadata(from)?.is_dir();
    if std::fs::symlink_metadata(to).is_err() {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) if !is_dir => return Err(err),
            Err(_) => std::fs::create_dir(to)?,
        }
    } else if !(is_dir && std::fs::symlink_metadata(to)?.is_dir()) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        ));
    }
    move_entries(from, to)?;
    // What is left is an empty directory, which a later move can merge into.
    let _ = std::fs::remove_dir(from);
    Ok(())
}

/// Removes the staging directory and the old installation in it. What can't
/// be removed yet is left to [`remove_later`], or else to the next upgrade.
fn remove_replaced(staging: tempfile::TempDir) {
    let path = staging.keep();
    if std::fs::remove_dir_all(&path).is_err() {
        remove_later(&path);
    }
}

/// Removes `path` once this process has exited. On Windows, what this process
/// and the old daemon run from can't be removed until they have exited: a
/// detached `cmd` removes it a few seconds after.
#[cfg(windows)]
fn remove_later(path: &Path) {
    use std::os::windows::process::CommandExt;
    // Paths on Windows can't contain `"`, so quoting it is enough.
    let mut cmd = Command::new("cmd.exe");
    cmd.raw_arg(format!(
        "/D /C \"ping -n 6 127.0.0.1 >NUL & rmdir /S /Q \"{}\"\"",
        path.display()
    ));
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let _ = encore_os::process::spawn_detached(cmd);
}

/// Elsewhere nothing a process runs from blocks removing it.
#[cfg(not(windows))]
fn remove_later(_path: &Path) {}

/// Removes what earlier upgrades left beside the installation, in `parent`.
fn remove_earlier_staging(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(STAGING_PREFIX)
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Downloads `url` to `dest`, showing progress on a terminal, and returns its
/// hex SHA-256.
async fn download(client: &reqwest::Client, url: &str, dest: &Path) -> anyhow::Result<String> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("download {url}"))?;
    let total = response.content_length();
    let mut file =
        std::fs::File::create(dest).with_context(|| format!("create {}", dest.display()))?;
    let mut hash = Sha256::new();
    let mut done = 0u64;
    let progress = std::io::stderr().is_terminal();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("download {url}"))?
    {
        file.write_all(&chunk)
            .with_context(|| format!("write {}", dest.display()))?;
        hash.update(&chunk);
        done += chunk.len() as u64;
        if progress {
            let mb = |bytes: u64| bytes / (1024 * 1024);
            match total {
                Some(total) => eprint!("\rDownloading: {} of {} MB", mb(done), mb(total)),
                None => eprint!("\rDownloading: {} MB", mb(done)),
            }
        }
    }
    if progress {
        eprintln!();
    }
    file.sync_all()?;
    Ok(hex::encode(hash.finalize()))
}

/// Restarts a running daemon with `exe`: a daemon that starts takes over the
/// socket, and the old one shuts down when it sees it replaced. Waits until
/// the daemon answering is `version`.
fn restart_daemon(
    runtime: &tokio::runtime::Runtime,
    exe: &Path,
    version: &str,
) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    if runtime
        .block_on(crate::daemon::connect(&socket_path))
        .is_err()
    {
        return Ok(());
    }
    let status = Command::new(exe)
        .args(["daemon"])
        .stdout(std::process::Stdio::null())
        .status()
        .with_context(|| format!("run {} daemon", exe.display()))?;
    let restarted = status.success() && {
        // `encore daemon` returns once the socket exists, which the old
        // daemon's still may.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let running = runtime.block_on(async {
                let api = crate::daemon::api::connect(&socket_path);
                let resp = api.host.version(v3::VersionRequest::default()).await?;
                anyhow::Ok(resp.into_owned().version)
            });
            if running.is_ok_and(|running| running.split('+').next() == Some(version)) {
                break true;
            }
            if Instant::now() > deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    if !restarted {
        bail!(
            "Encore was upgraded, but the daemon failed to restart; restart it with `encore daemon`"
        );
    }
    println!("Restarted the Encore daemon with the new version.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keg_names_the_prefix_and_formula() {
        assert_eq!(
            homebrew_keg(Path::new(
                "/opt/homebrew/Cellar/encore-alpha/2.0.0-alpha.17/libexec/bin/encore"
            )),
            Some((PathBuf::from("/opt/homebrew"), "encore-alpha".to_string()))
        );
        assert_eq!(
            homebrew_keg(Path::new(
                "/home/linuxbrew/.linuxbrew/Cellar/encore-beta/2.0.0-beta.5/libexec/bin/encore"
            )),
            Some((
                PathBuf::from("/home/linuxbrew/.linuxbrew"),
                "encore-beta".to_string()
            ))
        );
    }

    #[test]
    fn only_an_encore_formula_is_a_keg() {
        assert_eq!(
            homebrew_keg(Path::new("/Users/me/.encore/bin/encore")),
            None
        );
        assert_eq!(
            homebrew_keg(Path::new("/opt/homebrew/Cellar/other/1.0/bin/encore")),
            None
        );
    }

    #[test]
    fn a_keg_is_upgraded_to_its_opt_link() {
        let installation = Installation::Homebrew {
            prefix: PathBuf::from("/opt/homebrew"),
            formula: "encore-alpha".to_string(),
        };
        assert_eq!(
            installation.executable(),
            PathBuf::from("/opt/homebrew/opt/encore-alpha/libexec/bin/encore")
                .with_extension(std::env::consts::EXE_EXTENSION)
        );
    }

    #[test]
    fn prereleases_are_ordered_by_number() {
        assert!(is_newer("2.0.0-alpha.17", "2.0.0-alpha.9").unwrap());
        assert!(is_newer("2.0.0-beta.1", "2.0.0-alpha.17").unwrap());
        assert!(is_newer("2.0.0", "2.0.0-beta.5").unwrap());
        assert!(!is_newer("2.0.0-alpha.17", "2.0.0-alpha.17").unwrap());
        assert!(!is_newer("2.0.0-alpha.16", "2.0.0-alpha.17").unwrap());
        assert!(is_newer("2.0.0-nightly.20261026", "2.0.0-nightly.20261025").unwrap());
    }

    /// Writes `files` under `root`, each with its path as its contents.
    fn write_tree(root: &Path, files: &[&str]) {
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file).unwrap();
        }
    }

    /// The files under `root`, relative to it, and what they hold.
    fn read_tree(root: &Path) -> Vec<(String, String)> {
        let mut files = Vec::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let rel = path.strip_prefix(root).unwrap();
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    files.push((rel, std::fs::read_to_string(&path).unwrap()));
                }
            }
        }
        files.sort();
        files
    }

    #[test]
    fn entries_are_moved_into_a_directory_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        write_tree(&from, &["bin/encore", "sdk/go/go.mod"]);
        write_tree(&to, &["keep"]);
        // As a directory that couldn't be moved whole leaves its destination.
        std::fs::create_dir_all(to.join("bin")).unwrap();

        move_entries(&from, &to).unwrap();

        let files: Vec<_> = read_tree(&to).into_iter().map(|(f, _)| f).collect();
        assert_eq!(files, ["bin/encore", "keep", "sdk/go/go.mod"]);
        assert_eq!(std::fs::read_dir(&from).unwrap().count(), 0);
    }

    #[test]
    fn a_file_is_not_moved_over_another() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        write_tree(&from, &["bin/encore"]);
        write_tree(&to, &["bin/encore"]);
        let err = move_entries(&from, &to).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn a_swap_replaces_the_installation_and_keeps_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let (root, new, old) = (
            dir.path().join("encore"),
            dir.path().join("new"),
            dir.path().join("old"),
        );
        write_tree(&root, &["bin/encore", "sdk/go/go.mod", "postgres/bin/pg"]);
        write_tree(
            &new,
            &["bin/encore", "sdk/go/go.mod", "runtimes/js/rt.node"],
        );
        let new_files = read_tree(&new);
        let old_files = read_tree(&root);

        swap(&root, &new, &old).unwrap();

        assert_eq!(read_tree(&root), new_files);
        assert_eq!(read_tree(&old), old_files);
    }

    #[test]
    fn a_swap_entry_by_entry_leaves_the_installation_directory_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let (root, new, old) = (
            dir.path().join("encore"),
            dir.path().join("new"),
            dir.path().join("old"),
        );
        write_tree(&root, &["bin/encore", "sdk/go/go.mod", "postgres/bin/pg"]);
        write_tree(
            &new,
            &["bin/encore", "sdk/go/go.mod", "runtimes/js/rt.node"],
        );
        let new_files = read_tree(&new);
        let old_files = read_tree(&root);

        swap_entries(&root, &new, &old).unwrap();

        assert_eq!(read_tree(&root), new_files);
        assert_eq!(read_tree(&old), old_files);
    }

    #[test]
    fn earlier_staging_is_removed_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(
            dir.path(),
            &[
                ".encore-upgrade-abc/old/bin/encore",
                ".encore/bin/encore",
                "other",
            ],
        );
        remove_earlier_staging(dir.path());
        let files: Vec<_> = read_tree(dir.path()).into_iter().map(|(f, _)| f).collect();
        assert_eq!(files, [".encore/bin/encore", "other"]);
    }

    #[test]
    fn an_archive_installation_is_the_directory_above_bin() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".encore");
        for sub in ["bin", "runtimes", "sdk/go"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        assert_eq!(
            installation(&root.join("bin").join("encore")).unwrap(),
            Installation::Archive { root: root.clone() }
        );
        assert!(installation(&dir.path().join("bin").join("encore")).is_err());
    }
}
