//! Path discovery for Encore's tooling: where an app begins, and where the
//! user's own Encore state lives.
//!
//! The app root is the directory containing the `encore.app.json` manifest;
//! see [`find_app_root`]. The walk is the Go CLI's `cmdutil.FindAppRootFromDir`
//! with a different file name: an Encore v1 app's `encore.app` stops it with an
//! error, so the two CLIs never claim the same app.
//!
//! # Encore's own directories
//!
//! Everything Encore keeps for itself on a machine, as opposed to in an app,
//! is found through the resolvers here, so that one variable can move all of
//! it. By default each is a directory of the platform's (as the [`dirs`] crate
//! finds them: the XDG directories on Linux, `~/Library` on macOS, the Known
//! Folders on Windows):
//!
//! | Resolver            | Holds                                     | Default             |
//! |---------------------|-------------------------------------------|---------------------|
//! | [`cache_dir`]       | the daemon's socket and log, run state    | `<cache>/encore`    |
//! | [`data_dir`]        | `encore run`'s databases, components      | `<data>/encore`     |
//! | [`config_dir`]      | credentials, the daemon's database        | `<config>/<channel>`|
//! | [`settings_dir`]    | `settings.toml` and `settings.d`          | `<config>/encore`   |
//! | [`encore_home_dir`] | the migration's worktrees                 | `~/.encore`         |
//!
//! `<channel>` is `encore` unless the build names another for its release
//! channel (`CONFIG_DIR_NAME`); the others are `encore` on every channel.
//!
//! `ENCORE_HOME`, when set, roots all of them instead:
//!
//! ```text
//! $ENCORE_HOME/            encore_home_dir
//! $ENCORE_HOME/cache/      cache_dir
//! $ENCORE_HOME/data/       data_dir
//! $ENCORE_HOME/config/     config_dir and settings_dir
//! ```
//!
//! It is for running an Encore of its own beside the developer's (a test's
//! daemon, say), on every OS: on Windows the platform directories come from
//! the Known Folder API, which no environment variable moves, so setting
//! `HOME` or the XDG variables, which do elsewhere, does nothing there. A
//! daemon is found by its socket in [`cache_dir`], so a CLI with an
//! `ENCORE_HOME` of its own talks to a daemon of its own.
//!
//! Two variables still win over it, for what they name: `ENCORE_CONFIG_DIR`
//! over [`config_dir`], and `ENCORE_SETTINGS` over the settings files (see
//! [`crate::settings::SettingsEnv`]). Narrower ones, such as
//! `ENCORE_COMPONENTS_DIR` or `ENCORE_DAEMON_LOG_PATH`, win as they always
//! have. An empty `ENCORE_HOME` counts as unset. It is used as it is written,
//! so it should be absolute: a relative one names another directory in each
//! process that resolves it from a different working directory, and the
//! processes an app runs in do.
//!
//! The Go CLI knows nothing of `ENCORE_HOME`. It shares [`config_dir`] with
//! this one, so to keep the two together under it, set `ENCORE_CONFIG_DIR` as
//! well.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::manifest::AppManifest;

/// An error encountered while locating the Encore app root.
#[derive(Debug, thiserror::Error)]
pub enum RootError {
    #[error("no encore.app.json found in {start} or any parent directory")]
    NoEncoreApp { start: String },
    #[error("encore.app.json at {path} is a directory, not a file")]
    EncoreAppIsDir { path: String },
    /// The nearest manifest is an `encore.app`: an Encore v1 app's, or an
    /// Encore v2 app's from before the manifest was renamed. It wins over an
    /// `encore.app.json` beside it (`beside`), so an Encore v1 app is never
    /// taken for an Encore v2 one.
    #[error("{}", legacy_message(.path, *.beside))]
    LegacyManifest { path: String, beside: bool },
    #[error("walking from {start}: {source}")]
    Io {
        start: String,
        #[source]
        source: std::io::Error,
    },
}

/// The message of [`RootError::LegacyManifest`].
fn legacy_message(path: &str, beside: bool) -> String {
    if beside {
        format!(
            "{path} marks an Encore v1 app, and it takes precedence over the \
             encore.app.json beside it"
        )
    } else {
        format!("{path} marks an Encore v1 app; an Encore v2 app's manifest is encore.app.json")
    }
}

