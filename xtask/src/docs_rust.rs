//! The Rust SDK's API reference: rustdoc's JSON output for the `encore-dev`
//! crate (`encore`), rendered as MDX pages, one per public module, in the
//! site's contract (see `docs.rs`).
//!
//! rustdoc's JSON is unstable, so it is written by a pinned nightly
//! ([`NIGHTLY`]) and read with the `rustdoc-types` version made for that
//! nightly's format; the task checks that the two agree.
//!
//! rustdoc's JSON does not inline items another crate defines, as its HTML
//! does: a `pub use encore_sdk_core::meta::AppMeta` is only a path. The SDK
//! re-exports much of its API from the workspace's own crates, so their JSON
//! is written too, by the same `cargo doc`, and their items are documented
//! where the SDK re-exports them. Re-exports from crates outside the
//! workspace are a line linking to docs.rs.
//!
//! The crate is documented with its `gateway` and `chromiumoxide` features
//! on, so `encore::gateway` and `encore::testing::chromiumoxide` have pages;
//! the pages say which items need a feature.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::process::Command;

use rustdoc_types::{
    Abi, Crate, Function, FunctionHeader, GenericArg, GenericArgs, GenericBound, GenericParamDef,
    GenericParamDefKind, Id, Impl, Item, ItemEnum, ItemKind, MacroKind, PreciseCapturingArg,
    StructKind, Term, TraitBoundModifier, Type, VariantKind, Visibility, WherePredicate,
};
use serde::Deserialize;

use crate::{BuildError, run};

/// The nightly toolchain whose rustdoc writes the JSON.
///
/// It must move together with the `rustdoc-types` version pinned in
/// `xtask/Cargo.toml`: rustdoc's JSON format changes between nightlies, and
/// each `rustdoc-types` release reads exactly one format
/// (`rustdoc_types::FORMAT_VERSION`). To bump: pick the new `rustdoc-types`
/// release, find a nightly whose rustdoc writes its format (rustdoc-types'
/// CHANGELOG names the upstream commit; check a candidate with
/// `rustdoc +nightly-YYYY-MM-DD -Z unstable-options --output-format json`
/// on any file and read `format_version` in the output), and change both.
/// The task fails if the JSON's `format_version` is not the crate's.
pub const NIGHTLY: &str = "nightly-2026-11-01";

/// The package documented, and its library's name.
const PACKAGE: &str = "encore-dev";
const CRATE: &str = "encore";
/// The features documented: the default `local`, and those that add API.
const FEATURES: &[&str] = &["local", "gateway", "chromiumoxide", "protobuf"];
/// Where cargo writes the JSON: apart from the workspace's own `target/`
/// builds, which use other flags and toolchains.
const TARGET_DIR: &str = "target/rustdoc-json";
const SOURCE_URL: &str = "https://github.com/encoredev/encore/blob/main/";
const LINK_PREFIX: &str = "/rs/runtime/";

/// Module paths (below the crate) whose pages take the slug the other SDKs
/// give the same concept, so the site's language control moves between them.
const SLUGS: &[(&str, &str)] = &[
    ("telemetry::log", "log"),
    ("telemetry::tracing", "tracing"),
    ("objects", "storage-objects"),
    ("gateway::matcher", "gateway-match"),
];

/// Generates the `encore-dev` crate's reference pages into `out`.
pub fn generate(repo: &Path, out: &Path) -> Result<(), BuildError> {
    check_toolchain()?;
    let metadata = Metadata::read(repo)?;

    rustdoc(repo, &[PACKAGE])?;
    let doc_dir = repo.join(TARGET_DIR).join("doc");
    let sdk = load(&doc_dir, CRATE)?;

    // The workspace crates whose items the SDK re-exports, by library name.
    let mut defining = BTreeSet::new();
    for item in sdk.index.values() {
        let ItemEnum::Use(u) = &item.inner else {
            continue;
        };
        let Some(summary) = u.id.and_then(|id| sdk.paths.get(&id)) else {
            continue;
        };
        if summary.crate_id == 0 {
            continue;
        }
        if let Some(ext) = sdk.external_crates.get(&summary.crate_id)
            && metadata.workspace.contains_key(&ext.name)
        {
            defining.insert(ext.name.clone());
        }
    }
    let mut packages = vec![PACKAGE];
    packages.extend(defining.iter().map(|lib| metadata.workspace[lib].as_str()));
    if packages.len() > 1 {
        rustdoc(repo, &packages)?;
    }

    let mut crates = vec![Krate::new(CRATE.into(), sdk)];
    for lib in &defining {
        crates.push(Krate::new(lib.clone(), load(&doc_dir, lib)?));
    }
    let docs = Docs {
        repo,
        crates,
        versions: metadata.versions,
    };
    let pages = plan(&docs)?;

    // Anchors depend on every heading of a page, the doc comments' own
    // among them, so the pages are rendered once to find them and again
    // with links to them.
    let mut first = Renderer {
        docs: &docs,
        pages: &pages,
        known: &Anchors::default(),
        found: Anchors::default(),
    };
    for i in 0..pages.len() {
        first.page(i);
    }
    let anchors = first.found;
    let mut renderer = Renderer {
        docs: &docs,
        pages: &pages,
        known: &anchors,
        found: Anchors::default(),
    };
    let rendered: Vec<String> = (0..pages.len()).map(|i| renderer.page(i)).collect();
    write_pages(out, &pages, &rendered)?;
    Ok(())
}

