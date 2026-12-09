//! A TypeScript service's dependencies on the SDK, in its `package.json`, or
//! its app's when it has none of its own: `@encore.dev/sdk`, and
//! `@encore.dev/framework` for one written with the API framework.
//!
//! A release's are its version, exactly. A checkout's and a bundle's are
//! `file:` dependencies on the package's directory in the checkout and on its
//! tarball in the bundle.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Change, Error, SdkTarget, least_version, same_path};
use crate::daemon::js::package_dirs;

/// Each SDK package: its name, the stem of its tarball in a bundle's `npm/`
/// (`cargo xtask pack-npm` names them), and its directory in a checkout.
const PACKAGES: &[(&str, &str, &str)] = &[
    ("@encore.dev/sdk", "encore.dev-sdk", "sdk/ts/infra"),
    (
        "@encore.dev/framework",
        "encore.dev-framework",
        "sdk/ts-api/api",
    ),
];

/// Where a `package.json` says which version of a package it gets, as JSON
/// pointers: its dependencies, and npm's, Yarn's and pnpm's overrides, where
/// a stale entry would keep the old SDK installed.
const SECTIONS: &[&str] = &[
    "/dependencies",
    "/devDependencies",
    "/overrides",
    "/resolutions",
    "/pnpm/overrides",
];

/// What a dependency on one SDK package should be.
enum Wanted {
    Version(String),
    /// A `file:` dependency on this directory or tarball.
    File(PathBuf),
}

impl Wanted {
    fn spec(&self) -> String {
        match self {
            Wanted::Version(version) => version.clone(),
            Wanted::File(path) => format!("file:{}", path.display()),
        }
    }
}

fn wanted(target: &SdkTarget, tarball: &str, source: &str) -> Result<Wanted, Error> {
    Ok(match target {
        SdkTarget::Released { version } => Wanted::Version(version.clone()),
        SdkTarget::Checkout { root } => Wanted::File(SdkTarget::in_checkout(root, source)),
        SdkTarget::Bundled { dir, version } => {
            let path = dir.join("npm").join(format!("{tarball}-{version}.tgz"));
            if !path.is_file() {
                return Err(Error::Missing {
                    path,
                    message: "this Encore build does not bundle the TypeScript SDK".into(),
                });
            }
            Wanted::File(path)
        }
    })
}

/// Makes the SDK dependencies of the service in `dir` `target`'s, in the
/// nearest `package.json` from `dir` up to `app_root` that has any (see
/// [`package_dirs`]): its own, or its app's. Returns that `package.json`'s
/// directory and what changed in it; `None` when none has any.
pub(super) fn align(
    dir: &Path,
    app_root: &Path,
    target: &SdkTarget,
) -> Result<Option<(PathBuf, Vec<Change>)>, Error> {
    for package in package_dirs(dir, app_root) {
        let path = package.join("package.json");
        let text = std::fs::read_to_string(&path).map_err(|e| Error::manifest(&path, e))?;
        let json: Value = serde_json::from_str(&text).map_err(|e| Error::manifest(&path, e))?;
        let specs = sdk_specs(&json);
        if specs.is_empty() {
            continue;
        }
        let changes = align_package(package, &path, text, &specs, target)?;
        return Ok(Some((package.to_path_buf(), changes)));
    }
    Ok(None)
}

/// An SDK package's entry in a `package.json`: the package, as [`PACKAGES`]
/// has it, and its spec.
type Entry<'a> = (&'static (&'static str, &'static str, &'static str), &'a str);

/// Each SDK package's entries in `json`, a `package.json`.
fn sdk_specs(json: &Value) -> Vec<Entry<'_>> {
    let mut specs = Vec::new();
    for section in SECTIONS {
        let Some(deps) = json.pointer(section).and_then(Value::as_object) else {
            continue;
        };
        for sdk in PACKAGES {
            if let Some(spec) = deps.get(sdk.0).and_then(Value::as_str) {
                specs.push((sdk, spec));
            }
        }
    }
    specs
}

/// Makes `specs`, the SDK entries of the `package.json` at `path` in `dir`
/// whose contents are `text`, `target`'s.
fn align_package(
    dir: &Path,
    path: &Path,
    text: String,
    specs: &[Entry<'_>],
    target: &SdkTarget,
) -> Result<Vec<Change>, Error> {
    // (package, from, to), by value.
    let mut edits: Vec<(&str, String, String)> = Vec::new();
    for &(&(package, tarball, source), spec) in specs {
        let want = wanted(target, tarball, source)?;
        if is_current(dir, spec, &want) {
            continue;
        }
        if let (Some(found), Some(cli)) = (least_version(spec), target.released())
            && found > cli
        {
            return Err(Error::Newer {
                manifest: path.to_path_buf(),
                package,
                found: spec.to_string(),
                cli: cli.to_string(),
            });
        }
        let edit = (package, spec.to_string(), want.spec());
        // One replacement changes each member with that value, in every
        // section it is in.
        if !edits.contains(&edit) {
            edits.push(edit);
        }
    }
    if edits.is_empty() {
        return Ok(Vec::new());
    }
    let mut text = text;
    for (package, from, to) in &edits {
        text = replace_value(&text, package, from, to)
            .ok_or_else(|| Error::manifest(path, "could not locate the dependency to update"))?;
    }
    std::fs::write(path, text).map_err(|e| Error::manifest(path, e))?;
    Ok(edits
        .into_iter()
        .map(|(package, from, to)| Change {
            manifest: path.to_path_buf(),
            from: format!("\"{package}\": \"{from}\""),
            to: format!("\"{package}\": \"{to}\""),
        })
        .collect())
}

/// Whether the dependency `spec`, in the `package.json` in `dir`, is already
/// what is wanted. A `file:` path is compared by what it resolves to, so a
/// relative one to the same place is.
fn is_current(dir: &Path, spec: &str, want: &Wanted) -> bool {
    match want {
        Wanted::Version(version) => spec == version,
        Wanted::File(path) => spec
            .strip_prefix("file:")
            .is_some_and(|p| same_path(&dir.join(p), path)),
    }
}

/// `text` with the value of each `"package": "from"` member made `to`,
/// leaving the rest of the file as it was written; `None` if there is no such
/// member.
fn replace_value(text: &str, package: &str, from: &str, to: &str) -> Option<String> {
    let key = serde_json::to_string(package).ok()?;
    let from = serde_json::to_string(from).ok()?;
    let to = serde_json::to_string(to).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut found = false;
    while let Some(at) = rest.find(&key) {
        let (before, after) = rest.split_at(at + key.len());
        out.push_str(before);
        rest = after;
        let value = after.trim_start();
        let Some(value) = value.strip_prefix(':') else {
            continue;
        };
        let value = value.trim_start();
        if let Some(remaining) = value.strip_prefix(from.as_str()) {
            // Keep the spacing around the colon.
            out.push_str(&after[..after.len() - value.len()]);
            out.push_str(&to);
            rest = remaining;
            found = true;
        }
    }
    out.push_str(rest);
    found.then_some(out)
}
