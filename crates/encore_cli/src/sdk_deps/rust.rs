//! A Rust service's dependency on the SDK, `encore-dev`, in its `Cargo.toml`,
//! or in its workspace's when it inherits it.
//!
//! A release's is its version, exactly: `encore-dev = "=2.0.0-beta.6"`. A
//! checkout's is a path to its SDK crate. A bundle's is its version too, with
//! the bundle's crates — `encore-dev` and Encore's crates it depends on —
//! patched in for crates.io's in the workspace's root manifest, as `cargo
//! xtask rust-release` checks a consumer of a release's crates.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, InlineTable, Item, Key, Value};

use super::{Change, Error, SdkTarget, least_version, same_path};
use crate::daemon::rust::{SDK_PACKAGE, workspace_manifest};

/// Keys of a dependency that say where it comes from, besides its version.
const SOURCE_KEYS: &[&str] = &["path", "git", "branch", "tag", "rev", "registry"];

/// What the dependency on the SDK should be.
enum Wanted {
    /// A crates.io version requirement: `=2.0.0-beta.6`.
    Version(String),
    /// The checkout's SDK crate.
    Path(PathBuf),
    /// The bundle's version, with its crates patched in by name.
    Bundled {
        version: String,
        crates: BTreeMap<String, PathBuf>,
    },
}

fn wanted(target: &SdkTarget) -> Result<Wanted, Error> {
    Ok(match target {
        SdkTarget::Released { version } => Wanted::Version(format!("={version}")),
        SdkTarget::Checkout { root } => Wanted::Path(SdkTarget::in_checkout(root, "sdk/rs/encore")),
        SdkTarget::Bundled { dir, version } => {
            let dir = dir.join("crates");
            let mut crates = BTreeMap::new();
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let Some(name) = name.strip_suffix(&format!("-{version}")) else {
                        continue;
                    };
                    if entry.path().join("Cargo.toml").is_file() {
                        crates.insert(name.to_string(), entry.path());
                    }
                }
            }
            if !crates.contains_key(SDK_PACKAGE) {
                return Err(Error::Missing {
                    path: dir,
                    message: "this Encore build does not bundle the Rust SDK".into(),
                });
            }
            Wanted::Bundled {
                version: format!("={version}"),
                crates,
            }
        }
    })
}

/// The manifests one alignment reads and changes, each written once.
#[derive(Default)]
struct Manifests {
    docs: BTreeMap<PathBuf, (DocumentMut, bool)>,
}

impl Manifests {
    fn get(&mut self, path: &Path) -> Result<&mut DocumentMut, Error> {
        if !self.docs.contains_key(path) {
            let text = std::fs::read_to_string(path).map_err(|e| Error::manifest(path, e))?;
            let doc = text.parse().map_err(|e| Error::manifest(path, e))?;
            self.docs.insert(path.to_path_buf(), (doc, false));
        }
        Ok(&mut self.docs.get_mut(path).expect("just loaded").0)
    }

    fn changed(&mut self, path: &Path) {
        if let Some((_, changed)) = self.docs.get_mut(path) {
            *changed = true;
        }
    }

    fn write(self) -> Result<(), Error> {
        for (path, (doc, changed)) in self.docs {
            if changed {
                std::fs::write(&path, doc.to_string()).map_err(|e| Error::manifest(&path, e))?;
            }
        }
        Ok(())
    }
}

