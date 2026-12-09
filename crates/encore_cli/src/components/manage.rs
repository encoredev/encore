//! Removing and pruning installed components.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use encore_lib::components::{Installed, Manifest, Platform, Spec, Store};

/// How long a component nothing else needs is kept after its last use, unless
/// `components.keep-unused-days` says otherwise: long enough for another
/// installed CLI (an alpha beside a beta) that uses it to keep it.
pub const DEFAULT_KEEP_UNUSED_DAYS: u64 = 30;

/// The Postgres builds database clusters run on: each build's version, and
/// the clusters on it ("myapp/default (run)").
pub fn clusters_on_builds() -> BTreeMap<String, Vec<String>> {
    let mut found = BTreeMap::new();
    let roots = [
        (encore_lib::paths::data_dir(), false),
        (encore_lib::paths::cache_dir(), true),
    ];
    for (root, ephemeral) in roots {
        let Some(root) = root.map(|r| r.join("postgres")) else {
            continue;
        };
        clusters_under(&root, ephemeral, &mut found);
    }
    found
}

/// Reads the `build` file of each cluster under `root`: `<app>/<namespace>/`
/// for run clusters, `<app>/<namespace>/<type>/` for the others.
fn clusters_under(root: &Path, ephemeral: bool, found: &mut BTreeMap<String, Vec<String>>) {
    for app in read_dirs(root) {
        for namespace in read_dirs(&app) {
            let label =
                |kind: &str| format!("{}/{} ({kind})", file_name(&app), file_name(&namespace));
            let mut record = |dir: &Path, kind: &str| {
                if let Ok(build) = std::fs::read_to_string(dir.join("build")) {
                    found
                        .entry(build.trim().to_string())
                        .or_default()
                        .push(label(kind));
                }
            };
            if ephemeral {
                for typ in read_dirs(&namespace) {
                    record(&typ, &file_name(&typ));
                }
            } else {
                record(&namespace, "run");
            }
        }
    }
}

fn read_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The clusters running on `installed`: on it, for a Postgres build, or on the
/// build it extends, for one of its extensions, which those clusters load.
pub fn users_of<'a>(
    installed: &Installed,
    clusters: &'a BTreeMap<String, Vec<String>>,
) -> &'a [String] {
    let m = &installed.metadata;
    let build = if m.name == "postgres" {
        Some(&m.version)
    } else if m.name.starts_with("postgres/") {
        m.extends.as_ref()
    } else {
        None
    };
    build
        .and_then(|build| clusters.get(build))
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// What `rm` did.
#[derive(Debug, Default)]
pub struct Removal {
    pub removed: Vec<Installed>,
    pub refused: Vec<(Installed, String)>,
}

/// Removes what `specs` select from `store`: each a name or prefix, with an
/// optional version. A component's extensions built for a removed version go
/// with it.
pub fn remove(store: &Store, specs: &[Spec], platform: Option<Platform>, force: bool) -> Removal {
    remove_with(store, specs, platform, force, &clusters_on_builds())
}

/// [`remove`], with the clusters on each Postgres build given.
fn remove_with(
    store: &Store,
    specs: &[Spec],
    platform: Option<Platform>,
    force: bool,
    clusters: &BTreeMap<String, Vec<String>>,
) -> Removal {
    let installed = store.list();
    let selected = |i: &Installed| {
        specs.iter().any(|spec| {
            let name_matches = i
                .metadata
                .name
                .parse::<encore_lib::components::Name>()
                .is_ok_and(|n| n.is_under(&spec.name));
            let version_matches = spec
                .version
                .as_ref()
                .is_none_or(|v| *v == i.metadata.version);
            name_matches && version_matches
        }) && platform.is_none_or(|p| p.to_string() == i.metadata.platform)
    };

    let mut removal = Removal::default();
    let mut chosen: Vec<&Installed> = installed.iter().filter(|i| selected(i)).collect();
    // An extension built for a version being removed goes with it.
    for parent in chosen.clone() {
        for child in &installed {
            let extends_it = child.metadata.extends.as_deref() == Some(&parent.metadata.version)
                && child.metadata.platform == parent.metadata.platform
                && child
                    .metadata
                    .name
                    .strip_prefix(&parent.metadata.name)
                    .is_some_and(|rest| rest.starts_with('/'));
            if extends_it && !chosen.iter().any(|c| c.dir == child.dir) {
                chosen.push(child);
            }
        }
    }

    for item in chosen {
        let users = users_of(item, clusters);
        if !users.is_empty() && !force {
            removal.refused.push((
                item.clone(),
                format!(
                    "used by database clusters: {} (remove them first, or pass --force)",
                    users.join(", ")
                ),
            ));
            continue;
        }
        match remove_dir(store.root(), &item.dir) {
            Ok(()) => removal.removed.push(item.clone()),
            Err(err) => removal.refused.push((item.clone(), err.to_string())),
        }
    }
    removal
}