/// `path` made absolute with every symlink resolved, as
/// [`std::fs::canonicalize`] makes it, but spelled as other programs spell it.
///
/// On Windows, `std::fs::canonicalize` returns a verbatim path
/// (`\\?\C:\…`), in which Windows takes every character as written: a `/`
/// is no separator there, so a path joined onto one with `/`, as a Go
/// package's files are onto its directory, names no file. This returns the
/// usual `C:\…` instead, unless only the verbatim spelling names the file (a
/// path too long for the other, say). Elsewhere it is
/// `std::fs::canonicalize`.
pub fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    dunce::canonicalize(path)
}

/// `path` with `.` and `..` components resolved lexically, so that a `../lib`
/// written in a manifest compares equal to the directory it names. Symlinks are
/// left alone: tooling keys files by the paths it walks, not by real paths.
/// A `..` above a relative path's start is kept.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                let above_start = matches!(
                    out.components().next_back(),
                    None | Some(std::path::Component::ParentDir)
                );
                if above_start {
                    out.push("..");
                } else {
                    out.pop();
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Finds the Encore app root by looking for an `encore.app.json` file in
/// `start` and then each parent directory up to the filesystem root.
///
/// The walk stops at the first directory holding either manifest. One holding
/// an `encore.app` file is refused with [`RootError::LegacyManifest`], whether
/// or not an `encore.app.json` sits beside it.
///
/// Returns the absolute app root and the relative path from the app root to
/// `start` (`.` when `start` is itself the root).
pub fn find_app_root(start: &Path) -> Result<(PathBuf, PathBuf), RootError> {
    let io_err = |source| RootError::Io {
        start: start.display().to_string(),
        source,
    };
    let mut dir = start.to_path_buf();
    let mut rel = PathBuf::from(".");
    loop {
        let candidate = dir.join(AppManifest::RELATIVE_PATH);
        let legacy = dir.join(AppManifest::LEGACY_RELATIVE_PATH);
        // Only a file counts as the legacy manifest: a directory that happens
        // to be called `encore.app` marks nothing.
        match std::fs::metadata(&legacy) {
            Ok(metadata) if metadata.is_file() => {
                let beside = match std::fs::symlink_metadata(&candidate) {
                    Ok(_) => true,
                    Err(err) if err.kind() == ErrorKind::NotFound => false,
                    Err(err) => return Err(io_err(err)),
                };
                return Err(RootError::LegacyManifest {
                    path: legacy.display().to_string(),
                    beside,
                });
            }
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(io_err(err)),
        }
        match std::fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_dir() => {
                return Err(RootError::EncoreAppIsDir {
                    path: candidate.display().to_string(),
                });
            }
            Ok(_) => return Ok((dir, rel)),
            Err(err) if err.kind() == ErrorKind::NotFound => match dir.parent() {
                Some(parent) => {
                    if let Some(base) = dir.file_name() {
                        rel = Path::new(base).join(&rel);
                    }
                    dir = parent.to_path_buf();
                }
                None => {
                    return Err(RootError::NoEncoreApp {
                        start: start.display().to_string(),
                    });
                }
            },
            Err(err) => return Err(io_err(err)),
        }
    }
}

/// Whether `dir` is itself an app root: it holds an `encore.app.json` file
/// and no `encore.app` file, which [`find_app_root`] would refuse it for.
pub fn is_app_root(dir: &Path) -> bool {
    dir.join(AppManifest::RELATIVE_PATH).is_file()
        && !dir.join(AppManifest::LEGACY_RELATIVE_PATH).is_file()
}

/// The name of Encore's directory inside the platform config directory.
///
/// Release builds of the Go CLI override this per release channel (`encore`,
/// `encore-beta`, `encore-nightly`, `encore-develop`) via linker flags, so a
/// nightly does not share credentials or the daemon database with a stable
/// install. `$ENCORE_CONFIG_DIR_NAME` at *build* time is the equivalent hook
/// here; unset, we behave as a GA build and share state with a stable Go CLI.
const CONFIG_DIR_NAME: &str = match option_env!("ENCORE_CONFIG_DIR_NAME") {
    Some(name) => name,
    None => "encore",
};

/// The platform default for the user's config directory could not be determined.
#[derive(Debug, thiserror::Error)]
#[error(
    "could not determine the user config directory; set ENCORE_HOME or ENCORE_CONFIG_DIR to choose one explicitly"
)]
pub struct NoConfigDir;

/// The variable that roots all of Encore's own directories: see the
/// [module docs](self).
const HOME_ENV: &str = "ENCORE_HOME";

/// The value of `$ENCORE_HOME`, if it is set and not empty.
fn home_override() -> Option<OsString> {
    std::env::var_os(HOME_ENV).filter(|home| !home.is_empty())
}