/// Makes the SDK dependency of the Rust service in `dir` `target`'s.
pub(super) fn align(dir: &Path, target: &SdkTarget) -> Result<Vec<Change>, Error> {
    let manifest = dir.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(Vec::new());
    }
    let mut manifests = Manifests::default();
    let Some((path, table)) = locate(&mut manifests, dir)? else {
        // It does not depend on the SDK.
        return Ok(Vec::new());
    };
    let want = wanted(target)?;
    let mut changes = Vec::new();

    let root = workspace_manifest(dir).unwrap_or(manifest);
    let bundled_sdk = manifests
        .get(&root)?
        .get("patch")
        .and_then(|p| p.get("crates-io"))
        .and_then(|p| p.get(SDK_PACKAGE))
        .and_then(|p| p.get("path"))
        .and_then(Item::as_str)
        .is_some_and(|p| is_bundled(SDK_PACKAGE, Path::new(p)));

    // The dependency.
    let in_dir = path.parent().expect("a manifest's directory").to_path_buf();
    let doc = manifests.get(&path)?;
    let (key, item) = dependency(doc, &table).expect("located above");
    let current = item.to_string().trim().to_string();
    if !is_current(item, &in_dir, &want) {
        if let (Some(requirement), Some(cli)) = (requirement(item), target.released())
            && let Some(found) = least_version(requirement)
        {
            if found > cli && source_of(item).is_none() {
                return Err(Error::Newer {
                    manifest: path.clone(),
                    package: SDK_PACKAGE,
                    found: current,
                    cli: cli.to_string(),
                });
            }
            if found < cli
                && requirement.trim_start().starts_with('=')
                && source_of(item).is_none()
                && !bundled_sdk
            {
                return Err(Error::manifest(
                    &path,
                    format!(
                        "{SDK_PACKAGE} is pinned to {found}, but this Encore release requires {cli}. Use Encore {found} to keep the pin, or explicitly update the dependency to ={cli} and refresh Cargo.lock"
                    ),
                ));
            }
        }
        rewrite(item, &want);
        let new = item.to_string().trim().to_string();
        manifests.changed(&path);
        changes.push(Change {
            manifest: path.clone(),
            from: format!("{key} = {current}"),
            to: format!("{key} = {new}"),
        });
    }

    // The patches: only a bundle's, and those only in the workspace's root
    // manifest, where cargo reads them.
    let wanted_patches = match &want {
        Wanted::Bundled { crates, .. } => crates.clone(),
        Wanted::Version(_) | Wanted::Path(_) => BTreeMap::new(),
    };
    let root_dir = root.parent().expect("a manifest's directory").to_path_buf();
    let doc = manifests.get(&root)?;
    if let Some((from, to)) = patch(doc, &root_dir, &wanted_patches) {
        manifests.changed(&root);
        changes.push(Change {
            manifest: root,
            from,
            to,
        });
    }
    manifests.write()?;
    Ok(changes)
}

/// Where the dependency on the SDK of the package in `dir` is written: the
/// manifest, and the path of the table holding it there — its own
/// `dependencies` (or a target's), or its workspace's when it inherits it.
fn locate(manifests: &mut Manifests, dir: &Path) -> Result<Option<(PathBuf, Vec<String>)>, Error> {
    let Some(key) = crate::daemon::rust::encore_dependency(dir) else {
        return Ok(None);
    };
    let manifest = dir.join("Cargo.toml");
    let doc = manifests.get(&manifest)?;
    let mut tables = vec![vec!["dependencies".to_string()]];
    if let Some(targets) = doc.get("target").and_then(Item::as_table_like) {
        for (cfg, _) in targets.iter() {
            tables.push(vec![
                "target".to_string(),
                cfg.to_string(),
                "dependencies".to_string(),
            ]);
        }
    }
    for table in tables {
        let Some(item) = table_at(doc, &table).and_then(|t| t.get(&key)) else {
            continue;
        };
        if item.get("workspace").and_then(Item::as_bool) == Some(true) {
            let explicit = doc
                .get("package")
                .and_then(|p| p.get("workspace"))
                .and_then(Item::as_str)
                .map(|path| dir.join(path).join("Cargo.toml"));
            let Some(workspace) = explicit.or_else(|| workspace_manifest(dir)) else {
                return Ok(None);
            };
            return Ok(Some((
                workspace,
                vec!["workspace".to_string(), "dependencies".to_string()],
            )));
        }
        return Ok(Some((manifest, table)));
    }
    Ok(None)
}

fn table_at<'a>(doc: &'a DocumentMut, path: &[String]) -> Option<&'a dyn toml_edit::TableLike> {
    let mut item = doc.as_item();
    for key in path {
        item = item.get(key)?;
    }
    item.as_table_like()
}