fn write_pages(out: &Path, pages: &[Page], rendered: &[String]) -> Result<(), BuildError> {
    fs::create_dir_all(out)?;
    for entry in fs::read_dir(out)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "mdx") {
            fs::remove_file(&path)?;
        }
    }
    let mut seen = HashSet::new();
    for (page, text) in pages.iter().zip(rendered) {
        if !seen.insert(&page.slug) {
            return Err(std::io::Error::other(format!(
                "two modules have the slug {:?}",
                page.slug
            ))
            .into());
        }
        fs::write(out.join(format!("{}.mdx", page.slug)), text)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Running rustdoc

/// Fails, saying how to install it, if the pinned nightly is missing. It is
/// not installed here: that is a download of a whole toolchain, which CI and
/// developers should choose to make.
fn check_toolchain() -> Result<(), BuildError> {
    let output = Command::new("rustup")
        .args(["toolchain", "list"])
        .output()
        .map_err(|e| {
            std::io::Error::other(format!(
                "the Rust API reference needs rustup, to run {NIGHTLY}: {e}"
            ))
        })?;
    let listed = String::from_utf8_lossy(&output.stdout);
    let installed = listed
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .any(|name| {
            name == NIGHTLY
                || name
                    .strip_prefix(NIGHTLY)
                    .is_some_and(|rest| rest.starts_with('-'))
        });
    if !installed {
        return Err(std::io::Error::other(format!(
            "the Rust API reference is written by rustdoc from {NIGHTLY}, which is not installed; \
             install it with `rustup toolchain install {NIGHTLY} --profile minimal`"
        ))
        .into());
    }
    Ok(())
}

/// The pinned nightly's cargo, without what the calling cargo set for its
/// own toolchain.
fn nightly_cargo(repo: &Path) -> Command {
    let mut cmd = Command::new("rustup");
    cmd.args(["run", NIGHTLY, "cargo"]).current_dir(repo);
    for var in [
        "CARGO",
        "RUSTC",
        "RUSTDOC",
        "RUSTUP_TOOLCHAIN",
        "RUSTDOCFLAGS",
        "CARGO_ENCODED_RUSTDOCFLAGS",
        "CARGO_BUILD_RUSTDOCFLAGS",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

/// Writes `packages`' JSON with one `cargo doc`, so each crate gets the
/// features the SDK's features resolve to: the packages are named, and so
/// built as roots, but without their own default features.
fn rustdoc(repo: &Path, packages: &[&str]) -> Result<(), BuildError> {
    let features: Vec<String> = FEATURES.iter().map(|f| format!("{PACKAGE}/{f}")).collect();
    let mut cmd = nightly_cargo(repo);
    cmd.args([
        "doc",
        "--no-deps",
        "--lib",
        "--locked",
        "--no-default-features",
    ])
    .args(["--features", &features.join(",")])
    .args(["--target-dir", TARGET_DIR]);
    for package in packages {
        cmd.args(["-p", package]);
    }
    // Hidden items too: an item the SDK re-exports from a `#[doc(hidden)]`
    // module is otherwise missing. Hidden items are skipped when rendering.
    cmd.env(
        "RUSTDOCFLAGS",
        "-Z unstable-options --output-format json --document-hidden-items --cap-lints allow",
    );
    run(&mut cmd)
}

#[derive(Deserialize)]
struct FormatVersion {
    format_version: u32,
}

fn load(doc_dir: &Path, lib: &str) -> Result<Crate, BuildError> {
    let path = doc_dir.join(format!("{lib}.json"));
    let bytes = fs::read(&path)?;
    let FormatVersion { format_version } = serde_json::from_slice(&bytes)?;
    if format_version != rustdoc_types::FORMAT_VERSION {
        return Err(std::io::Error::other(format!(
            "{} is in rustdoc's JSON format {format_version}, but rustdoc-types reads format {}; \
             NIGHTLY in xtask/src/docs_rust.rs and rustdoc-types in xtask/Cargo.toml must be \
             bumped together",
            path.display(),
            rustdoc_types::FORMAT_VERSION
        ))
        .into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

/// What `cargo metadata` tells: the workspace's libraries, and the version
/// of each crate the SDK depends on, for links to docs.rs.
struct Metadata {
    /// Library name → package name, for Encore's crates in the workspace.
    workspace: BTreeMap<String, String>,
    /// Library name → (package name, version), for the SDK's dependencies.
    versions: HashMap<String, (String, String)>,
}

impl Metadata {
    fn read(repo: &Path) -> Result<Self, BuildError> {
        let output = nightly_cargo(repo)
            .args([
                "metadata",
                "--format-version",
                "1",
                "--locked",
                "--all-features",
            ])
            .output()?;
        if !output.status.success() {
            return Err(BuildError::CommandFailed(
                "cargo metadata".into(),
                output.status,
            ));
        }
        let meta: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let empty = Vec::new();
        let packages = meta["packages"].as_array().unwrap_or(&empty);
        let lib_name = |p: &serde_json::Value| -> Option<String> {
            p["targets"].as_array()?.iter().find_map(|t| {
                let kinds = t["kind"].as_array()?;
                kinds
                    .iter()
                    .any(|k| k == "lib" || k == "proc-macro" || k == "rlib")
                    .then(|| t["name"].as_str().map(str::to_owned))?
            })
        };
        let by_id: HashMap<&str, &serde_json::Value> = packages
            .iter()
            .filter_map(|p| Some((p["id"].as_str()?, p)))
            .collect();

        let mut workspace = BTreeMap::new();
        for id in meta["workspace_members"].as_array().unwrap_or(&empty) {
            let Some(p) = id.as_str().and_then(|id| by_id.get(id)) else {
                continue;
            };
            if let (Some(lib), Some(name)) = (lib_name(p), p["name"].as_str()) {
                // Encore's own: not the forks the workspace vendors
                // (tokio-postgres and its crates), linked on docs.rs as
                // any other dependency.
                if lib.starts_with("encore") {
                    workspace.insert(lib, name.to_owned());
                }
            }
        }

        // The SDK's normal dependencies, transitively.
        let nodes: HashMap<&str, &serde_json::Value> = meta["resolve"]["nodes"]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .filter_map(|n| Some((n["id"].as_str()?, n)))
            .collect();
        let root = packages
            .iter()
            .find(|p| p["name"] == PACKAGE && p["source"].is_null())
            .and_then(|p| p["id"].as_str());
        let mut reached = BTreeSet::new();
        let mut queue: VecDeque<&str> = root.into_iter().collect();
        while let Some(id) = queue.pop_front() {
            if !reached.insert(id) {
                continue;
            }
            let Some(node) = nodes.get(id) else { continue };
            for dep in node["deps"].as_array().unwrap_or(&empty) {
                let normal = dep["dep_kinds"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|k| k["kind"].is_null()));
                if let (true, Some(pkg)) = (normal, dep["pkg"].as_str()) {
                    queue.push_back(pkg);
                }
            }
        }
        let mut versions: HashMap<String, (String, String)> = HashMap::new();
        for id in reached {
            let Some(p) = by_id.get(id) else { continue };
            let (Some(lib), Some(name), Some(version)) =
                (lib_name(p), p["name"].as_str(), p["version"].as_str())
            else {
                continue;
            };
            // Two versions of one crate: link the newer.
            let newer = versions.get(&lib).is_none_or(|(_, v)| {
                match (semver::Version::parse(v), semver::Version::parse(version)) {
                    (Ok(old), Ok(new)) => new > old,
                    _ => version > v.as_str(),
                }
            });
            if newer {
                versions.insert(lib, (name.to_owned(), version.to_owned()));
            }
        }
        Ok(Metadata {
            workspace,
            versions,
        })
    }
}

// ---------------------------------------------------------------------------
// The crates and their items

struct Krate {
    name: String,
    data: Crate,
    /// This crate's items by path and kind: how another crate names them.
    by_path: HashMap<(String, ItemKind), Id>,
}

impl Krate {
    fn new(name: String, data: Crate) -> Self {
        // rustdoc's `paths` can give an item an id its `index` does not
        // (a proc-macro crate's derives): those are found by name and kind.
        let mut by_name: HashMap<(&str, ItemKind), Vec<Id>> = HashMap::new();
        for (id, item) in &data.index {
            if let (0, Some(name)) = (item.crate_id, &item.name) {
                by_name
                    .entry((name, item.inner.item_kind()))
                    .or_default()
                    .push(*id);
            }
        }
        let by_path = data
            .paths
            .iter()
            .filter(|(_, s)| s.crate_id == 0)
            .filter_map(|(id, s)| {
                let name = s.path.last()?;
                let found = data
                    .index
                    .get(id)
                    .is_some_and(|i| i.name.as_ref() == Some(name));
                let id = if found {
                    *id
                } else {
                    match by_name.get(&(name.as_str(), s.kind))?.as_slice() {
                        [only] => *only,
                        _ => return None,
                    }
                };
                Some(((s.path.join("::"), s.kind), id))
            })
            .collect();
        Krate {
            name,
            data,
            by_path,
        }
    }
}

/// An item, in one of the loaded crates.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
struct ItemRef {
    krate: usize,
    id: Id,
}

struct Docs<'a> {
    repo: &'a Path,
    /// The SDK first, then the workspace crates it re-exports from.
    crates: Vec<Krate>,
    versions: HashMap<String, (String, String)>,
}

impl Docs<'_> {
    fn item(&self, r: ItemRef) -> &Item {
        &self.crates[r.krate].data.index[&r.id]
    }

    fn get(&self, krate: usize, id: Id) -> Option<&Item> {
        self.crates[krate]
            .data
            .index
            .get(&id)
            .filter(|i| i.crate_id == 0)
    }

    /// The item crate `krate`'s JSON names `id`, if it is one of the loaded
    /// crates' own.
    fn resolve(&self, krate: usize, id: Id) -> Option<ItemRef> {
        if self.get(krate, id).is_some() {
            return Some(ItemRef { krate, id });
        }
        let data = &self.crates[krate].data;
        let summary = data.paths.get(&id)?;
        let ext = &data.external_crates.get(&summary.crate_id)?.name;
        let (other, krate) = self
            .crates
            .iter()
            .enumerate()
            .find(|(_, c)| &c.name == ext)?;
        let id = *krate
            .by_path
            .get(&(summary.path.join("::"), summary.kind))?;
        self.get(other, id)
            .is_some()
            .then_some(ItemRef { krate: other, id })
    }

    /// The docs.rs page of an item outside the loaded crates, and the name of
    /// the crate defining it.
    fn external(&self, krate: usize, id: Id) -> Option<(String, Option<String>)> {
        let data = &self.crates[krate].data;
        let summary = data.paths.get(&id)?;
        let lib = data.external_crates.get(&summary.crate_id)?.name.clone();
        let url = self.versions.get(&lib).and_then(|(package, version)| {
            let base = format!("https://docs.rs/{package}/{version}/");
            let path = &summary.path;
            let (name, modules) = path.split_last()?;
            let prefix = match summary.kind {
                ItemKind::Module if path.len() == 1 => return Some(format!("{base}{lib}/")),
                ItemKind::Module => return Some(format!("{base}{}/index.html", path.join("/"))),
                ItemKind::Struct => "struct",
                ItemKind::Enum => "enum",
                ItemKind::Union => "union",
                ItemKind::Trait => "trait",
                ItemKind::TraitAlias => "traitalias",
                ItemKind::Function => "fn",
                ItemKind::TypeAlias => "type",
                ItemKind::Constant => "constant",
                ItemKind::Static => "static",
                ItemKind::Macro => "macro",
                ItemKind::ProcAttribute => "attr",
                ItemKind::ProcDerive => "derive",
                _ => return None,
            };
            Some(format!("{base}{}/{prefix}.{name}.html", modules.join("/")))
        });
        Some((lib, url))
    }
}

fn hidden(item: &Item) -> bool {
    item.attrs
        .iter()
        .any(|a| matches!(a, rustdoc_types::Attribute::Other(s) if s == "#[doc(hidden)]"))
}

fn public(item: &Item) -> bool {
    matches!(item.visibility, Visibility::Public)
}

/// The features an item's `#[cfg(feature = …)]` needs.
fn features(item: &Item) -> Vec<String> {
    let mut found = Vec::new();
    for attr in &item.attrs {
        let rustdoc_types::Attribute::Other(s) = attr else {
            continue;
        };
        if !s.contains("CfgTrace") {
            continue;
        }
        let mut rest = s.as_str();
        while let Some(at) = rest.find("name: \"feature\", value: Some(\"") {
            rest = &rest[at + "name: \"feature\", value: Some(\"".len()..];
            if let Some(end) = rest.find('"') {
                found.push(rest[..end].to_owned());
                rest = &rest[end..];
            }
        }
    }
    found
}

// ---------------------------------------------------------------------------
// Which item goes on which page

struct Page {
    /// The module's public path: `["encore", "pubsub"]`.
    path: Vec<String>,
    slug: String,
    module: ItemRef,
    /// The `pub use` that made a private module public here, if one did.
    via: Option<ItemRef>,
    submodules: Vec<usize>,
    reexports: Vec<Reexport>,
    entries: Vec<Entry>,
}

impl Page {
    fn title(&self) -> String {
        self.path.join("::")
    }
}

/// An item documented on a page, under the name it has there.
struct Entry {
    name: String,
    item: ItemRef,
    /// The `pub use` it is documented at, whose docs come first.
    via: Option<ItemRef>,
}

/// A `pub use` of an item documented elsewhere: a line linking to it.
enum Reexport {
    /// An item documented on another page (or another place on this one).
    Local { via: ItemRef, target: ItemRef },
    /// An item of a crate outside the workspace, on docs.rs.
    External {
        via: ItemRef,
        name: String,
        from: String,
        url: Option<String>,
    },
}

/// A module whose page is to be planned.
struct Queued {
    id: Id,
    /// Its public path.
    path: Vec<String>,
    /// The `pub use` that made it public there, if one did.
    via: Option<ItemRef>,
    /// The page listing it as a submodule.
    parent: Option<usize>,
}

enum Slot {
    Entry(Entry),
    /// A `pub use` of an item not declared in a public module: documented
    /// at the first such re-export, linked from the others.
    Reexport {
        via: ItemRef,
        name: String,
        target: ItemRef,
    },
    Done(Reexport),
}

fn slug(path: &[String]) -> String {
    let rel = path[1..].join("::");
    if rel.is_empty() {
        return "encore-dev".into();
    }
    let mut rel = rel.as_str().to_owned();
    for (from, to) in SLUGS {
        if rel == *from || rel.starts_with(&format!("{from}::")) {
            rel = format!("{to}{}", &rel[from.len()..]);
            break;
        }
    }
    rel.replace("::", "-").replace('_', "-").to_lowercase()
}

fn plan(docs: &Docs) -> Result<Vec<Page>, BuildError> {
    let sdk = &docs.crates[0].data;
    let root = ItemRef {
        krate: 0,
        id: sdk.root,
    };

    // The modules declared public in public modules, which get their pages
    // there; a `pub use` of one links to it.
    let mut declared = HashSet::new();
    let mut stack = vec![root.id];
    while let Some(id) = stack.pop() {
        declared.insert(id);
        let ItemEnum::Module(m) = &sdk.index[&id].inner else {
            continue;
        };
        for &child in &m.items {
            let item = &sdk.index[&child];
            if matches!(item.inner, ItemEnum::Module(_)) && public(item) && !hidden(item) {
                stack.push(child);
            }
        }
    }

    let mut pages: Vec<Page> = Vec::new();
    let mut slots: Vec<Vec<Slot>> = Vec::new();
    let mut placed: HashSet<ItemRef> = HashSet::new();
    // Breadth first, so of two re-exports of one item the shallower is where
    // it is documented.
    let mut queued: HashSet<Id> = HashSet::from([root.id]);
    let mut queue = VecDeque::from([Queued {
        id: root.id,
        path: vec![CRATE.to_owned()],
        via: None,
        parent: None,
    }]);
    while let Some(Queued {
        id,
        path,
        via,
        parent,
    }) = queue.pop_front()
    {
        let index = pages.len();
        if let Some(parent) = parent {
            pages[parent].submodules.push(index);
        }
        pages.push(Page {
            slug: slug(&path),
            path: path.clone(),
            module: ItemRef { krate: 0, id },
            via,
            submodules: Vec::new(),
            reexports: Vec::new(),
            entries: Vec::new(),
        });
        let mut here = Vec::new();
        let ItemEnum::Module(m) = &sdk.index[&id].inner else {
            unreachable!()
        };
        let mut members: Vec<(Id, Option<Id>)> = m.items.iter().map(|&i| (i, None)).collect();
        let mut i = 0;
        while i < members.len() {
            let (child, glob) = members[i];
            i += 1;
            let item = &sdk.index[&child];
            if !public(item) || hidden(item) {
                continue;
            }
            let with = |name: &str| {
                let mut p = path.clone();
                p.push(name.to_owned());
                p
            };
            match &item.inner {
                ItemEnum::Module(_) => {
                    if !queued.insert(child) {
                        continue;
                    }
                    let name = item.name.clone().unwrap_or_default();
                    queue.push_back(Queued {
                        id: child,
                        path: with(&name),
                        via: glob.map(|g| ItemRef { krate: 0, id: g }),
                        parent: Some(index),
                    });
                }
                ItemEnum::Impl(_) | ItemEnum::StructField(_) | ItemEnum::Variant(_) => {}
                ItemEnum::Use(u) => {
                    let via = ItemRef {
                        krate: 0,
                        id: child,
                    };
                    let Some(target) = u.id else {
                        eprintln!(
                            "warning: `pub use {}` names nothing rustdoc knows; skipped",
                            u.source
                        );
                        continue;
                    };
                    match docs.get(0, target) {
                        Some(t) if u.is_glob => {
                            if let ItemEnum::Module(tm) = &t.inner {
                                members.extend(tm.items.iter().map(|&x| (x, Some(child))));
                            }
                        }
                        Some(t) => {
                            if hidden(t) {
                                continue;
                            }
                            let target = ItemRef {
                                krate: 0,
                                id: target,
                            };
                            if let ItemEnum::Module(_) = t.inner {
                                // Its page is where it is declared, or
                                // where it was first re-exported.
                                if declared.contains(&target.id) || !queued.insert(target.id) {
                                    here.push(Slot::Done(Reexport::Local { via, target }));
                                } else {
                                    queue.push_back(Queued {
                                        id: target.id,
                                        path: with(&u.name),
                                        via: Some(via),
                                        parent: Some(index),
                                    });
                                }
                            } else {
                                here.push(Slot::Reexport {
                                    via,
                                    name: u.name.clone(),
                                    target,
                                });
                            }
                        }
                        None => {
                            let kind = sdk.paths.get(&target).map(|s| s.kind);
                            let resolved = (kind != Some(ItemKind::Module) && !u.is_glob)
                                .then(|| docs.resolve(0, target))
                                .flatten()
                                .filter(|r| !hidden(docs.item(*r)));
                            if let Some(target) = resolved {
                                here.push(Slot::Reexport {
                                    via,
                                    name: u.name.clone(),
                                    target,
                                });
                            } else {
                                let (from, url) = docs.external(0, target).unwrap_or_default();
                                here.push(Slot::Done(Reexport::External {
                                    via,
                                    name: u.name.clone(),
                                    from,
                                    url,
                                }));
                            }
                        }
                    }
                }
                _ => {
                    let item_ref = ItemRef {
                        krate: 0,
                        id: child,
                    };
                    placed.insert(item_ref);
                    here.push(Slot::Entry(Entry {
                        name: item.name.clone().unwrap_or_default(),
                        item: item_ref,
                        via: glob.map(|g| ItemRef { krate: 0, id: g }),
                    }));
                }
            }
        }
        slots.push(here);
    }

    for (page, here) in pages.iter_mut().zip(slots) {
        for slot in here {
            match slot {
                Slot::Entry(entry) => page.entries.push(entry),
                Slot::Done(reexport) => page.reexports.push(reexport),
                Slot::Reexport { via, name, target } => {
                    if placed.insert(target) {
                        page.entries.push(Entry {
                            name,
                            item: target,
                            via: Some(via),
                        });
                    } else {
                        page.reexports.push(Reexport::Local { via, target });
                    }
                }
            }
        }
    }
    Ok(pages)
}

// ---------------------------------------------------------------------------
// Rendering

#[derive(Default)]
struct Anchors {
    /// Where each documented item and member is: its page and anchor.
    items: HashMap<ItemRef, (usize, String)>,
    /// A type's members by name, for links like `Topic#method.publish`.
    members: HashMap<(ItemRef, String), ItemRef>,
}

struct Renderer<'a> {
    docs: &'a Docs<'a>,
    pages: &'a [Page],
    known: &'a Anchors,
    found: Anchors,
}

/// One page being written: its blocks, and the anchors of its headings, as
/// the site derives them (github-slugger: lowercase, punctuation dropped,
/// spaces to `-`, repeats numbered).
struct Writer {
    page: usize,
    blocks: Vec<String>,
    anchors: HashMap<String, usize>,
}

impl Writer {
    fn push(&mut self, block: impl Into<String>) {
        let block = block.into();
        let block = block.trim_end_matches('\n');
        if !block.trim().is_empty() {
            self.blocks.push(block.to_owned());
        }
    }

    fn anchor(&mut self, text: &str) -> String {
        let base: String = text
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
            .collect::<String>()
            .replace(' ', "-");
        let mut anchor = base.clone();
        while self.anchors.contains_key(&anchor) {
            let n = self.anchors.get_mut(&base).expect("the base is seen first");
            *n += 1;
            anchor = format!("{base}-{n}");
        }
        self.anchors.insert(anchor.clone(), 0);
        anchor
    }
}

/// The plain text of a rendered heading, as the site slugs it.
fn heading_text(md: &str) -> String {
    let mut out = String::new();
    let mut chars = md.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '`' | '*' | '[' => {}
            ']' if chars.peek() == Some(&'(') => {
                for c in chars.by_ref() {
                    if c == ')' {
                        break;
                    }
                }
            }
            ']' => {}
            '\\' => out.extend(chars.next()),
            _ => out.push(c),
        }
    }
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .trim()
        .to_owned()
}