/// What nothing needs in `store`: no version `manifest` uses, no cluster runs
/// on, and none used within `keep` (unless `keep` is `None`).
pub fn prunable(store: &Store, manifest: &Manifest, keep: Option<Duration>) -> Vec<Installed> {
    let clusters = clusters_on_builds();
    let installed = store.list();
    let current = |i: &Installed| {
        manifest
            .get(&i.metadata.name)
            .is_some_and(|e| e.version == i.metadata.version)
    };
    let kept: Vec<&Installed> = installed
        .iter()
        .filter(|i| {
            current(i)
                || !users_of(i, &clusters).is_empty()
                || keep.is_some_and(|keep| {
                    i.last_used()
                        .elapsed()
                        .map(|ago| ago < keep)
                        .unwrap_or(true)
                })
        })
        .collect();
    installed
        .iter()
        .filter(|i| !kept.iter().any(|k| k.dir == i.dir))
        // An extension stays while the build it extends does.
        .filter(|i| {
            !kept.iter().any(|k| {
                i.metadata.extends.as_deref() == Some(&k.metadata.version)
                    && i.metadata.platform == k.metadata.platform
                    && i.metadata
                        .name
                        .starts_with(&format!("{}/", k.metadata.name))
            })
        })
        .cloned()
        .collect()
}

/// The components installed at some version, for some platform, whose
/// version this CLI uses isn't installed for it: what an upgrade of Encore
/// left behind, to install the new version of before something waits on it.
/// A release component of a development build has nothing to install, and is
/// left out.
pub fn outdated(installer: &super::Installer) -> Vec<(String, Platform)> {
    let Some(store) = installer.store() else {
        return Vec::new();
    };
    let manifest = installer.manifest();
    let mut found: Vec<(String, Platform)> = Vec::new();
    for installed in store.list() {
        let m = &installed.metadata;
        let (Some(entry), Ok(platform)) = (manifest.get(&m.name), m.platform.parse::<Platform>())
        else {
            continue;
        };
        if entry.version == encore_lib::components::DEV_VERSION
            || !entry.supports(platform)
            || installer.installed(entry, platform).is_some()
        {
            continue;
        }
        let key = (m.name.clone(), platform);
        if !found.contains(&key) {
            found.push(key);
        }
    }
    found
}

/// How often the daemon prunes the store.
pub const PRUNE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// The file whose modification time says when the store was last pruned.
const PRUNED_FILE: &str = ".pruned";

/// Whether the store was pruned within [`PRUNE_EVERY`]; if not, records that
/// it is being pruned now, so that two daemons don't both do it.
pub fn prune_due(store: &Store) -> bool {
    let path = store.root().join(PRUNED_FILE);
    let recent = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|ago| ago < PRUNE_EVERY);
    if recent || std::fs::create_dir_all(store.root()).is_err() {
        return false;
    }
    std::fs::File::create(&path).is_ok()
}

/// Removes what nothing needs; returns it and the space it took.
pub fn prune(
    store: &Store,
    manifest: &Manifest,
    keep: Option<std::time::Duration>,
    dry_run: bool,
) -> (Vec<Installed>, u64) {
    let mut removed = Vec::new();
    let mut freed = 0;
    for installed in prunable(store, manifest, keep) {
        let size = installed.disk_size();
        if !dry_run && remove_dir(store.root(), &installed.dir).is_err() {
            continue;
        }
        freed += size;
        removed.push(installed);
    }
    (removed, freed)
}

/// `components.keep-unused-days`, as a duration.
pub fn keep_unused() -> Duration {
    let days = encore_lib::settings::ResolvedSettings::for_user()
        .ok()
        .and_then(|s| s.get::<u64>("components.keep-unused-days").ok())
        .unwrap_or(DEFAULT_KEEP_UNUSED_DAYS);
    Duration::from_secs(days * 24 * 60 * 60)
}

