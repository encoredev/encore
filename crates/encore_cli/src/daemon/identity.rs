//! Which build of Encore a process is, and where it keeps its state: what a
//! CLI compares with the running daemon's to decide whether that daemon is
//! the one it would start.
//!
//! The daemon reports its own through `Host.Version`, as it was when the
//! daemon started. A CLI that finds the daemon on an earlier release, on
//! another channel, on another build, or using other [`LOCATIONS`] restarts it
//! on itself; one that finds it on a later release leaves it be.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

use encore_daemon_api as v3;
use encore_platform::PlatformConfig;
use sha2::{Digest, Sha256};

use crate::version::VERSION;

/// Where a process keeps its state, and which Encore Cloud it talks to: what
/// decides which account and which local state (apps, namespaces,
/// credentials, databases) it acts on. Each is as the process resolves it,
/// rather than as its environment spells it: an `XDG_CONFIG_HOME` of
/// `$HOME/.config` is the directory it is when unset.
///
/// A daemon that uses others than a CLI is restarted. Where such a daemon is
/// kept — it runs something, or is a later release — the command fails
/// rather than act on the wrong account or state.
///
/// Nothing else the daemon reads from its environment is compared: one
/// started with other settings (`ENCORE_SETTINGS`, the dashboard's address,
/// the toolchain's paths) keeps them until `encore daemon` restarts it.
pub const LOCATIONS: &[&str] = &[CONFIG_DIR, DATA_DIR, PLATFORM];

/// Where the credentials and the management database are: see
/// [`encore_lib::paths::config_dir`].
const CONFIG_DIR: &str = "config directory";
/// Where the Postgres clusters and namespaces keep their data: see
/// [`encore_lib::paths::data_dir`].
const DATA_DIR: &str = "data directory";
/// Which Encore Cloud: see [`PlatformConfig::from_env`].
const PLATFORM: &str = "Encore Platform API";

/// A process's build of Encore, and where it keeps its state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    /// [`VERSION`].
    pub version: String,
    /// For a build made outside a release, a digest of the executable: its
    /// path, size and modification time. Empty for a release, whose version
    /// tells it from every other.
    pub binary: String,
    /// The [`LOCATIONS`] that resolve, each as a digest of what it resolves
    /// to.
    pub locations: BTreeMap<String, String>,
}

impl Identity {
    /// This process's, as it was the first time it was asked for. The daemon
    /// asks as it starts, so it goes on reporting the executable it runs once
    /// a rebuild has replaced the file.
    pub fn current() -> &'static Identity {
        static CURRENT: LazyLock<Identity> = LazyLock::new(|| Identity {
            version: VERSION.clone(),
            binary: binary(),
            locations: locations(
                encore_lib::paths::config_dir().ok(),
                encore_lib::paths::data_dir(),
                PlatformConfig::from_env(VERSION.as_str())
                    .ok()
                    .map(|config| config.api_base_url().to_string()),
            ),
        });
        &CURRENT
    }

    /// The identity as `Host.Version` answers with it.
    pub fn to_response(&self) -> v3::VersionResponse {
        v3::VersionResponse {
            version: self.version.clone(),
            binary: self.binary.clone(),
            locations: self
                .locations
                .iter()
                .map(|(name, digest)| (name.clone(), digest.clone()))
                .collect(),
            ..Default::default()
        }
    }
}

impl From<v3::VersionResponse> for Identity {
    fn from(response: v3::VersionResponse) -> Self {
        Identity {
            version: response.version,
            binary: response.binary,
            locations: response.locations.into_iter().collect(),
        }
    }
}

/// What a CLI makes of the daemon it finds.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The daemon is the one the CLI would start.
    Same,
    /// The daemon is on a later release of the CLI's channel. It is kept: it
    /// serves an earlier CLI, and starting that in its place would undo an
    /// upgrade.
    Later,
    /// The daemon is to be restarted on the CLI.
    Restart(Reason),
}

/// Why a daemon is to be restarted.
#[derive(Debug, PartialEq, Eq)]
pub enum Reason {
    /// It is on an earlier release, or on another channel.
    Release,
    /// It is another build made outside a release, or one is a release and
    /// the other isn't.
    Build,
    /// It uses others of these [`LOCATIONS`].
    Locations(Vec<&'static str>),
}

/// What a CLI that is `cli` makes of a daemon that is `daemon`.
pub fn compare(cli: &Identity, daemon: &Identity) -> Verdict {
    if cli.binary.is_empty() && daemon.binary.is_empty() {
        match order(&cli.version, &daemon.version) {
            Some(Ordering::Equal) => {}
            Some(Ordering::Less) => return Verdict::Later,
            Some(Ordering::Greater) | None => return Verdict::Restart(Reason::Release),
        }
    } else if cli.binary != daemon.binary {
        return Verdict::Restart(Reason::Build);
    }
    let differ = differing(cli, daemon);
    if differ.is_empty() {
        Verdict::Same
    } else {
        Verdict::Restart(Reason::Locations(differ))
    }
}

/// Which of the [`LOCATIONS`] `cli` and `daemon` use others of, whatever
/// else they differ in. One that only one of them resolves is one they differ
/// on.
pub fn differing(cli: &Identity, daemon: &Identity) -> Vec<&'static str> {
    LOCATIONS
        .iter()
        .copied()
        .filter(|name| cli.locations.get(*name) != daemon.locations.get(*name))
        .collect()
}