const GROUPS: &[&str] = &[
    "Structs",
    "Enums",
    "Unions",
    "Traits",
    "Functions",
    "Type Aliases",
    "Constants",
    "Statics",
    "Macros",
];

fn group(item: &Item) -> Option<&'static str> {
    Some(match item.inner {
        ItemEnum::Struct(_) => "Structs",
        ItemEnum::Enum(_) => "Enums",
        ItemEnum::Union(_) => "Unions",
        ItemEnum::Trait(_) | ItemEnum::TraitAlias(_) => "Traits",
        ItemEnum::Function(_) => "Functions",
        ItemEnum::TypeAlias(_) => "Type Aliases",
        ItemEnum::Constant { .. } => "Constants",
        ItemEnum::Static(_) => "Statics",
        ItemEnum::Macro(_) | ItemEnum::ProcMacro(_) => "Macros",
        _ => return None,
    })
}

impl Renderer<'_> {
    fn page(&mut self, index: usize) -> String {
        let docs = self.docs;
        let page = &self.pages[index];
        let mut w = Writer {
            page: index,
            blocks: Vec::new(),
            anchors: HashMap::new(),
        };
        w.push(format!(
            "---\ntitle: {}\ntoc: true\n---",
            serde_json::to_string(&page.title()).expect("a string serializes")
        ));

        let module = docs.item(page.module);
        self.features_note(&mut w, module);
        if let Some(via) = page.via {
            self.docs_of(&mut w, via, 1);
        }
        self.docs_of(&mut w, page.module, 1);

        if !page.submodules.is_empty() {
            w.push("## Modules");
            let mut lines = Vec::new();
            for &sub in &page.submodules {
                let sub_page = &self.pages[sub];
                let mut line =
                    format!("- [`{}`]({LINK_PREFIX}{})", sub_page.title(), sub_page.slug);
                let summary = sub_page
                    .via
                    .and_then(|v| self.summary(v, index))
                    .or_else(|| self.summary(sub_page.module, index));
                if let Some(summary) = summary {
                    line.push_str(": ");
                    line.push_str(&summary);
                }
                lines.push(line);
            }
            w.push(lines.join("\n"));
        }

        if !page.reexports.is_empty() {
            w.push("## Re-exports");
            let mut lines = Vec::new();
            for reexport in &page.reexports {
                let (via, mut line) = match reexport {
                    Reexport::Local { via, target } => {
                        let path = self.public_path(*target);
                        let line = match self.href(*target, index) {
                            Some(href) => format!("- [`{path}`]({href})"),
                            None => format!("- `{path}`"),
                        };
                        (*via, line)
                    }
                    Reexport::External {
                        via,
                        name,
                        from,
                        url,
                    } => {
                        let line = match url {
                            Some(url) => format!("- [`{name}`]({url})"),
                            None => format!("- `{name}`"),
                        };
                        let line = if from == name {
                            line
                        } else {
                            format!("{line}, from `{from}`")
                        };
                        (*via, line)
                    }
                };
                if let Some(summary) = self.summary(via, index) {
                    line.push_str(": ");
                    line.push_str(&summary);
                }
                lines.push(line);
            }
            w.push(lines.join("\n"));
        }

        for &title in GROUPS {
            let entries: Vec<&Entry> = page
                .entries
                .iter()
                .filter(|e| group(docs.item(e.item)) == Some(title))
                .collect();
            if entries.is_empty() {
                continue;
            }
            w.push(format!("## {title}"));
            for entry in entries {
                self.entry(&mut w, entry);
            }
        }

        let mut text = w.blocks.join("\n\n");
        text.push('\n');
        text
    }

    /// Where an item is documented, as a public path.
    fn public_path(&self, target: ItemRef) -> String {
        if let Some(page) = self.pages.iter().find(|p| p.module == target) {
            return page.title();
        }
        for page in self.pages {
            if let Some(e) = page.entries.iter().find(|e| e.item == target) {
                return format!("{}::{}", page.title(), e.name);
            }
        }
        self.docs.item(target).name.clone().unwrap_or_default()
    }

    /// A link to where an item is documented, from page `from`.
    fn href(&self, target: ItemRef, from: usize) -> Option<String> {
        if let Some(page) = self.pages.iter().find(|p| p.module == target) {
            return Some(format!("{LINK_PREFIX}{}", page.slug));
        }
        let (page, anchor) = self.known.items.get(&target)?;
        Some(if *page == from {
            format!("#{anchor}")
        } else {
            format!("{LINK_PREFIX}{}#{anchor}", self.pages[*page].slug)
        })
    }

    fn features_note(&self, w: &mut Writer, item: &Item) {
        let features = features(item);
        if features.is_empty() {
            return;
        }
        let names: Vec<String> = features.iter().map(|f| format!("`{f}`")).collect();
        let s = if names.len() == 1 { "" } else { "s" };
        w.push(format!(
            "Available with the crate's {} feature{s}.",
            names.join(" and ")
        ));
    }

    fn entry(&mut self, w: &mut Writer, entry: &Entry) {
        let docs = self.docs;
        let item = docs.item(entry.item);
        let krate = entry.item.krate;
        let name = entry.name.as_str();

        let anchor = w.anchor(name);
        self.found.items.insert(entry.item, (w.page, anchor));
        let source = self
            .source(item)
            .map(|href| format!("\n<SymbolSource href=\"{href}\" />"))
            .unwrap_or_default();
        w.push(format!("### {name}{source}"));

        let printer = Printer {
            krate: &docs.crates[krate].data,
        };
        // An attribute macro is written by its path, as it is used: `#[test]`
        // alone is Rust's own.
        let decl_name = match &item.inner {
            ItemEnum::ProcMacro(pm) if matches!(pm.kind, MacroKind::Attr) => {
                self.public_path(entry.item)
            }
            _ => name.to_owned(),
        };
        w.push(format!(
            "```rust\n{}\n```",
            printer.declaration(&decl_name, item)
        ));
        self.features_note(w, item);
        if let Some(deprecation) = &item.deprecation {
            let mut note = "**Deprecated**".to_owned();
            if let Some(since) = &deprecation.since {
                note.push_str(&format!(" since {}", escape_text(since)));
            }
            if let Some(text) = &deprecation.note {
                note.push_str(&format!(": {}", escape_text(text)));
            }
            w.push(note);
        }
        if let Some(via) = entry.via {
            self.docs_of(w, via, 3);
        }
        self.docs_of(w, entry.item, 3);

        let (impls, fields, variants): (&[Id], Vec<Id>, &[Id]) = match &item.inner {
            ItemEnum::Struct(s) => {
                let fields = match &s.kind {
                    StructKind::Plain { fields, .. } => fields.clone(),
                    StructKind::Tuple(fields) => fields.iter().flatten().copied().collect(),
                    StructKind::Unit => Vec::new(),
                };
                (&s.impls, fields, &[])
            }
            ItemEnum::Union(u) => (&u.impls, u.fields.clone(), &[]),
            ItemEnum::Enum(e) => (&e.impls, Vec::new(), &e.variants),
            _ => (&[], Vec::new(), &[]),
        };

        // Trait implementations, by name.
        let mut traits = BTreeSet::new();
        for id in impls {
            let Some(imp) = docs.get(krate, *id) else {
                continue;
            };
            let ItemEnum::Impl(imp) = &imp.inner else {
                continue;
            };
            if imp.is_synthetic || imp.blanket_impl.is_some() {
                continue;
            }
            if let Some(t) = &imp.trait_ {
                // The markers derives implement for the compiler.
                if matches!(
                    t.path.as_str(),
                    "StructuralPartialEq" | "StructuralEq" | "TrivialClone"
                ) {
                    continue;
                }
                let neg = if imp.is_negative { "!" } else { "" };
                traits.insert(format!("`{neg}{}`", printer.path(t)));
            }
        }
        if !traits.is_empty() {
            w.push(format!(
                "Implements {}.",
                traits.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }

        for id in fields {
            let Some(field) = docs.get(krate, id) else {
                continue;
            };
            if hidden(field) || field.docs.as_deref().is_none_or(|d| d.trim().is_empty()) {
                continue;
            }
            let fname = field.name.clone().unwrap_or_default();
            self.member(
                w,
                entry.item,
                ItemRef { krate, id },
                &format!("{name}.{fname}"),
                &fname,
                None,
            );
        }
        for id in variants {
            let Some(variant) = docs.get(krate, *id) else {
                continue;
            };
            if hidden(variant) || variant.docs.as_deref().is_none_or(|d| d.trim().is_empty()) {
                continue;
            }
            let vname = variant.name.clone().unwrap_or_default();
            self.member(
                w,
                entry.item,
                ItemRef { krate, id: *id },
                &format!("{name}::{vname}"),
                &vname,
                None,
            );
        }

        // A trait's items; a type's inherent methods.
        if let ItemEnum::Trait(t) = &item.inner {
            for id in &t.items {
                let Some(member) = docs.get(krate, *id) else {
                    continue;
                };
                if hidden(member) {
                    continue;
                }
                let mname = member.name.clone().unwrap_or_default();
                let decl = printer.assoc(member, "", "");
                self.member(
                    w,
                    entry.item,
                    ItemRef { krate, id: *id },
                    &format!("{name}::{mname}"),
                    &mname,
                    Some(decl),
                );
            }
        }
        for id in impls {
            let Some(imp_item) = docs.get(krate, *id) else {
                continue;
            };
            let ItemEnum::Impl(imp) = &imp_item.inner else {
                continue;
            };
            if imp.trait_.is_some()
                || imp.is_synthetic
                || imp.blanket_impl.is_some()
                || hidden(imp_item)
            {
                continue;
            }
            for mid in &imp.items {
                let Some(member) = docs.get(krate, *mid) else {
                    continue;
                };
                if !public(member) || hidden(member) {
                    continue;
                }
                let mname = member.name.clone().unwrap_or_default();
                let decl = printer.in_impl(imp, member);
                self.member(
                    w,
                    entry.item,
                    ItemRef { krate, id: *mid },
                    &format!("{name}::{mname}"),
                    &mname,
                    Some(decl),
                );
            }
        }
    }

    fn member(
        &mut self,
        w: &mut Writer,
        parent: ItemRef,
        member: ItemRef,
        heading: &str,
        name: &str,
        decl: Option<String>,
    ) {
        let anchor = w.anchor(heading);
        self.found.items.insert(member, (w.page, anchor));
        self.found
            .members
            .entry((parent, name.to_owned()))
            .or_insert(member);
        w.push(format!("#### {heading}"));
        if let Some(decl) = decl {
            w.push(format!("```rust\n{decl}\n```"));
        }
        let item = self.docs.item(member);
        if let Some(deprecation) = &item.deprecation {
            let note = deprecation
                .note
                .as_deref()
                .map(escape_text)
                .unwrap_or_default();
            w.push(format!("**Deprecated** {note}").trim_end().to_owned());
        }
        self.docs_of(w, member, 4);
    }

    fn source(&self, item: &Item) -> Option<String> {
        let span = item.span.as_ref()?;
        let file = if span.filename.is_absolute() {
            span.filename
                .strip_prefix(self.docs.repo)
                .ok()?
                .to_path_buf()
        } else {
            span.filename.clone()
        };
        if !self.docs.repo.join(&file).is_file() {
            return None;
        }
        let file = file.to_str()?.replace('\\', "/");
        Some(format!("{SOURCE_URL}{file}#L{}", span.begin.0))
    }

    /// An item's doc comment, its headings `shift` levels down.
    fn docs_of(&self, w: &mut Writer, r: ItemRef, shift: usize) {
        let item = self.docs.item(r);
        let Some(text) = item.docs.as_deref() else {
            return;
        };
        let md = Markdown {
            renderer: self,
            krate: r.krate,
            links: &item.links,
            page: w.page,
        };
        md.render(text, shift, Some(w));
    }

    /// The first paragraph of an item's doc comment, on one line, for page
    /// `page`.
    fn summary(&self, r: ItemRef, page: usize) -> Option<String> {
        let item = self.docs.item(r);
        let text = item.docs.as_deref()?;
        let first: Vec<&str> = text
            .lines()
            .skip_while(|l| l.trim().is_empty())
            .take_while(|l| !l.trim().is_empty())
            .collect();
        if first.is_empty()
            || first[0]
                .trim_start()
                .starts_with(['#', '`', '~', '|', '-', '*'])
        {
            return None;
        }
        let md = Markdown {
            renderer: self,
            krate: r.krate,
            links: &item.links,
            page,
        };
        let defs = collect_definitions(text);
        let line = md.inline(&first.join(" "), &defs);
        Some(line.trim().to_owned())
    }
}

// ---------------------------------------------------------------------------
// Doc comments: Markdown, made safe for MDX

struct Markdown<'r, 'a> {
    renderer: &'r Renderer<'a>,
    krate: usize,
    links: &'r HashMap<String, Id>,
    page: usize,
}

/// Reference definitions, `[label]: destination`, by lowercased label.
fn collect_definitions(text: &str) -> HashMap<String, String> {
    let mut defs = HashMap::new();
    let mut fence: Option<(char, usize)> = None;
    for line in text.lines() {
        if let Some(f) = fence_marker(line) {
            fence = match fence {
                None => Some(f),
                Some((c, n))
                    if f.0 == c && f.1 >= n && line.trim_start()[f.1..].trim().is_empty() =>
                {
                    None
                }
                open => open,
            };
            continue;
        }
        if fence.is_some() {
            continue;
        }
        if let Some((label, dest)) = definition(line) {
            defs.entry(label.to_lowercase()).or_insert(dest);
        }
    }
    defs
}

fn definition(line: &str) -> Option<(String, String)> {
    let t = line.trim_start();
    if line.len() - t.len() > 3 || !t.starts_with('[') || t.starts_with("[^") {
        return None;
    }
    // The label ends at its first `]`, which a label can't contain: in
    // ``[`get`] returns a [`Value`]: …`` it is followed by ` `, so the line
    // is prose.
    let close = t.find(']')?;
    if !t[close + 1..].starts_with(':') {
        return None;
    }
    let label = &t[1..close];
    let dest = t[close + 2..].split_whitespace().next()?;
    let dest = dest.trim_start_matches('<').trim_end_matches('>');
    Some((label.to_owned(), dest.to_owned()))
}

/// A code fence's marker character and length.
fn fence_marker(line: &str) -> Option<(char, usize)> {
    let t = line.trim_start();
    let c = t.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = t.chars().take_while(|x| *x == c).count();
    (n >= 3).then_some((c, n))
}

/// Whether a code block's info string is rustdoc's: Rust code, perhaps
/// with test attributes.
fn rust_info(info: &str) -> Result<(), String> {
    for token in info
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|t| !t.is_empty())
    {
        let attr = matches!(
            token,
            "rust"
                | "ignore"
                | "no_run"
                | "should_panic"
                | "compile_fail"
                | "test_harness"
                | "standalone_crate"
                | "allow_fail"
        ) || token.starts_with("edition")
            || token.starts_with("ignore-")
            || (token.starts_with('E') && token[1..].chars().all(|c| c.is_ascii_digit()));
        if !attr {
            return Err(token.to_owned());
        }
    }
    Ok(())
}