/// The SDK's entry of the table at `path`, with its key.
fn dependency<'a>(doc: &'a mut DocumentMut, path: &[String]) -> Option<(String, &'a mut Item)> {
    let mut item = doc.as_item_mut();
    for key in path {
        item = item.get_mut(key)?;
    }
    let table = item.as_table_like_mut()?;
    let key = table
        .iter()
        .find(|(key, dep)| dep.get("package").and_then(Item::as_str).unwrap_or(key) == SDK_PACKAGE)?
        .0
        .to_string();
    let item = table.get_mut(&key)?;
    Some((key, item))
}

/// The version requirement of a dependency.
fn requirement(item: &Item) -> Option<&str> {
    item.as_str().or_else(|| item.get("version")?.as_str())
}

/// Where a dependency comes from besides crates.io: its first source key.
fn source_of(item: &Item) -> Option<&'static str> {
    SOURCE_KEYS
        .iter()
        .copied()
        .find(|key| item.get(key).is_some())
}

fn is_current(item: &Item, dir: &Path, want: &Wanted) -> bool {
    let version = item
        .as_str()
        .or_else(|| item.get("version").and_then(Item::as_str));
    match want {
        Wanted::Version(wanted)
        | Wanted::Bundled {
            version: wanted, ..
        } => version == Some(wanted) && source_of(item).is_none(),
        Wanted::Path(wanted) => {
            let path = item.get("path").and_then(Item::as_str);
            path.is_some_and(|p| same_path(&dir.join(p), wanted)) && item.get("git").is_none()
        }
    }
}

/// Makes the dependency `item` `want`, keeping its features and the rest,
/// and how it is written: its comment, and each key's spacing.
fn rewrite(item: &mut Item, want: &Wanted) {
    let (set, value, remove): (&str, String, &[&str]) = match want {
        Wanted::Version(version) | Wanted::Bundled { version, .. } => {
            ("version", version.clone(), SOURCE_KEYS)
        }
        Wanted::Path(path) => (
            "path",
            path.display().to_string(),
            &["version", "git", "branch", "tag", "rev", "registry"],
        ),
    };
    if let Some(Value::String(current)) = item.as_value() {
        let decor = current.decor().clone();
        let mut new = if set == "version" {
            Value::from(value)
        } else {
            let mut table = InlineTable::new();
            table.insert(set, value.into());
            Value::InlineTable(table)
        };
        *new.decor_mut() = decor;
        *item = Item::Value(new);
        return;
    }
    if let Some(inline) = item.as_inline_table_mut() {
        *inline = rebuilt(inline, set, &value, remove);
        return;
    }
    let Some(table) = item.as_table_like_mut() else {
        return;
    };
    for key in remove {
        table.remove(key);
    }
    match table.get_mut(set) {
        Some(Item::Value(current)) => {
            let decor = current.decor().clone();
            *current = Value::from(value);
            *current.decor_mut() = decor;
        }
        _ => {
            table.insert(set, toml_edit::value(value));
        }
    }
}

/// `inline` with `set` as `value`, in the place of the first of itself or
/// the keys in `remove`, and without the others: rebuilt, so it takes that
/// place rather than trailing the rest, with every entry written as it was.
fn rebuilt(inline: &InlineTable, set: &str, value: &str, remove: &[&str]) -> InlineTable {
    // The last entry, whose value ends with what comes before the brace.
    let last = inline
        .iter()
        .last()
        .map(|(name, v)| (name.to_string(), v.decor().suffix().cloned()));
    let mut rebuilt = InlineTable::new();
    let mut placed = false;
    // The entry where the last one was, by its name now.
    let mut in_last_place = None;
    for (name, _) in inline.iter() {
        let Some((key, Item::Value(entry))) = inline.get_key_value(name) else {
            continue;
        };
        let was_last = last.as_ref().is_some_and(|(last, _)| last == name);
        if name == set || remove.contains(&name) {
            if !placed {
                let mut new = Value::from(value);
                *new.decor_mut() = entry.decor().clone();
                let key = Key::new(set).with_leaf_decor(key.leaf_decor().clone());
                rebuilt.insert_formatted(&key, new);
                placed = true;
                if was_last {
                    in_last_place = Some(set.to_string());
                }
            }
            continue;
        }
        rebuilt.insert_formatted(key, entry.clone());
        if was_last {
            in_last_place = Some(name.to_string());
        }
    }
    if !placed {
        rebuilt.insert(set, value.into());
    }
    // Whichever entry is last now ends before the brace as the last did.
    let now_last = rebuilt.iter().last().map(|(name, _)| name.to_string());
    if now_last != in_last_place {
        if let Some(v) = in_last_place.and_then(|name| rebuilt.get_mut(&name)) {
            v.decor_mut().set_suffix("");
        }
        let suffix = last.and_then(|(_, suffix)| suffix);
        if let (Some(v), Some(suffix)) = (now_last.and_then(|name| rebuilt.get_mut(&name)), suffix)
        {
            v.decor_mut().set_suffix(suffix);
        }
    }
    *rebuilt.decor_mut() = inline.decor().clone();
    rebuilt
}