/// Encore's directory in the user's home: `$ENCORE_HOME` when set, and
/// otherwise `~/.encore`.
///
/// It is for state that wants a short path with no space in it, which the
/// platform directories don't promise (macOS's data directory is
/// `~/Library/Application Support`). `None` when there is no override and
/// no home directory.
pub fn encore_home_dir() -> Option<PathBuf> {
    resolve_encore_home_dir(home_override(), dirs::home_dir)
}

/// Where Encore keeps what it can make again: `$ENCORE_HOME/cache` when
/// `ENCORE_HOME` is set, and otherwise `encore` in the platform cache
/// directory. The daemon's socket is here, so a CLI and the daemon it talks
/// to agree on it by construction.
///
/// `None` when there is no override and no platform cache directory.
pub fn cache_dir() -> Option<PathBuf> {
    resolve_dir(home_override(), "cache", dirs::cache_dir)
}

/// Where Encore keeps what it cannot make again, such as the clusters of
/// `encore run`'s databases: `$ENCORE_HOME/data` when `ENCORE_HOME` is set, and
/// otherwise `encore` in the platform data directory.
///
/// `None` when there is no override and no platform data directory.
pub fn data_dir() -> Option<PathBuf> {
    resolve_dir(home_override(), "data", dirs::data_dir)
}

/// The directory of the user's settings files (`settings.toml` and
/// `settings.d`): `$ENCORE_HOME/config` when `ENCORE_HOME` is set, and
/// otherwise `encore` in the platform config directory.
///
/// Unlike [`config_dir`], neither `$ENCORE_CONFIG_DIR` nor the release
/// channel moves it; see there for why.
pub fn settings_dir() -> Option<PathBuf> {
    resolve_dir(home_override(), "config", dirs::config_dir)
}

/// The decision behind [`cache_dir`], [`data_dir`] and [`settings_dir`]:
/// `under_home` in `home` when it is set, and otherwise `encore` in what
/// `platform_dir` finds, which is only looked for then.
fn resolve_dir(
    home: Option<OsString>,
    under_home: &str,
    platform_dir: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    match home {
        Some(home) => Some(PathBuf::from(home).join(under_home)),
        None => platform_dir().map(|dir| dir.join("encore")),
    }
}

/// The decision behind [`encore_home_dir`].
fn resolve_encore_home_dir(
    home: Option<OsString>,
    user_home: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    match home {
        Some(home) => Some(PathBuf::from(home)),
        None => user_home().map(|dir| dir.join(".encore")),
    }
}

/// The directory holding Encore's user-level durable state.
///
/// This is where the credential file (`.auth_token`) and the daemon's
/// management database (`encore.db`) live. Both are shared with the legacy Go
/// CLI, so this must resolve to the same directory that CLI's `conf.Dir` does:
/// `$ENCORE_CONFIG_DIR` when set, and otherwise the platform config directory
/// with an `encore` subdirectory (`CONFIG_DIR_NAME`, which a release channel
/// may change). An empty value counts as unset, as it does elsewhere in Encore's
/// environment. Below `$ENCORE_CONFIG_DIR`, `$ENCORE_HOME` moves it to
/// `$ENCORE_HOME/config`, whatever the channel; the Go CLI doesn't know that
/// variable (see the [module docs](self)).
///
/// Note that `settings.toml` is deliberately *not* resolved through here, but
/// through [`settings_dir`]. The Go CLI reads its user settings relative to
/// `$XDG_CONFIG_HOME` rather than `$ENCORE_CONFIG_DIR` (see
/// `internal/userconfig`), and [`crate::settings::SettingsEnv`] matches it.
/// The two variables address different things and making this one govern
/// settings would silently move a user's settings file.
pub fn config_dir() -> Result<PathBuf, NoConfigDir> {
    resolve_config_dir(
        std::env::var_os("ENCORE_CONFIG_DIR"),
        home_override(),
        dirs::config_dir,
    )
}