impl Markdown<'_, '_> {
    /// The doc comment as MDX blocks, pushed to `w`, its headings shifted
    /// `shift` levels down and given anchors.
    fn render(&self, text: &str, shift: usize, mut w: Option<&mut Writer>) -> Vec<String> {
        let defs = collect_definitions(text);
        let mut out: Vec<String> = Vec::new();
        let mut para: Vec<String> = Vec::new();
        let mut lines = text.lines().peekable();
        let flush = |para: &mut Vec<String>, out: &mut Vec<String>| {
            if !para.is_empty() {
                out.push(self.inline(&para.join("\n"), &defs));
                para.clear();
            }
        };
        while let Some(line) = lines.next() {
            if let Some((c, n)) = fence_marker(line) {
                flush(&mut para, &mut out);
                let indent = &line[..line.len() - line.trim_start().len()];
                let info = line.trim_start()[n..].trim();
                let rust = rust_info(info);
                let lang = match &rust {
                    Ok(()) => "rust".to_owned(),
                    Err(lang) => lang.clone(),
                };
                let fence: String = std::iter::repeat_n(c, n).collect();
                let mut block = format!("{indent}{fence}{lang}\n");
                for code in lines.by_ref() {
                    let t = code.trim_start();
                    if t.starts_with(&fence) && t.trim_start_matches(c).trim().is_empty() {
                        break;
                    }
                    if rust.is_ok() {
                        if t == "#" || t.starts_with("# ") {
                            continue;
                        }
                        if t.starts_with("##") {
                            let lead = &code[..code.len() - t.len()];
                            block.push_str(&format!("{lead}{}\n", &t[1..]));
                            continue;
                        }
                    }
                    block.push_str(code);
                    block.push('\n');
                }
                block.push_str(&format!("{indent}{fence}"));
                out.push(block);
                continue;
            }
            if definition(line).is_some() {
                continue;
            }
            if line.trim().is_empty() {
                flush(&mut para, &mut out);
                continue;
            }
            let t = line.trim_start();
            let level = t.chars().take_while(|c| *c == '#').count();
            if (1..=6).contains(&level) && t[level..].starts_with(' ') && line.len() - t.len() < 4 {
                flush(&mut para, &mut out);
                let text = self.inline(t[level..].trim(), &defs);
                let level = (level + shift).min(6);
                if let Some(w) = w.as_deref_mut() {
                    w.anchor(&heading_text(&text));
                }
                out.push(format!("{} {text}", "#".repeat(level)));
                continue;
            }
            para.push(line.to_owned());
        }
        flush(&mut para, &mut out);
        if let Some(w) = w {
            for block in &out {
                w.push(block.clone());
            }
        }
        out
    }