/// Removes an installed component's directory, in the store at `root`: first
/// moved aside, so a reader never sees one half removed.
pub fn remove_dir(root: &Path, dir: &Path) -> std::io::Result<()> {
    let parent = dir.parent().unwrap_or(dir);
    let aside = parent.join(format!(
        ".removing-{}-{}",
        file_name(dir),
        std::process::id()
    ));
    std::fs::rename(dir, &aside)?;
    std::fs::remove_dir_all(&aside)?;
    // Leave no empty directories behind: the version's, then the name's, up
    // to the store.
    let mut up = parent.to_path_buf();
    while up.starts_with(root) && up != root && std::fs::remove_dir(&up).is_ok() {
        match up.parent() {
            Some(p) => up = p.to_path_buf(),
            None => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_lib::components::{Metadata, write_metadata};

    fn install(store: &Store, name: &str, version: &str, extends: Option<&str>) -> PathBuf {
        let p = Platform::host();
        let dir_version = match extends {
            Some(parent) => format!("{version}+{parent}"),
            None => version.to_string(),
        };
        let mut dir = store.root().to_path_buf();
        for s in name.split('/') {
            dir.push(s);
        }
        let dir = dir.join(dir_version).join(p.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        write_metadata(
            &dir,
            &Metadata {
                name: name.into(),
                version: version.into(),
                extends: extends.map(Into::into),
                platform: p.to_string(),
                sha256: "aa".into(),
                size: 1,
                installed: 1,
            },
        )
        .unwrap();
        dir
    }

    #[test]
    fn an_installed_component_without_its_current_version_is_outdated() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path());
        let p = Platform::host();
        let manifest = Manifest::parse_pins(&format!(
            r#"
            [postgres]
            version = "2.0"
            [postgres.artifacts]
            {p} = {{ sha256 = "aa", size = 1 }}
            [other]
            version = "1.0"
            [other.artifacts]
            {p} = {{ sha256 = "aa", size = 1 }}
            "#
        ))
        .unwrap();
        let installer =
            super::super::Installer::new(Some(store.clone()), "http://unused".into(), manifest);
        // Nothing of `other` is installed: it isn't wanted.
        assert!(outdated(&installer).is_empty());
        install(&store, "postgres", "1.0", None);
        assert_eq!(outdated(&installer), [("postgres".to_string(), p)]);
        install(&store, "postgres", "2.0", None);
        assert!(outdated(&installer).is_empty());
    }

    #[test]
    fn the_store_is_pruned_once_a_day() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().join("store"));
        assert!(prune_due(&store));
        assert!(!prune_due(&store), "just pruned");
    }

    #[test]
    fn removing_a_build_removes_the_extensions_built_for_it() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path());
        let old = install(&store, "postgres", "1.0", None);
        install(&store, "postgres/postgis", "3.6", Some("1.0"));
        let keep = install(&store, "postgres", "2.0", None);
        let keep_ext = install(&store, "postgres/postgis", "3.6", Some("2.0"));

        let removal = remove(&store, &["postgres@1.0".parse().unwrap()], None, false);
        let names: Vec<_> = removal
            .removed
            .iter()
            .map(|i| format!("{}@{}", i.metadata.name, i.metadata.version))
            .collect();
        assert_eq!(names, ["postgres@1.0", "postgres/postgis@3.6"]);
        assert!(!old.exists());
        assert!(keep.exists() && keep_ext.exists());
    }

    #[test]
    fn a_build_a_cluster_runs_on_is_kept_with_its_extensions() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path());
        let build = install(&store, "postgres", "1.0", None);
        let extension = install(&store, "postgres/postgis", "3.6", Some("1.0"));
        let clusters = BTreeMap::from([("1.0".to_string(), vec!["app/default (run)".to_string()])]);

        // Asked for the build, or for the extension alone: both stay.
        for spec in ["postgres@1.0", "postgres/postgis"] {
            let removal = remove_with(&store, &[spec.parse().unwrap()], None, false, &clusters);
            assert!(removal.removed.is_empty(), "{spec}: {:?}", removal.removed);
            assert!(!removal.refused.is_empty(), "{spec}");
            assert!(build.exists() && extension.exists(), "{spec}");
        }

        let removal = remove_with(
            &store,
            &["postgres@1.0".parse().unwrap()],
            None,
            true,
            &clusters,
        );
        assert_eq!(removal.removed.len(), 2);
        assert!(!build.exists() && !extension.exists());
    }

    #[test]
    fn a_prefix_selects_a_family() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path());
        install(&store, "runtime/go", "v1", None);
        install(&store, "runtime/ts", "v1", None);
        let pg = install(&store, "postgres", "1.0", None);
        let removal = remove(&store, &["runtime".parse().unwrap()], None, false);
        assert_eq!(removal.removed.len(), 2);
        assert!(pg.exists());
        assert!(
            !root.path().join("runtime").exists(),
            "no empty directories left"
        );
    }

    #[test]
    fn what_the_cli_uses_or_used_lately_is_not_pruned() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path());
        let manifest = Manifest::parse_pins(
            r#"
            [postgres]
            version = "2.0"
            [postgres.artifacts]
            darwin-arm64 = { sha256 = "aa", size = 1 }
            "#,
        )
        .unwrap();
        install(&store, "postgres", "2.0", None);
        let old = install(&store, "postgres", "1.0", None);
        install(&store, "postgres/postgis", "3.6", Some("2.0"));
        let old_ext = install(&store, "postgres/postgis", "3.6", Some("1.0"));

        // Never used since installed, long ago: prunable.
        let pruned: Vec<_> = prunable(&store, &manifest, Some(Duration::from_secs(3600)))
            .into_iter()
            .map(|i| i.dir)
            .collect();
        assert_eq!(pruned.len(), 2, "{pruned:?}");
        assert!(pruned.contains(&old) && pruned.contains(&old_ext));

        // Used just now: kept, and its extension with it.
        Installed {
            metadata: store.list()[0].metadata.clone(),
            dir: old.clone(),
            system: false,
        }
        .touch();
        assert!(prunable(&store, &manifest, Some(Duration::from_secs(3600))).is_empty());
        assert_eq!(prunable(&store, &manifest, None).len(), 2);
    }
}