/// The decision behind [`config_dir`], separated from the process environment
/// so it can be tested without mutating globals. `home` is `$ENCORE_HOME`, set
/// and not empty.
fn resolve_config_dir(
    override_dir: Option<OsString>,
    home: Option<OsString>,
    platform_dir: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, NoConfigDir> {
    match (override_dir, home) {
        (Some(dir), _) if !dir.is_empty() => Ok(PathBuf::from(dir)),
        (_, Some(home)) => Ok(PathBuf::from(home).join("config")),
        _ => platform_dir()
            .map(|dir| dir.join(CONFIG_DIR_NAME))
            .ok_or(NoConfigDir),
    }
}

#[cfg(test)]
mod normalize_tests {
    use super::normalize;
    use std::path::{Path, PathBuf};

    #[test]
    fn resolves_dot_components_lexically() {
        assert_eq!(
            normalize(Path::new("/src/app/../lib")),
            PathBuf::from("/src/lib")
        );
        assert_eq!(
            normalize(Path::new("/src/./app/")),
            PathBuf::from("/src/app")
        );
        // The root has no parent to go up to.
        assert_eq!(normalize(Path::new("/../x")), PathBuf::from("/x"));
        // A relative path keeps what it cannot resolve.
        assert_eq!(
            normalize(Path::new("../a/../../b")),
            PathBuf::from("../../b")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_app_root_walking_up() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let nested = root.join("services").join("api");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(root.join(AppManifest::RELATIVE_PATH), "{}").unwrap();

        let (app_root, rel) = find_app_root(&nested).unwrap();
        assert_eq!(app_root, root);
        assert_eq!(rel, Path::new("services").join("api"));
    }

    #[test]
    fn errors_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let err = find_app_root(tmp.path()).unwrap_err();
        assert!(matches!(err, RootError::NoEncoreApp { .. }));
    }

    #[test]
    fn errors_when_encore_app_json_is_a_dir() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(AppManifest::RELATIVE_PATH)).unwrap();
        let err = find_app_root(tmp.path()).unwrap_err();
        assert!(matches!(err, RootError::EncoreAppIsDir { .. }));
    }

    /// An `encore.app` is an Encore v1 app's manifest (or a v2 app's from
    /// before the rename), so the walk stops there with an error rather than
    /// passing it by to an `encore.app.json` further up.
    #[test]
    fn refuses_a_legacy_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let v1 = root.join("legacy");
        std::fs::create_dir_all(v1.join("svc")).unwrap();
        std::fs::write(root.join(AppManifest::RELATIVE_PATH), "{}").unwrap();
        std::fs::write(v1.join(AppManifest::LEGACY_RELATIVE_PATH), "{}").unwrap();

        let err = find_app_root(&v1.join("svc")).unwrap_err();
        let RootError::LegacyManifest { path, beside } = &err else {
            panic!("expected LegacyManifest, got {err:?}");
        };
        assert_eq!(Path::new(path), v1.join(AppManifest::LEGACY_RELATIVE_PATH));
        assert!(!beside);
        assert!(err.to_string().contains("marks an Encore v1 app"), "{err}");
    }

    /// Both manifests in one directory: `encore.app` wins, so an Encore v1 app
    /// that also has an `encore.app.json` is never taken for an Encore v2 one.
    #[test]
    fn the_legacy_manifest_wins_over_one_beside_it() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(AppManifest::RELATIVE_PATH), "{}").unwrap();
        std::fs::write(tmp.path().join(AppManifest::LEGACY_RELATIVE_PATH), "{}").unwrap();

        let err = find_app_root(tmp.path()).unwrap_err();
        assert!(
            matches!(err, RootError::LegacyManifest { beside: true, .. }),
            "{err:?}"
        );
        assert!(err.to_string().contains("takes precedence"), "{err}");
    }

    #[test]
    fn is_app_root_agrees_with_find_app_root() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!is_app_root(tmp.path()));
        std::fs::write(tmp.path().join(AppManifest::RELATIVE_PATH), "{}").unwrap();
        assert!(is_app_root(tmp.path()));
        std::fs::write(tmp.path().join(AppManifest::LEGACY_RELATIVE_PATH), "{}").unwrap();
        assert!(!is_app_root(tmp.path()));
    }

    /// A directory called `encore.app` is not a manifest of either kind.
    #[test]
    fn a_directory_named_like_the_legacy_manifest_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(AppManifest::LEGACY_RELATIVE_PATH)).unwrap();
        std::fs::write(tmp.path().join(AppManifest::RELATIVE_PATH), "{}").unwrap();

        let (root, rel) = find_app_root(tmp.path()).unwrap();
        assert_eq!(root, tmp.path());
        assert_eq!(rel, Path::new("."));
    }
}

#[cfg(test)]
mod config_dir_tests {
    use super::*;

    // The resolvers are tested through their `resolve_*` decisions, which take
    // the environment as arguments: setting a variable would reach every test
    // running beside these on other threads.

    fn platform() -> Option<PathBuf> {
        Some(PathBuf::from("/home/dev/.config"))
    }