    /// Inline Markdown made safe for MDX: code spans kept, intra-doc links
    /// made into the pages' links, and `<`, `>`, `{`, `}` escaped.
    fn inline(&self, text: &str, defs: &HashMap<String, String>) -> String {
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        let mut line_start = true;
        while i < chars.len() {
            let c = chars[i];
            match c {
                '`' => {
                    let n = run_len(&chars, i, '`');
                    if let Some(end) = find_code_end(&chars, i + n, n) {
                        out.extend(&chars[i..end + n]);
                        i = end + n;
                    } else {
                        out.extend(&chars[i..i + n]);
                        i += n;
                    }
                }
                '\\' if i + 1 < chars.len() && chars[i + 1].is_ascii_punctuation() => {
                    out.push('\\');
                    out.push(chars[i + 1]);
                    i += 2;
                }
                '[' => {
                    if let Some((rendered, next)) = self.link(&chars, i, defs) {
                        out.push_str(&rendered);
                        i = next;
                    } else {
                        out.push('[');
                        i += 1;
                    }
                }
                '<' => {
                    let rest: String = chars[i + 1..]
                        .iter()
                        .take_while(|c| **c != '>' && !c.is_whitespace())
                        .collect();
                    let closed = chars.get(i + 1 + rest.chars().count()) == Some(&'>');
                    if closed && (rest.contains("://") || rest.starts_with("mailto:")) {
                        out.push_str(&format!("[{}]({rest})", escape_text(&rest)));
                        i += rest.chars().count() + 2;
                    } else {
                        out.push_str("&lt;");
                        i += 1;
                    }
                }
                '>' if !line_start => {
                    out.push_str("&gt;");
                    i += 1;
                }
                '{' | '}' => {
                    out.push('\\');
                    out.push(c);
                    i += 1;
                }
                _ => {
                    // A line starting `import`/`export` would be read as ESM.
                    if line_start && !c.is_whitespace() {
                        let word: String = chars[i..]
                            .iter()
                            .take_while(|c| c.is_alphanumeric())
                            .collect();
                        if word == "import" || word == "export" {
                            out.push_str(&format!("&#{};", c as u32));
                            i += 1;
                            line_start = false;
                            continue;
                        }
                    }
                    out.push(c);
                    i += 1;
                }
            }
            if c == '\n' {
                line_start = true;
            } else if !c.is_whitespace() && c != '>' {
                line_start = false;
            }
        }
        out
    }

