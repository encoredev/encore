//! Where installed components are kept.
//!
//! ```text
//! <data>/encore/components/
//!   postgres/
//!     19.1-700e94a36600/darwin-arm64/      the component's files, and .component.json
//!     postgis/
//!       3.6.1+19.1-700e94a36600/darwin-arm64/
//!   runtime/
//!     go/v2.0.0-beta.8/darwin-arm64/
//!   .downloads/                            archives being downloaded
//!   .locks/                                one lock file per component being installed
//! ```
//!
//! Directories follow names: a child's sits beside its parent's versions,
//! which works because a name starts with a letter and a version with a digit
//! (or `v`, for a release's tag, which no name segment ever is alone). An
//! installed directory is complete — it is only ever moved into place whole —
//! and never changed afterwards.
//!
//! The store is in the data directory rather than the cache: a Postgres
//! cluster depends on the build it was made with, and the system may empty a
//! cache. Components are removed explicitly (`encore component remove` and
//! `prune`).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::manifest::Entry;
use super::platform::Platform;

/// Overrides where the store is.
pub const DIR_ENV: &str = "ENCORE_COMPONENTS_DIR";

/// The file kept in each installed component's directory, saying what it is.
pub const METADATA_FILE: &str = ".component.json";

/// Touched when the component is used, at most once in [`USE_GRANULARITY`].
pub const LAST_USED_FILE: &str = ".last-used";

/// How often a component's last use is recorded.
const USE_GRANULARITY: Duration = Duration::from_secs(60 * 60);

/// The user's store of components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    root: PathBuf,
    /// Whether components are installed here: the user's store is; an
    /// installation's own `components/`, which a distribution package
    /// pre-fills, is only read.
    writable: bool,
}

/// What an installed component's [`METADATA_FILE`] says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    pub name: String,
    pub version: String,
    /// The version of the component it extends, for an extension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extends: Option<String>,
    pub platform: String,
    /// The SHA-256 of the archive it was unpacked from.
    pub sha256: String,
    /// The archive's size.
    pub size: u64,
    /// When it was installed, in seconds since the Unix epoch.
    pub installed: u64,
}

/// An installed component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub metadata: Metadata,
    pub dir: PathBuf,
    /// Whether it is in an installation's read-only store.
    pub system: bool,
}

impl Installed {
    /// When it was last used, or installed if never since.
    pub fn last_used(&self) -> SystemTime {
        std::fs::metadata(self.dir.join(LAST_USED_FILE))
            .and_then(|m| m.modified())
            .unwrap_or_else(|_| UNIX_EPOCH + Duration::from_secs(self.metadata.installed))
    }

    /// Records that it was used now. Cheap enough to call on every use: it
    /// writes at most once an hour.
    pub fn touch(&self) {
        if self.system {
            return;
        }
        let path = self.dir.join(LAST_USED_FILE);
        let recent = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|ago| ago < USE_GRANULARITY);
        if !recent {
            let _ = std::fs::File::create(&path);
        }
    }

    /// How much space it takes on disk.
    pub fn disk_size(&self) -> u64 {
        dir_size(&self.dir)
    }
}