/// Makes the bundle's crates of the root manifest `doc`'s `[patch.crates-io]`
/// `wanted`, by name, removing those it does not want: the entries a bundle
/// patched in (see [`is_bundled`]), and no others. Returns what it was and
/// is, when it changed.
fn patch(
    doc: &mut DocumentMut,
    dir: &Path,
    wanted: &BTreeMap<String, PathBuf>,
) -> Option<(String, String)> {
    let current: BTreeMap<String, PathBuf> = doc
        .get("patch")
        .and_then(|p| p.get("crates-io"))
        .and_then(Item::as_table_like)
        .map(|t| {
            t.iter()
                .filter_map(|(name, entry)| {
                    let path = dir.join(entry.get("path")?.as_str()?);
                    is_bundled(name, &path).then(|| (name.to_string(), path))
                })
                .collect()
        })
        .unwrap_or_default();
    let matches = current.len() == wanted.len()
        && wanted.iter().all(|(name, path)| {
            current
                .get(name)
                .is_some_and(|given| same_path(given, path))
        });
    if matches {
        return None;
    }
    let describe = |n: usize| match n {
        0 => "[patch.crates-io] of no SDK crates".to_string(),
        n => format!("[patch.crates-io] of {n} SDK crates"),
    };
    let from = describe(current.len());
    let to = describe(wanted.len());

    let patch = doc.entry("patch").or_insert_with(|| {
        let mut table = toml_edit::Table::new();
        table.set_implicit(true);
        Item::Table(table)
    });
    if let Some(patch) = patch.as_table_like_mut() {
        let crates_io = patch.entry("crates-io").or_insert(toml_edit::table());
        if let Some(crates_io) = crates_io.as_table_like_mut() {
            for name in current.keys() {
                crates_io.remove(name);
            }
            for (name, path) in wanted {
                let mut entry = InlineTable::new();
                entry.insert("path", path.display().to_string().into());
                crates_io.insert(name, Item::Value(Value::InlineTable(entry)));
            }
            let empty = crates_io.is_empty();
            if empty {
                patch.remove("crates-io");
            }
        }
    }
    if doc
        .get("patch")
        .and_then(Item::as_table_like)
        .is_some_and(|p| p.is_empty())
    {
        doc.remove("patch");
    }
    Some((from, to))
}

/// Whether `path`, patched in for crate `name`, is that crate among a
/// distribution's bundled ones: `…/sdk/crates/<name>-<version>`, as a bundle
/// patches them in. The user's own patches, of Encore's crates too, are not.
fn is_bundled(name: &str, path: &Path) -> bool {
    fn file_name(path: Option<&Path>) -> Option<&str> {
        path?.file_name()?.to_str()
    }
    let crate_dir = file_name(Some(path))
        .and_then(|n| n.strip_prefix(name))
        .is_some_and(|version| version.starts_with('-'));
    let parent = path.parent();
    crate_dir
        && file_name(parent) == Some("crates")
        && file_name(parent.and_then(Path::parent)) == Some("sdk")
}