/// How release `cli` orders against release `daemon`: by precedence when both
/// are on one channel, so the commit they were built from doesn't count.
/// `None` across channels, or when either doesn't parse and they differ.
fn order(cli: &str, daemon: &str) -> Option<Ordering> {
    if cli == daemon {
        return Some(Ordering::Equal);
    }
    let cli = semver::Version::parse(cli).ok()?;
    let daemon = semver::Version::parse(daemon).ok()?;
    (channel(&cli) == channel(&daemon)).then(|| cli.cmp_precedence(&daemon))
}

/// The channel a version is on: the first part of its prerelease ("beta" of
/// `2.0.0-beta.45`), empty for stable.
fn channel(version: &semver::Version) -> &str {
    version.pre.as_str().split('.').next().unwrap_or_default()
}

/// A digest of this process's executable, for a build without a build number:
/// its version is that of every other such build (see [`crate::version`]).
/// Empty for one with a build number, whose version tells it apart.
fn binary() -> String {
    if option_env!("BUILD_ID").is_some_and(|id| !id.is_empty()) {
        return String::new();
    }
    let described = std::env::current_exe().and_then(|exe| {
        let exe = encore_lib::paths::canonicalize(&exe).unwrap_or(exe);
        let metadata = std::fs::metadata(&exe)?;
        let modified = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Ok(format!(
            "{}\n{}\n{}",
            exe.display(),
            metadata.len(),
            modified.as_nanos()
        ))
    });
    // An executable that can't be described is one no CLI can tell from
    // another, rather than one that differs from every CLI's.
    digest(described.as_deref().unwrap_or("unknown").as_bytes())
}