impl Store {
    /// The user's store: `ENCORE_COMPONENTS_DIR`, else `components.dir` in the
    /// user's settings, else `components` in Encore's data directory (see
    /// [`crate::paths::data_dir`]).
    pub fn user() -> Option<Store> {
        let root = crate::devenv::var(DIR_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                crate::settings::ResolvedSettings::for_user()
                    .ok()?
                    .get::<String>("components.dir")
                    .ok()
                    .filter(|d| !d.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| crate::paths::data_dir().map(|d| d.join("components")))?;
        Some(Store {
            root,
            writable: true,
        })
    }

    /// The store at `root`, written to.
    pub fn at(root: impl Into<PathBuf>) -> Store {
        Store {
            root: root.into(),
            writable: true,
        }
    }

    /// The installation's own store, `components/` in it, which a
    /// distribution package or an offline bundle pre-fills. Only read.
    pub fn system() -> Option<Store> {
        let root = crate::toolchain::installation_dir()?.join("components");
        root.is_dir().then_some(Store {
            root,
            writable: false,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Where `entry` for `platform` is, or would be, installed.
    pub fn dir(&self, entry: &Entry, platform: Platform) -> PathBuf {
        self.dir_of(entry.name.as_str(), &entry.dir_version(), platform)
    }

    fn dir_of(&self, name: &str, dir_version: &str, platform: Platform) -> PathBuf {
        let mut dir = self.root.clone();
        for segment in name.split('/') {
            dir.push(segment);
        }
        dir.join(dir_version).join(platform.to_string())
    }

    /// Where archives are downloaded to before they are unpacked.
    pub fn downloads(&self) -> PathBuf {
        self.root.join(".downloads")
    }

    /// Where the lock files of installs in progress are.
    pub fn locks(&self) -> PathBuf {
        self.root.join(".locks")
    }

    /// Where release manifests, once downloaded, are kept.
    pub fn release_manifests(&self) -> PathBuf {
        self.root.join(".releases")
    }

    /// `entry` for `platform`, if it is installed here.
    pub fn installed(&self, entry: &Entry, platform: Platform) -> Option<Installed> {
        self.read(&self.dir(entry, platform))
    }

    fn read(&self, dir: &Path) -> Option<Installed> {
        let text = std::fs::read_to_string(dir.join(METADATA_FILE)).ok()?;
        let metadata: Metadata = serde_json::from_str(&text).ok()?;
        Some(Installed {
            metadata,
            dir: dir.to_path_buf(),
            system: !self.writable,
        })
    }

    /// Everything installed here, of any version and platform.
    pub fn list(&self) -> Vec<Installed> {
        let mut found = Vec::new();
        self.walk(&self.root, 0, &mut found);
        found.sort_by(|a, b| {
            (&a.metadata.name, &a.metadata.version, &a.metadata.platform).cmp(&(
                &b.metadata.name,
                &b.metadata.version,
                &b.metadata.platform,
            ))
        });
        found
    }

    fn walk(&self, dir: &Path, depth: usize, found: &mut Vec<Installed>) {
        // Names are a few segments deep; a version and a platform below that.
        if depth > 8 {
            return;
        }
        if let Some(installed) = self.read(dir) {
            found.push(installed);
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                self.walk(&entry.path(), depth + 1, found);
            }
        }
    }
}

/// Where `entry` for `platform` is installed: in the installation's own store,
/// or in the user's. Records the use.
pub fn locate(entry: &Entry, platform: Platform) -> Option<Installed> {
    let found = Store::system()
        .and_then(|s| s.installed(entry, platform))
        .or_else(|| Store::user()?.installed(entry, platform))?;
    found.touch();
    Some(found)
}

/// Writes `metadata` into `dir`, the directory a component is being unpacked
/// into before it is moved into place.
pub fn write_metadata(dir: &Path, metadata: &Metadata) -> std::io::Result<()> {
    let json = serde_json::to_string_pretty(metadata).expect("metadata serializes");
    std::fs::write(dir.join(METADATA_FILE), json)
}

/// Seconds since the Unix epoch, now.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(t) if t.is_dir() => dir_size(&entry.path()),
            Ok(t) if t.is_file() => entry.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::Manifest;

    fn manifest() -> Manifest {
        Manifest::parse_pins(
            r#"
            [postgres]
            version = "19.1-abc"
            [postgres.artifacts]
            darwin-arm64 = { sha256 = "aa", size = 10 }
            [postgres.postgis]
            version = "3.6.1"
            [postgres.postgis.artifacts]
            darwin-arm64 = { sha256 = "bb", size = 10 }
            "#,
        )
        .unwrap()
    }

    #[test]
    fn directories_follow_names_and_extensions_carry_their_parent_build() {
        let store = Store::at("/s");
        let manifest = manifest();
        let p: Platform = "darwin-arm64".parse().unwrap();
        assert_eq!(
            store.dir(manifest.get("postgres").unwrap(), p),
            Path::new("/s/postgres/19.1-abc/darwin-arm64")
        );
        assert_eq!(
            store.dir(manifest.get("postgres/postgis").unwrap(), p),
            Path::new("/s/postgres/postgis/3.6.1+19.1-abc/darwin-arm64")
        );
    }

    #[test]
    fn installed_components_are_found_by_their_metadata() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path());
        let manifest = manifest();
        let p: Platform = "darwin-arm64".parse().unwrap();
        let postgres = manifest.get("postgres").unwrap();
        let postgis = manifest.get("postgres/postgis").unwrap();
        assert!(store.installed(postgres, p).is_none());

        for entry in [postgres, postgis] {
            let dir = store.dir(entry, p);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("file"), "12345").unwrap();
            write_metadata(
                &dir,
                &Metadata {
                    name: entry.name.to_string(),
                    version: entry.version.clone(),
                    extends: entry.extends.clone(),
                    platform: p.to_string(),
                    sha256: "aa".into(),
                    size: 10,
                    installed: 1,
                },
            )
            .unwrap();
        }
        // A directory being unpacked isn't listed.
        std::fs::create_dir_all(root.path().join(".downloads/x")).unwrap();

        let installed = store.installed(postgres, p).unwrap();
        assert!(installed.disk_size() >= 5);
        assert_eq!(
            installed.last_used(),
            UNIX_EPOCH + Duration::from_secs(1),
            "never used: its install time"
        );
        installed.touch();
        assert!(installed.last_used() > UNIX_EPOCH + Duration::from_secs(1));

        let names: Vec<_> = store.list().into_iter().map(|i| i.metadata.name).collect();
        assert_eq!(names, ["postgres", "postgres/postgis"]);
    }
}