    #[test]
    fn defaults_to_an_encore_subdirectory_of_the_platform_config_dir() {
        let resolved = resolve_config_dir(None, None, platform).unwrap();
        assert_eq!(
            resolved,
            Path::new("/home/dev/.config").join(CONFIG_DIR_NAME)
        );
    }

    #[test]
    fn an_override_is_used_verbatim() {
        // No `encore` component is appended: the override names the directory
        // itself, matching the Go CLI's `conf.Dir`.
        let resolved =
            resolve_config_dir(Some(OsString::from("/tmp/encore-test")), None, platform).unwrap();
        assert_eq!(resolved, Path::new("/tmp/encore-test"));
    }

    #[test]
    fn an_empty_override_counts_as_unset() {
        let resolved = resolve_config_dir(Some(OsString::new()), None, platform).unwrap();
        assert_eq!(
            resolved,
            Path::new("/home/dev/.config").join(CONFIG_DIR_NAME)
        );
    }

    #[test]
    fn errors_when_there_is_no_override_and_no_platform_default() {
        assert!(resolve_config_dir(None, None, || None).is_err());
    }

    /// `ENCORE_HOME` moves it to `config` under it, whatever the channel's
    /// directory name, and without looking for the platform's.
    #[test]
    fn encore_home_roots_it() {
        let resolved = resolve_config_dir(None, Some(OsString::from("/tmp/eh")), || {
            panic!("the platform directory is not needed")
        })
        .unwrap();
        assert_eq!(resolved, Path::new("/tmp/eh").join("config"));
    }

    #[test]
    fn encore_config_dir_wins_over_encore_home() {
        let resolved = resolve_config_dir(
            Some(OsString::from("/tmp/config")),
            Some(OsString::from("/tmp/eh")),
            platform,
        )
        .unwrap();
        assert_eq!(resolved, Path::new("/tmp/config"));
    }

    /// An empty `ENCORE_CONFIG_DIR` gives way to `ENCORE_HOME`, not to the
    /// platform's directory.
    #[test]
    fn an_empty_override_gives_way_to_encore_home() {
        let resolved = resolve_config_dir(
            Some(OsString::new()),
            Some(OsString::from("/tmp/eh")),
            platform,
        )
        .unwrap();
        assert_eq!(resolved, Path::new("/tmp/eh").join("config"));
    }
}

#[cfg(test)]
mod encore_home_tests {
    use super::*;

    fn platform(dir: &'static str) -> impl FnOnce() -> Option<PathBuf> {
        move || Some(PathBuf::from(dir))
    }

    fn unused() -> Option<PathBuf> {
        panic!("the platform directory is not needed under ENCORE_HOME")
    }

    #[test]
    fn unset_each_is_encore_in_the_platform_directory() {
        assert_eq!(
            resolve_dir(None, "cache", platform("/home/dev/.cache")),
            Some(Path::new("/home/dev/.cache").join("encore"))
        );
        assert_eq!(
            resolve_dir(None, "data", platform("/home/dev/.local/share")),
            Some(Path::new("/home/dev/.local/share").join("encore"))
        );
        assert_eq!(
            resolve_dir(None, "config", platform("/home/dev/.config")),
            Some(Path::new("/home/dev/.config").join("encore"))
        );
        assert_eq!(
            resolve_encore_home_dir(None, platform("/home/dev")),
            Some(Path::new("/home/dev").join(".encore"))
        );
    }

    #[test]
    fn unset_and_no_platform_directory_is_none() {
        assert_eq!(resolve_dir(None, "cache", || None), None);
        assert_eq!(resolve_encore_home_dir(None, || None), None);
    }

    #[test]
    fn set_it_roots_each() {
        let home = || Some(OsString::from("/tmp/eh"));
        assert_eq!(
            resolve_dir(home(), "cache", unused),
            Some(Path::new("/tmp/eh").join("cache"))
        );
        assert_eq!(
            resolve_dir(home(), "data", unused),
            Some(Path::new("/tmp/eh").join("data"))
        );
        assert_eq!(
            resolve_encore_home_dir(home(), unused),
            Some(PathBuf::from("/tmp/eh"))
        );
    }

    /// The settings directory and the config directory are one under
    /// `ENCORE_HOME`, as they are by default on a stable build.
    #[test]
    fn settings_and_config_share_a_directory_under_it() {
        let home = || Some(OsString::from("/tmp/eh"));
        assert_eq!(
            resolve_dir(home(), "config", unused),
            resolve_config_dir(None, home(), unused).ok()
        );
    }
}