/// The [`LOCATIONS`] of a process that resolves to these, each that resolves
/// as a digest of it. A directory is made absolute and its `.` and
/// `..` resolved, so two ways of writing one are the one; symlinks are left
/// be, so that what a daemon took as it started, before the directory may
/// have existed, is what a CLI takes after.
fn locations(
    config_dir: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    platform: Option<String>,
) -> BTreeMap<String, String> {
    let dir = |dir: PathBuf| {
        let dir = std::path::absolute(&dir).unwrap_or(dir);
        encore_lib::paths::normalize(&dir).into_os_string()
    };
    [
        (CONFIG_DIR, config_dir.map(dir)),
        (DATA_DIR, data_dir.map(dir)),
        (PLATFORM, platform.map(OsString::from)),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some((name.to_string(), digest(value?.as_encoded_bytes()))))
    .collect()
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str) -> Identity {
        Identity {
            version: version.to_string(),
            ..Default::default()
        }
    }

    fn local(binary: &str) -> Identity {
        Identity {
            version: "2.0.0-dev".to_string(),
            binary: binary.to_string(),
            ..Default::default()
        }
    }

    /// `identity` with the config directory `config_dir` and the Encore Cloud
    /// API `platform`, and the data directory every test shares.
    fn using(mut identity: Identity, config_dir: &str, platform: &str) -> Identity {
        identity.locations = locations(
            Some(PathBuf::from(config_dir)),
            Some(PathBuf::from("/home/a/.local/share")),
            Some(platform.to_string()),
        );
        identity
    }

    const CONFIG: &str = "/home/a/.config/encore";
    const PLATFORM_API: &str = "https://api.encore.dev/";

    #[test]
    fn a_daemon_on_an_earlier_release_of_the_channel_is_restarted() {
        assert_eq!(
            compare(&release("2.0.0-beta.5"), &release("2.0.0-beta.4")),
            Verdict::Restart(Reason::Release)
        );
        // Ordered by number, not as text.
        assert_eq!(
            compare(&release("2.0.0-alpha.17"), &release("2.0.0-alpha.9")),
            Verdict::Restart(Reason::Release)
        );
    }

    #[test]
    fn a_daemon_on_a_later_release_of_the_channel_is_kept() {
        assert_eq!(
            compare(&release("2.0.0-beta.4"), &release("2.0.0-beta.5")),
            Verdict::Later
        );
    }

    #[test]
    fn a_daemon_on_another_channel_is_restarted_whichever_is_later() {
        for (cli, daemon) in [
            ("2.0.0-beta.4", "2.0.0-alpha.17"),
            ("2.0.0-alpha.17", "2.0.0-beta.4"),
            ("2.0.0-dev.120", "2.0.0-beta.4"),
            ("2.0.0-nightly.20261030", "2.0.0"),
        ] {
            assert_eq!(
                compare(&release(cli), &release(daemon)),
                Verdict::Restart(Reason::Release),
                "{cli} against {daemon}"
            );
        }
    }

    #[test]
    fn the_commit_a_release_was_built_from_does_not_count() {
        assert_eq!(
            compare(
                &release("2.0.0-dev.120+abc123"),
                &release("2.0.0-dev.120+def456")
            ),
            Verdict::Same
        );
    }

    #[test]
    fn a_version_that_does_not_parse_is_the_same_only_as_itself() {
        assert_eq!(compare(&release("weird"), &release("weird")), Verdict::Same);
        assert_eq!(
            compare(&release("2.0.0-beta.4"), &release("weird")),
            Verdict::Restart(Reason::Release)
        );
    }

    #[test]
    fn a_local_build_is_told_from_another_by_its_executable() {
        assert_eq!(compare(&local("a"), &local("a")), Verdict::Same);
        assert_eq!(
            compare(&local("rebuilt"), &local("a")),
            Verdict::Restart(Reason::Build)
        );
    }

    #[test]
    fn a_local_build_and_a_release_restart_each_other() {
        // A local build has no build number, so it would order before the
        // release it shares a version base with, and be kept out.
        let ci = release("2.0.0-dev.120+abc123");
        assert_eq!(compare(&local("a"), &ci), Verdict::Restart(Reason::Build));
        assert_eq!(compare(&ci, &local("a")), Verdict::Restart(Reason::Build));
        // A daemon from before it reported its executable says nothing.
        assert_eq!(
            compare(&local("a"), &release("2.0.0-dev")),
            Verdict::Restart(Reason::Build)
        );
    }

    #[test]
    fn a_daemon_on_other_locations_is_restarted_for_them() {
        let cli = using(
            release("2.0.0-beta.4"),
            "/tmp/a",
            "https://staging.example/",
        );
        let daemon = using(release("2.0.0-beta.4"), CONFIG, PLATFORM_API);
        assert_eq!(
            compare(&cli, &daemon),
            Verdict::Restart(Reason::Locations(vec![CONFIG_DIR, PLATFORM]))
        );
        assert_eq!(compare(&daemon, &daemon), Verdict::Same);
    }

    #[test]
    fn locations_are_told_apart_whatever_else_differs() {
        let cli = using(local("rebuilt"), "/tmp/a", PLATFORM_API);
        let daemon = using(local("a"), CONFIG, PLATFORM_API);
        // Another build is reason enough to restart, before account or state…
        assert_eq!(compare(&cli, &daemon), Verdict::Restart(Reason::Build));
        // …but a kept daemon on another account or other state is still one.
        assert_eq!(differing(&cli, &daemon), [CONFIG_DIR]);
        let same = using(local("rebuilt"), CONFIG, PLATFORM_API);
        assert!(differing(&same, &daemon).is_empty());
    }

    #[test]
    fn locations_are_compared_only_for_a_daemon_that_is_the_same_build() {
        let cli = using(release("2.0.0-beta.4"), "/tmp/a", PLATFORM_API);
        let daemon = using(release("2.0.0-beta.5"), CONFIG, PLATFORM_API);
        assert_eq!(compare(&cli, &daemon), Verdict::Later);
    }

    #[test]
    fn a_directory_is_the_one_however_it_is_written() {
        let daemon = using(release("2.0.0-beta.4"), CONFIG, PLATFORM_API);
        for written in [
            "/home/a/.config/encore/",
            "/home/a/.config//encore",
            "/home/a/./.config/encore",
            "/home/a/x/../.config/encore",
        ] {
            let cli = using(release("2.0.0-beta.4"), written, PLATFORM_API);
            assert_eq!(compare(&cli, &daemon), Verdict::Same, "{written}");
        }
        // A relative one is where it is from the working directory.
        let here = std::env::current_dir().unwrap().join("config");
        assert_eq!(
            using(release("2.0.0-beta.4"), "config", PLATFORM_API),
            using(
                release("2.0.0-beta.4"),
                here.to_str().unwrap(),
                PLATFORM_API
            ),
        );
    }

    #[test]
    fn what_only_one_resolves_is_told_apart() {
        let cli = using(release("2.0.0-beta.4"), CONFIG, PLATFORM_API);
        assert_eq!(differing(&cli, &release("2.0.0-beta.5")), LOCATIONS);
    }

    #[test]
    fn what_is_resolved_is_sent_as_a_digest() {
        // A directory as it resolves: absolute, which `CONFIG` is not on
        // Windows, where it lacks a drive.
        let config = std::env::temp_dir().join("config");
        let identity = using(
            release("2.0.0-beta.4"),
            config.to_str().unwrap(),
            PLATFORM_API,
        );
        assert_eq!(
            identity.locations.keys().collect::<Vec<_>>(),
            [PLATFORM, CONFIG_DIR, DATA_DIR]
        );
        assert_eq!(
            identity.locations[CONFIG_DIR],
            digest(config.as_os_str().as_encoded_bytes())
        );
        // What doesn't resolve is absent.
        assert!(locations(None, None, None).is_empty());
    }

    #[test]
    fn an_identity_survives_the_api() {
        let identity = using(local("a"), CONFIG, PLATFORM_API);
        assert_eq!(Identity::from(identity.to_response()), identity);
    }
}