    /// A link at `chars[start] == '['`: its rendering and where it ends.
    fn link(
        &self,
        chars: &[char],
        start: usize,
        defs: &HashMap<String, String>,
    ) -> Option<(String, usize)> {
        let close = find_bracket_end(chars, start)?;
        let text: String = chars[start + 1..close].iter().collect();
        let mut next = close + 1;
        let dest: Option<String> = match chars.get(next) {
            Some('(') => {
                let mut depth = 0;
                let mut end = None;
                for (j, c) in chars.iter().enumerate().skip(next) {
                    match c {
                        '(' => depth += 1,
                        ')' => {
                            depth -= 1;
                            if depth == 0 {
                                end = Some(j);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let end = end?;
                let inner: String = chars[next + 1..end].iter().collect();
                next = end + 1;
                let dest = inner
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_start_matches('<')
                    .trim_end_matches('>');
                Some(dest.to_owned())
            }
            Some('[') => {
                let end = find_bracket_end(chars, next)?;
                let label: String = chars[next + 1..end].iter().collect();
                next = end + 1;
                let label = if label.is_empty() {
                    text.clone()
                } else {
                    label
                };
                Some(defs.get(&label.to_lowercase()).cloned().unwrap_or(label))
            }
            _ => match defs.get(&text.to_lowercase()) {
                Some(dest) => Some(dest.clone()),
                None if self.links.contains_key(&text) => Some(text.clone()),
                None => None,
            },
        };
        let dest = dest?;
        let label = self.inline(&text, defs);
        // A URL, or a heading of the same doc comment, which is on the same page.
        if dest.contains("://") || dest.starts_with("mailto:") || dest.starts_with('#') {
            return Some((format!("[{label}]({dest})"), next));
        }
        if let Some(href) = self.intra(&dest) {
            return Some((format!("[{label}]({href})"), next));
        }
        // Not documented here: the name, as code.
        let plain = text.trim();
        let rendered = if plain.starts_with('`') && plain.ends_with('`') {
            plain.to_owned()
        } else if !plain.contains(char::is_whitespace) && !plain.is_empty() && !plain.contains('`')
        {
            format!("`{plain}`")
        } else {
            label
        };
        Some((rendered, next))
    }

    /// Where an intra-doc link's destination is documented.
    fn intra(&self, dest: &str) -> Option<String> {
        let id = *self.links.get(dest)?;
        let docs = self.renderer.docs;
        let target = docs.resolve(self.krate, id)?;
        let fragment = dest.split_once('#').map(|(_, f)| f);
        if let Some(fragment) = fragment {
            let name = fragment.split_once('.').map_or(fragment, |(_, n)| n);
            let name = name
                .rsplit_once('-')
                .filter(|(_, n)| n.chars().all(|c| c.is_ascii_digit()))
                .map_or(name, |(n, _)| n);
            if let Some(member) = self.renderer.known.members.get(&(target, name.to_owned())) {
                return self.renderer.href(*member, self.page);
            }
        }
        self.renderer.href(target, self.page)
    }
}

fn run_len(chars: &[char], i: usize, c: char) -> usize {
    chars[i..].iter().take_while(|x| **x == c).count()
}

/// The start of the backtick run of exactly `n` that closes a code span.
fn find_code_end(chars: &[char], from: usize, n: usize) -> Option<usize> {
    let mut j = from;
    while j < chars.len() {
        if chars[j] == '`' {
            let m = run_len(chars, j, '`');
            if m == n {
                return Some(j);
            }
            j += m;
        } else {
            j += 1;
        }
    }
    None
}

/// The `]` matching the `[` at `start`, skipping code spans.
fn find_bracket_end(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 0;
    let mut j = start;
    while j < chars.len() {
        match chars[j] {
            '`' => {
                let n = run_len(chars, j, '`');
                j = find_code_end(chars, j + n, n).map_or(j + n, |e| e + n);
                continue;
            }
            '\\' => j += 1,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            '\n' if j + 1 < chars.len() && chars[j + 1] == '\n' => return None,
            _ => {}
        }
        j += 1;
    }
    None
}

/// Plain text made safe for MDX prose.
fn escape_text(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '{' | '}' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Declarations, as Rust

/// How wide a signature may be before its parameters go one per line.
const WIDTH: usize = 100;

struct Printer<'a> {
    krate: &'a Crate,
}

impl Printer<'_> {
    fn declaration(&self, name: &str, item: &Item) -> String {
        let mut attrs = String::new();
        for attr in &item.attrs {
            match attr {
                rustdoc_types::Attribute::NonExhaustive => attrs.push_str("#[non_exhaustive]\n"),
                rustdoc_types::Attribute::MustUse { reason: None } => {
                    attrs.push_str("#[must_use]\n")
                }
                rustdoc_types::Attribute::MustUse { reason: Some(r) } => {
                    attrs.push_str(&format!("#[must_use = {r:?}]\n"))
                }
                _ => {}
            }
        }
        let body = match &item.inner {
            ItemEnum::Struct(s) => {
                let head = format!("pub struct {name}{}", self.params(&s.generics.params));
                let wh = self.where_clause(&s.generics.where_predicates, "");
                match &s.kind {
                    StructKind::Unit => format!("{head}{wh};"),
                    StructKind::Tuple(fields) => {
                        let parts: Vec<String> = fields
                            .iter()
                            .map(|f| match f.and_then(|id| self.field(id)) {
                                Some((_, vis, ty)) => format!("{vis}{ty}"),
                                None => "/* private field */".to_owned(),
                            })
                            .collect();
                        format!("{head}({}){wh};", parts.join(", "))
                    }
                    StructKind::Plain {
                        fields,
                        has_stripped_fields,
                    } => self.fields_block(&head, &wh, fields, *has_stripped_fields),
                }
            }
            ItemEnum::Union(u) => {
                let head = format!("pub union {name}{}", self.params(&u.generics.params));
                let wh = self.where_clause(&u.generics.where_predicates, "");
                self.fields_block(&head, &wh, &u.fields, u.has_stripped_fields)
            }
            ItemEnum::Enum(e) => {
                let head = format!("pub enum {name}{}", self.params(&e.generics.params));
                let wh = self.where_clause(&e.generics.where_predicates, "");
                let mut lines = Vec::new();
                for id in &e.variants {
                    let Some(v) = self.krate.index.get(id) else {
                        continue;
                    };
                    if hidden(v) {
                        continue;
                    }
                    lines.push(format!("    {},", self.variant(v)));
                }
                if e.has_stripped_variants {
                    lines.push("    // some variants omitted".to_owned());
                }
                let open = if wh.is_empty() { " {" } else { "\n{" };
                if lines.is_empty() {
                    format!("{head}{wh}{open}}}")
                } else {
                    format!("{head}{wh}{open}\n{}\n}}", lines.join("\n"))
                }
            }
            ItemEnum::Trait(t) => {
                let unsafety = if t.is_unsafe { "unsafe " } else { "" };
                let auto = if t.is_auto { "auto " } else { "" };
                let mut head = format!(
                    "pub {unsafety}{auto}trait {name}{}",
                    self.params(&t.generics.params)
                );
                if !t.bounds.is_empty() {
                    head.push_str(&format!(": {}", self.bounds(&t.bounds)));
                }
                let wh = self.where_clause(&t.generics.where_predicates, "");
                let mut lines = Vec::new();
                for id in &t.items {
                    let Some(member) = self.krate.index.get(id) else {
                        continue;
                    };
                    if hidden(member) {
                        continue;
                    }
                    lines.push(self.assoc(member, "    ", ""));
                }
                let open = if wh.is_empty() { " {" } else { "\n{" };
                if lines.is_empty() {
                    format!("{head}{wh}{open}}}")
                } else {
                    format!("{head}{wh}{open}\n{}\n}}", lines.join("\n"))
                }
            }
            ItemEnum::TraitAlias(t) => format!(
                "pub trait {name}{} = {};",
                self.params(&t.generics.params),
                self.bounds(&t.params)
            ),
            ItemEnum::Function(f) => self.function(name, f, "pub ", "", ""),
            ItemEnum::TypeAlias(t) => format!(
                "pub type {name}{}{} = {};",
                self.params(&t.generics.params),
                self.where_clause(&t.generics.where_predicates, ""),
                self.ty(&t.type_)
            ),
            ItemEnum::Constant { type_, const_ } => {
                format!(
                    "pub const {name}: {}{};",
                    self.ty(type_),
                    value(&const_.expr)
                )
            }
            ItemEnum::Static(s) => {
                let m = if s.is_mutable { "mut " } else { "" };
                format!(
                    "pub static {m}{name}: {}{};",
                    self.ty(&s.type_),
                    value(&s.expr)
                )
            }
            ItemEnum::Macro(src) => src.clone(),
            ItemEnum::ProcMacro(pm) => match pm.kind {
                MacroKind::Bang => format!("{name}!() {{ /* proc-macro */ }}"),
                MacroKind::Attr => format!("#[{name}]"),
                MacroKind::Derive => {
                    let mut s = format!("#[derive({name})]");
                    if !pm.helpers.is_empty() {
                        let helpers: Vec<String> =
                            pm.helpers.iter().map(|h| format!("#[{h}]")).collect();
                        s.push_str(&format!("\n// helper attributes: {}", helpers.join(", ")));
                    }
                    s
                }
            },
            _ => String::new(),
        };
        format!("{attrs}{body}")
    }

    /// A field's name, visibility and type, unless it is hidden.
    fn field(&self, id: Id) -> Option<(String, &'static str, String)> {
        let item = self.krate.index.get(&id)?;
        if hidden(item) {
            return None;
        }
        let ItemEnum::StructField(ty) = &item.inner else {
            return None;
        };
        let vis = if public(item) { "pub " } else { "" };
        Some((item.name.clone().unwrap_or_default(), vis, self.ty(ty)))
    }

    fn fields_block(&self, head: &str, wh: &str, fields: &[Id], stripped: bool) -> String {
        let mut lines = Vec::new();
        let mut stripped = stripped;
        for id in fields {
            match self.field(*id) {
                Some((name, vis, ty)) => lines.push(format!("    {vis}{name}: {ty},")),
                None => stripped = true,
            }
        }
        let open = if wh.is_empty() { " {" } else { "\n{" };
        if lines.is_empty() {
            let body = if stripped {
                " /* private fields */ "
            } else {
                ""
            };
            return format!("{head}{wh}{open}{body}}}");
        }
        if stripped {
            lines.push("    /* private fields */".to_owned());
        }
        format!("{head}{wh}{open}\n{}\n}}", lines.join("\n"))
    }

    fn variant(&self, v: &Item) -> String {
        let name = v.name.clone().unwrap_or_default();
        let ItemEnum::Variant(var) = &v.inner else {
            return name;
        };
        let mut s = match &var.kind {
            VariantKind::Plain => name,
            VariantKind::Tuple(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|f| {
                        f.and_then(|id| self.field(id))
                            .map_or("_".to_owned(), |(_, _, ty)| ty)
                    })
                    .collect();
                format!("{name}({})", parts.join(", "))
            }
            VariantKind::Struct {
                fields,
                has_stripped_fields,
            } => {
                let mut parts: Vec<String> = fields
                    .iter()
                    .filter_map(|id| self.field(*id))
                    .map(|(n, _, ty)| format!("{n}: {ty}"))
                    .collect();
                if *has_stripped_fields {
                    parts.push("..".to_owned());
                }
                format!("{name} {{ {} }}", parts.join(", "))
            }
        };
        if let Some(d) = &var.discriminant {
            s.push_str(&format!(" = {}", d.expr));
        }
        s
    }

    /// A trait's or impl's associated item, at `indent`.
    fn assoc(&self, item: &Item, indent: &str, vis: &str) -> String {
        let name = item.name.clone().unwrap_or_default();
        match &item.inner {
            ItemEnum::Function(f) => {
                let body = if vis.is_empty() {
                    if f.has_body { " { ... }" } else { ";" }
                } else {
                    ""
                };
                self.function(&name, f, vis, indent, body)
            }
            ItemEnum::AssocConst {
                type_, value: v, ..
            } => {
                let v = v.as_deref().map(|v| format!(" = {v}")).unwrap_or_default();
                format!("{indent}{vis}const {name}: {}{v};", self.ty(type_))
            }
            ItemEnum::AssocType {
                generics,
                bounds,
                type_,
                ..
            } => {
                let mut s = format!("{indent}{vis}type {name}{}", self.params(&generics.params));
                if !bounds.is_empty() {
                    s.push_str(&format!(": {}", self.bounds(bounds)));
                }
                if let Some(t) = type_ {
                    s.push_str(&format!(" = {}", self.ty(t)));
                }
                s.push(';');
                s
            }
            _ => format!("{indent}{name}"),
        }
    }

    /// A public item of an inherent impl; inside the impl's header when the
    /// impl bounds its parameters.
    fn in_impl(&self, imp: &Impl, item: &Item) -> String {
        let bounded = !imp.generics.where_predicates.is_empty()
            || imp.generics.params.iter().any(|p| match &p.kind {
                GenericParamDefKind::Type {
                    bounds,
                    is_synthetic,
                    ..
                } => !bounds.is_empty() && !is_synthetic,
                GenericParamDefKind::Lifetime { outlives } => !outlives.is_empty(),
                GenericParamDefKind::Const { .. } => false,
            });
        if !bounded {
            return self.assoc(item, "", "pub ");
        }
        let head = format!(
            "impl{} {}",
            self.params(&imp.generics.params),
            self.ty(&imp.for_)
        );
        let wh = self.where_clause(&imp.generics.where_predicates, "");
        let open = if wh.is_empty() { " {" } else { "\n{" };
        let mut inner = self.assoc(item, "    ", "pub ");
        if matches!(item.inner, ItemEnum::Function(_)) {
            inner.push(';');
        }
        format!("{head}{wh}{open}\n{inner}\n}}")
    }

    fn function(&self, name: &str, f: &Function, vis: &str, indent: &str, body: &str) -> String {
        let head = format!(
            "{vis}{}fn {name}{}",
            header(&f.header),
            self.params(&f.generics.params)
        );
        let args: Vec<String> = f.sig.inputs.iter().map(|(n, t)| self.arg(n, t)).collect();
        let mut args = args;
        if f.sig.is_c_variadic {
            args.push("...".to_owned());
        }
        let ret = f
            .sig
            .output
            .as_ref()
            .map(|t| format!(" -> {}", self.ty(t)))
            .unwrap_or_default();
        let one = format!("{indent}{head}({}){ret}", args.join(", "));
        let mut s = if one.chars().count() <= WIDTH || args.is_empty() {
            one
        } else {
            let lines: Vec<String> = args.iter().map(|a| format!("{indent}    {a},")).collect();
            format!("{indent}{head}(\n{}\n{indent}){ret}", lines.join("\n"))
        };
        let wh = self.where_clause(&f.generics.where_predicates, indent);
        if wh.is_empty() {
            s.push_str(body);
        } else if body == ";" {
            s.push_str(wh.trim_end_matches(','));
            s.push(';');
        } else {
            s.push_str(&wh);
            if !body.is_empty() {
                s.push_str(&format!("\n{indent}{}", body.trim_start()));
            }
        }
        s
    }

    fn arg(&self, name: &str, ty: &Type) -> String {
        if name == "self" {
            match ty {
                Type::Generic(g) if g == "Self" => return "self".into(),
                Type::BorrowedRef {
                    lifetime,
                    is_mutable,
                    type_,
                } if matches!(&**type_, Type::Generic(g) if g == "Self") => {
                    let lt = lifetime
                        .as_deref()
                        .map(|l| format!("{l} "))
                        .unwrap_or_default();
                    let m = if *is_mutable { "mut " } else { "" };
                    return format!("&{lt}{m}self");
                }
                _ => {}
            }
        }
        format!("{name}: {}", self.ty(ty))
    }

    fn params(&self, params: &[GenericParamDef]) -> String {
        let parts: Vec<String> = params
            .iter()
            .filter(|p| {
                !matches!(
                    p.kind,
                    GenericParamDefKind::Type {
                        is_synthetic: true,
                        ..
                    }
                )
            })
            .map(|p| self.param(p))
            .collect();
        if parts.is_empty() {
            String::new()
        } else {
            format!("<{}>", parts.join(", "))
        }
    }

    fn param(&self, p: &GenericParamDef) -> String {
        match &p.kind {
            GenericParamDefKind::Lifetime { outlives } if outlives.is_empty() => p.name.clone(),
            GenericParamDefKind::Lifetime { outlives } => {
                format!("{}: {}", p.name, outlives.join(" + "))
            }
            GenericParamDefKind::Type {
                bounds, default, ..
            } => {
                let mut s = p.name.clone();
                if !bounds.is_empty() {
                    s.push_str(&format!(": {}", self.bounds(bounds)));
                }
                if let Some(d) = default {
                    s.push_str(&format!(" = {}", self.ty(d)));
                }
                s
            }
            GenericParamDefKind::Const { type_, default } => {
                let d = default
                    .as_deref()
                    .map(|d| format!(" = {d}"))
                    .unwrap_or_default();
                format!("const {}: {}{d}", p.name, self.ty(type_))
            }
        }
    }

    /// A where clause on its own lines, each predicate ending with `,`.
    fn where_clause(&self, preds: &[WherePredicate], indent: &str) -> String {
        if preds.is_empty() {
            return String::new();
        }
        let lines: Vec<String> = preds
            .iter()
            .map(|p| {
                let pred = match p {
                    WherePredicate::BoundPredicate {
                        type_,
                        bounds,
                        generic_params,
                    } => {
                        format!(
                            "{}{}: {}",
                            self.hrtb(generic_params),
                            self.ty(type_),
                            self.bounds(bounds)
                        )
                    }
                    WherePredicate::LifetimePredicate { lifetime, outlives } => {
                        format!("{lifetime}: {}", outlives.join(" + "))
                    }
                    WherePredicate::EqPredicate { lhs, rhs } => {
                        format!("{} == {}", self.ty(lhs), self.term(rhs))
                    }
                };
                format!("{indent}    {pred},")
            })
            .collect();
        format!("\n{indent}where\n{}", lines.join("\n"))
    }

    fn hrtb(&self, params: &[GenericParamDef]) -> String {
        if params.is_empty() {
            return String::new();
        }
        let names: Vec<String> = params.iter().map(|p| self.param(p)).collect();
        format!("for<{}> ", names.join(", "))
    }

    fn bounds(&self, bounds: &[GenericBound]) -> String {
        bounds
            .iter()
            .map(|b| self.bound(b))
            .collect::<Vec<_>>()
            .join(" + ")
    }

    fn bound(&self, b: &GenericBound) -> String {
        match b {
            GenericBound::TraitBound {
                trait_,
                generic_params,
                modifier,
            } => {
                let m = match modifier {
                    TraitBoundModifier::None => "",
                    TraitBoundModifier::Maybe => "?",
                    TraitBoundModifier::MaybeConst => "~const ",
                };
                format!("{}{m}{}", self.hrtb(generic_params), self.path(trait_))
            }
            GenericBound::Outlives(l) => l.clone(),
            GenericBound::Use(args) => {
                let args: Vec<&str> = args
                    .iter()
                    .map(|a| match a {
                        PreciseCapturingArg::Lifetime(l) => l.as_str(),
                        PreciseCapturingArg::Param(p) => p.as_str(),
                    })
                    .collect();
                format!("use<{}>", args.join(", "))
            }
        }
    }

    fn path(&self, p: &rustdoc_types::Path) -> String {
        format!(
            "{}{}",
            p.path,
            p.args
                .as_deref()
                .map(|a| self.generic_args(a))
                .unwrap_or_default()
        )
    }

    fn generic_args(&self, args: &GenericArgs) -> String {
        match args {
            GenericArgs::AngleBracketed { args, constraints } => {
                let mut parts: Vec<String> = args
                    .iter()
                    .map(|a| match a {
                        GenericArg::Lifetime(l) => l.clone(),
                        GenericArg::Type(t) => self.ty(t),
                        GenericArg::Const(c) => c.expr.clone(),
                        GenericArg::Infer => "_".into(),
                    })
                    .collect();
                for c in constraints {
                    let args = c
                        .args
                        .as_deref()
                        .map(|a| self.generic_args(a))
                        .unwrap_or_default();
                    let binding = match &c.binding {
                        rustdoc_types::AssocItemConstraintKind::Equality(t) => {
                            format!(" = {}", self.term(t))
                        }
                        rustdoc_types::AssocItemConstraintKind::Constraint(b) => {
                            format!(": {}", self.bounds(b))
                        }
                    };
                    parts.push(format!("{}{args}{binding}", c.name));
                }
                if parts.is_empty() {
                    String::new()
                } else {
                    format!("<{}>", parts.join(", "))
                }
            }
            GenericArgs::Parenthesized { inputs, output } => {
                let inputs: Vec<String> = inputs.iter().map(|t| self.ty(t)).collect();
                let output = output
                    .as_ref()
                    .map(|t| format!(" -> {}", self.ty(t)))
                    .unwrap_or_default();
                format!("({}){output}", inputs.join(", "))
            }
            GenericArgs::ReturnTypeNotation => "(..)".into(),
        }
    }

    fn term(&self, t: &Term) -> String {
        match t {
            Term::Type(t) => self.ty(t),
            Term::Constant(c) => c.expr.clone(),
        }
    }

    fn ty(&self, t: &Type) -> String {
        match t {
            Type::ResolvedPath(p) => self.path(p),
            Type::DynTrait(d) => {
                let mut parts: Vec<String> = d
                    .traits
                    .iter()
                    .map(|p| format!("{}{}", self.hrtb(&p.generic_params), self.path(&p.trait_)))
                    .collect();
                if let Some(l) = &d.lifetime {
                    parts.push(l.clone());
                }
                format!("dyn {}", parts.join(" + "))
            }
            Type::Generic(n) | Type::Primitive(n) => n.clone(),
            Type::FunctionPointer(f) => {
                let inputs: Vec<String> = f
                    .sig
                    .inputs
                    .iter()
                    .map(|(n, t)| {
                        if n.is_empty() || n == "_" {
                            self.ty(t)
                        } else {
                            format!("{n}: {}", self.ty(t))
                        }
                    })
                    .collect();
                let output = f
                    .sig
                    .output
                    .as_ref()
                    .map(|t| format!(" -> {}", self.ty(t)))
                    .unwrap_or_default();
                format!(
                    "{}{}fn({}){output}",
                    self.hrtb(&f.generic_params),
                    header(&f.header),
                    inputs.join(", ")
                )
            }
            Type::Tuple(ts) if ts.len() == 1 => format!("({},)", self.ty(&ts[0])),
            Type::Tuple(ts) => format!(
                "({})",
                ts.iter().map(|t| self.ty(t)).collect::<Vec<_>>().join(", ")
            ),
            Type::Slice(t) => format!("[{}]", self.ty(t)),
            Type::Array { type_, len } => format!("[{}; {len}]", self.ty(type_)),
            Type::Pat { type_, .. } => self.ty(type_),
            Type::ImplTrait(b) => format!("impl {}", self.bounds(b)),
            Type::Infer => "_".into(),
            Type::RawPointer { is_mutable, type_ } => {
                format!(
                    "*{} {}",
                    if *is_mutable { "mut" } else { "const" },
                    self.ty(type_)
                )
            }
            Type::BorrowedRef {
                lifetime,
                is_mutable,
                type_,
            } => {
                let lt = lifetime
                    .as_deref()
                    .map(|l| format!("{l} "))
                    .unwrap_or_default();
                let m = if *is_mutable { "mut " } else { "" };
                let inner = self.ty(type_);
                let inner = match &**type_ {
                    Type::DynTrait(d) if d.traits.len() + usize::from(d.lifetime.is_some()) > 1 => {
                        format!("({inner})")
                    }
                    Type::ImplTrait(b) if b.len() > 1 => format!("({inner})"),
                    _ => inner,
                };
                format!("&{lt}{m}{inner}")
            }
            Type::QualifiedPath {
                name,
                args,
                self_type,
                trait_,
            } => {
                let args = args
                    .as_deref()
                    .map(|a| self.generic_args(a))
                    .unwrap_or_default();
                let self_ty = self.ty(self_type);
                match trait_ {
                    Some(t) if self_ty != "Self" && !t.path.is_empty() => {
                        format!("<{self_ty} as {}>::{name}{args}", self.path(t))
                    }
                    _ => format!("{self_ty}::{name}{args}"),
                }
            }
        }
    }
}

fn header(h: &FunctionHeader) -> String {
    let mut s = String::new();
    if h.is_const {
        s.push_str("const ");
    }
    if h.is_async {
        s.push_str("async ");
    }
    if h.is_unsafe {
        s.push_str("unsafe ");
    }
    let abi = |name: &str, unwind: bool| {
        format!("extern \"{name}{}\" ", if unwind { "-unwind" } else { "" })
    };
    s.push_str(&match &h.abi {
        Abi::Rust => String::new(),
        Abi::C { unwind } => abi("C", *unwind),
        Abi::Cdecl { unwind } => abi("cdecl", *unwind),
        Abi::Stdcall { unwind } => abi("stdcall", *unwind),
        Abi::Fastcall { unwind } => abi("fastcall", *unwind),
        Abi::Aapcs { unwind } => abi("aapcs", *unwind),
        Abi::Win64 { unwind } => abi("win64", *unwind),
        Abi::SysV64 { unwind } => abi("sysv64", *unwind),
        Abi::System { unwind } => abi("system", *unwind),
        Abi::Other(name) => format!("extern {name:?} "),
    });
    s
}

/// A constant's or static's value, unless it is long.
fn value(expr: &str) -> String {
    if expr.is_empty() || expr == "_" || expr.contains('\n') || expr.chars().count() > 60 {
        String::new()
    } else {
        format!(" = {expr}")
    }
}

#[cfg(test)]
mod tests {
    use super::definition;

    #[test]
    fn definition_is_only_a_whole_reference_definition() {
        assert_eq!(
            definition("[`Value`]: crate::config::Value"),
            Some(("`Value`".to_owned(), "crate::config::Value".to_owned()))
        );
        // Prose with links, one of them before a colon.
        assert_eq!(
            definition("[`Config::get`] returns a [`Value`]: a snapshot"),
            None
        );
    }
}
