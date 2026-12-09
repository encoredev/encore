//! A Python service's dependency on the SDK, `encore-dev`: in its
//! `pyproject.toml`, or its `requirements.txt`, and in the `pyproject.toml` of
//! each local package of the app it depends on, which uv resolves with it.
//!
//! A release's is its version, exactly: `encore-dev==2.0.0b6`. A checkout's is
//! its SDK sources, editable, and a bundle's its wheel, each a path the
//! service's own `[tool.uv.sources]` gives, which uv also takes for the local
//! packages it depends on: theirs only change to a version the path has. A
//! `requirements.txt` names the path itself, never editable.
//!
//! The manifests are edited in place: what else they hold, comments
//! included, stays as it is.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, InlineTable, Item, Value};

use super::{Change, Error, SdkTarget, same_path};

const PACKAGE: &str = "encore-dev";

/// What a dependency on the SDK should be.
enum Wanted {
    /// A PyPI release, exactly.
    Version(String),
    /// The checkout's SDK sources, editable where uv resolves them.
    Editable(PathBuf),
    /// The bundle's wheel, whose version is the one given.
    Wheel { path: PathBuf, version: String },
}

impl Wanted {
    /// The version specifier a requirement has.
    fn spec(&self) -> String {
        match self {
            Wanted::Version(version) | Wanted::Wheel { version, .. } => format!("=={version}"),
            // The checkout's version is not the CLI's.
            Wanted::Editable(_) => String::new(),
        }
    }

    /// The `[tool.uv.sources]` entry the service gives, if any.
    fn source(&self) -> Option<(&Path, bool)> {
        match self {
            Wanted::Version(_) => None,
            Wanted::Editable(path) => Some((path, true)),
            Wanted::Wheel { path, .. } => Some((path, false)),
        }
    }
}

fn wanted(target: &SdkTarget) -> Result<Wanted, Error> {
    let pep440 = |version: &str| {
        crate::service::setup::pep440(version).ok_or_else(|| {
            Error::Other(format!(
                "Encore version {version} has no valid PEP 440 Python SDK version"
            ))
        })
    };
    Ok(match target {
        SdkTarget::Released { version } => Wanted::Version(pep440(version)?),
        SdkTarget::Checkout { root } => {
            Wanted::Editable(SdkTarget::in_checkout(root, "sdk/py/infra"))
        }
        SdkTarget::Bundled { dir, version } => {
            let version = pep440(version)?;
            let path = dir
                .join("pypi")
                .join(format!("encore_dev-{version}-py3-none-any.whl"));
            if !path.is_file() {
                return Err(Error::Missing {
                    path,
                    message: "this Encore build does not bundle the Python SDK".into(),
                });
            }
            Wanted::Wheel { path, version }
        }
    })
}

/// Makes the SDK dependency of the Python service in `dir` `target`'s, and
/// that of each local package under `app_root` it depends on.
pub(super) fn align(dir: &Path, app_root: &Path, target: &SdkTarget) -> Result<Vec<Change>, Error> {
    let pyproject = dir.join("pyproject.toml");
    let requirements = dir.join("requirements.txt");
    if !pyproject.is_file() && !requirements.is_file() {
        return Ok(Vec::new());
    }
    let want = wanted(target)?;
    let cli = target.released();
    let mut changes = Vec::new();
    if pyproject.is_file() {
        let app_root =
            encore_lib::paths::canonicalize(app_root).unwrap_or_else(|_| app_root.to_path_buf());
        let mut visited = HashSet::new();
        align_pyproject(
            &pyproject,
            true,
            &app_root,
            &want,
            cli.as_ref(),
            &mut visited,
            &mut changes,
        )?;
    }
    if requirements.is_file() {
        align_requirements(&requirements, &want, cli.as_ref(), &mut changes)?;
    }
    Ok(changes)
}

/// Makes the `pyproject.toml` at `path`'s requirement on the SDK `want`, and
/// those of the local packages it gives paths to, first. `root` is whether it
/// is the service's own, which gives the SDK's path. Returns whether it, or
/// one of those, requires the SDK.
fn align_pyproject(
    path: &Path,
    root: bool,
    app_root: &Path,
    want: &Wanted,
    cli: Option<&semver::Version>,
    visited: &mut HashSet<PathBuf>,
    changes: &mut Vec<Change>,
) -> Result<bool, Error> {
    let dir = path.parent().expect("a manifest's directory");
    let text = std::fs::read_to_string(path).map_err(|e| Error::manifest(path, e))?;
    let mut doc: DocumentMut = text.parse().map_err(|e| Error::manifest(path, e))?;

    // The local packages it depends on, which uv resolves with it.
    let mut requires = false;
    for package in local_packages(&doc, dir) {
        let Ok(package) = encore_lib::paths::canonicalize(package) else {
            continue;
        };
        let manifest = package.join("pyproject.toml");
        if !package.starts_with(app_root) || !manifest.is_file() || !visited.insert(package) {
            continue;
        }
        requires |= align_pyproject(&manifest, false, app_root, want, cli, visited, changes)?;
    }

    let mut from = Vec::new();
    let mut to = Vec::new();
    if let Some(item) = requirement_item(&mut doc) {
        requires = true;
        let current = item.as_str().unwrap_or_default().to_string();
        let req = Requirement::parse(&current).expect("an encore-dev requirement");
        let spec: String = req.spec.split_whitespace().collect();
        if spec != want.spec() {
            if let (Some(found), Some(cli)) = (least_version(&spec), cli)
                && found > *cli
            {
                return Err(Error::Newer {
                    manifest: path.to_path_buf(),
                    package: PACKAGE,
                    found: current,
                    cli: cli.to_string(),
                });
            }
            let new = req.with_spec(&want.spec());
            let decor = item.decor().clone();
            *item = Value::from(new.clone());
            *item.decor_mut() = decor;
            from.push(current);
            to.push(new);
        }
    }
    if root && requires {
        let current = source(&doc);
        let is_current = match (want.source(), &current) {
            (None, None) => true,
            (Some((path, editable)), Some((given, given_editable))) => {
                same_path(&dir.join(given), path) && editable == *given_editable
            }
            _ => false,
        };
        if !is_current {
            from.push(describe_source(current.as_ref()));
            to.push(describe_source(
                want.source()
                    .map(|(p, e)| (p.display().to_string(), e))
                    .as_ref(),
            ));
            set_source(&mut doc, want.source());
        }
    }
    if !from.is_empty() {
        std::fs::write(path, doc.to_string()).map_err(|e| Error::manifest(path, e))?;
        changes.push(Change {
            manifest: path.to_path_buf(),
            from: from.join(", "),
            to: to.join(", "),
        });
    }
    Ok(requires)
}

/// The `[project]` `dependencies` entry requiring the SDK.
fn requirement_item(doc: &mut DocumentMut) -> Option<&mut Value> {
    doc.get_mut("project")?
        .get_mut("dependencies")?
        .as_array_mut()?
        .iter_mut()
        .find(|v| {
            v.as_str()
                .and_then(Requirement::parse)
                .is_some_and(|r| normalize(r.name) == PACKAGE)
        })
}

/// The directories of the local packages a `pyproject.toml` in `dir` gives
/// paths to in `[tool.uv.sources]`, the SDK's own aside.
fn local_packages(doc: &DocumentMut, dir: &Path) -> Vec<PathBuf> {
    let Some(sources) = doc
        .get("tool")
        .and_then(|t| t.get("uv"))
        .and_then(|u| u.get("sources"))
        .and_then(Item::as_table_like)
    else {
        return Vec::new();
    };
    sources
        .iter()
        .filter(|(name, _)| normalize(name) != PACKAGE)
        .filter_map(|(_, source)| source.get("path")?.as_str().map(|p| dir.join(p)))
        .collect()
}

/// The SDK's `[tool.uv.sources]` path, as written, and whether it is
/// editable.
fn source(doc: &DocumentMut) -> Option<(String, bool)> {
    let entry = doc
        .get("tool")?
        .get("uv")?
        .get("sources")?
        .as_table_like()?
        .iter()
        .find(|(name, _)| normalize(name) == PACKAGE)?
        .1;
    let path = entry.get("path")?.as_str()?.to_string();
    let editable = entry
        .get("editable")
        .and_then(Item::as_bool)
        .unwrap_or(false);
    Some((path, editable))
}

fn describe_source(source: Option<&(String, bool)>) -> String {
    match source {
        None => "(from PyPI)".to_string(),
        Some((path, true)) => format!("(editable {path})"),
        Some((path, false)) => format!("({path})"),
    }
}

/// Gives the SDK's `[tool.uv.sources]` entry as `source` says, or removes it.
fn set_source(doc: &mut DocumentMut, source: Option<(&Path, bool)>) {
    let Some((path, editable)) = source else {
        let sources = doc
            .get_mut("tool")
            .and_then(|t| t.get_mut("uv"))
            .and_then(|u| u.get_mut("sources"))
            .and_then(Item::as_table_like_mut);
        if let Some(sources) = sources {
            let names: Vec<String> = sources
                .iter()
                .filter(|(name, _)| normalize(name) == PACKAGE)
                .map(|(name, _)| name.to_string())
                .collect();
            for name in names {
                sources.remove(&name);
            }
        }
        return;
    };
    let mut entry = InlineTable::new();
    entry.insert("path", path.display().to_string().into());
    if editable {
        entry.insert("editable", true.into());
    }
    let tool = doc
        .entry("tool")
        .or_insert_with(implicit_table)
        .as_table_like_mut();
    let Some(tool) = tool else { return };
    let uv = tool.entry("uv").or_insert_with(implicit_table);
    let Some(uv) = uv.as_table_like_mut() else {
        return;
    };
    let sources = uv.entry("sources").or_insert(toml_edit::table());
    if let Some(sources) = sources.as_table_like_mut() {
        sources.insert(PACKAGE, Item::Value(Value::InlineTable(entry)));
    }
}

fn implicit_table() -> Item {
    let mut table = toml_edit::Table::new();
    table.set_implicit(true);
    Item::Table(table)
}

/// Makes the SDK's line of the `requirements.txt` at `path` `want`, keeping
/// the rest of the file as it is: the other lines, each line's ending, and
/// the SDK line's comment.
fn align_requirements(
    path: &Path,
    want: &Wanted,
    cli: Option<&semver::Version>,
    changes: &mut Vec<Change>,
) -> Result<(), Error> {
    let dir = path.parent().expect("a manifest's directory");
    let text = std::fs::read_to_string(path).map_err(|e| Error::manifest(path, e))?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let Some((index, extras, markers)) = lines.iter().enumerate().find_map(|(i, line)| {
        let (requirement, _) = split_comment(split_ending(line).0);
        requirements_line(dir, requirement).map(|(extras, markers)| (i, extras, markers))
    }) else {
        return Ok(());
    };
    let (content, ending) = split_ending(lines[index]);
    let (requirement, comment) = split_comment(content);
    let indent = &requirement[..requirement.len() - requirement.trim_start().len()];
    let current = requirement.trim().to_string();
    // A path as a URL, not editable: a build installs this file's
    // requirements into the image, where an editable one would point back
    // here.
    let new = match want {
        Wanted::Version(version) => {
            format!(
                "{PACKAGE}{extras}=={version}{}",
                marker_suffix(&markers, false)
            )
        }
        Wanted::Editable(path) | Wanted::Wheel { path, .. } => format!(
            "{PACKAGE}{extras} @ {}{}",
            file_url(path),
            marker_suffix(&markers, true)
        ),
    };
    if current == new {
        return Ok(());
    }
    if let (Some(req), Some(cli)) = (Requirement::parse(&current), cli) {
        let spec: String = req.spec.split_whitespace().collect();
        if let Some(found) = least_version(&spec)
            && found > *cli
        {
            return Err(Error::Newer {
                manifest: path.to_path_buf(),
                package: PACKAGE,
                found: current,
                cli: cli.to_string(),
            });
        }
    }
    let line = format!("{indent}{new}{comment}{ending}");
    let out: String = lines
        .iter()
        .enumerate()
        .map(|(i, l)| if i == index { line.as_str() } else { l })
        .collect();
    std::fs::write(path, out).map_err(|e| Error::manifest(path, e))?;
    changes.push(Change {
        manifest: path.to_path_buf(),
        from: current,
        to: new,
    });
    Ok(())
}

/// `path`, absolute, as a `file:` URL: `file:///C:/sdk/encore_dev.whl` on
/// Windows, where `file://` and the path would make `C:` the URL's host, and
/// with what a URL can't hold (a space) percent-encoded.
fn file_url(path: &Path) -> String {
    url::Url::from_file_path(path)
        .map(String::from)
        .unwrap_or_else(|()| format!("file://{}", path.display()))
}

/// A line of a file and its ending: `\n`, `\r\n`, or none for the last.
fn split_ending(line: &str) -> (&str, &str) {
    let content = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line);
    line.split_at(content.len())
}

/// A `requirements.txt` line and its comment, with the whitespace before it:
/// pip's starts at a `#` at the start of the line or after whitespace (a URL's
/// fragment has none before it).
fn split_comment(line: &str) -> (&str, &str) {
    let hash = line.char_indices().find(|&(i, c)| {
        c == '#'
            && line[..i]
                .chars()
                .next_back()
                .is_none_or(char::is_whitespace)
    });
    match hash {
        Some((i, _)) => line.split_at(line[..i].trim_end().len()),
        None => (line, ""),
    }
}

/// The extras and markers of `line` of a `requirements.txt` in `dir`, when it
/// requires the SDK: by name, or as an editable path to it.
fn requirements_line(dir: &Path, line: &str) -> Option<(String, String)> {
    let line = line.trim();
    let editable = line
        .strip_prefix("-e")
        .or_else(|| line.strip_prefix("--editable"))
        .map(|rest| rest.trim_start_matches('=').trim());
    if let Some(target) = editable {
        let (target, extras) = match target.find('[') {
            Some(at) => (&target[..at], &target[at..]),
            None => (target, ""),
        };
        let manifest = dir.join(target).join("pyproject.toml");
        let text = std::fs::read_to_string(manifest).ok()?;
        let doc: DocumentMut = text.parse().ok()?;
        let name = doc.get("project")?.get("name")?.as_str()?;
        return (normalize(name) == PACKAGE).then(|| (extras.to_string(), String::new()));
    }
    if line.starts_with('#') || line.starts_with('-') {
        return None;
    }
    let req = Requirement::parse(line)?;
    (normalize(req.name) == PACKAGE).then(|| (req.extras.to_string(), req.markers.to_string()))
}

fn marker_suffix(markers: &str, after_url: bool) -> String {
    match (markers.is_empty(), after_url) {
        (true, _) => String::new(),
        // A URL needs a space before the `;`, or the `;` is part of it.
        (false, true) => format!(" ; {markers}"),
        (false, false) => format!("; {markers}"),
    }
}

/// The parts of a PEP 508 requirement this cares for.
struct Requirement<'a> {
    name: &'a str,
    /// `[httpx]`, or empty.
    extras: &'a str,
    /// The version specifiers, or `@ <url>`; empty for none.
    spec: &'a str,
    /// What follows the `;`, without it; empty for none.
    markers: &'a str,
}

impl<'a> Requirement<'a> {
    fn parse(text: &'a str) -> Option<Requirement<'a>> {
        let text = text.trim();
        let (head, markers) = match text.split_once(';') {
            Some((head, markers)) => (head.trim_end(), markers.trim()),
            None => (text, ""),
        };
        let end = head
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
            .unwrap_or(head.len());
        let (name, rest) = head.split_at(end);
        if name.is_empty() {
            return None;
        }
        let rest = rest.trim_start();
        let (extras, spec) = if rest.starts_with('[') {
            let close = rest.find(']')?;
            (&rest[..=close], rest[close + 1..].trim())
        } else {
            ("", rest.trim())
        };
        Some(Requirement {
            name,
            extras,
            spec,
            markers,
        })
    }

    /// The requirement as `encore-dev`, with its extras and markers and
    /// `spec`.
    fn with_spec(&self, spec: &str) -> String {
        format!(
            "{PACKAGE}{}{spec}{}",
            self.extras,
            marker_suffix(self.markers, false)
        )
    }
}

/// A distribution name as PEP 503 compares them: lowercase, with each run of
/// `-`, `_` and `.` a `-`.
fn normalize(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            separator = true;
            continue;
        }
        if separator && !out.is_empty() {
            out.push('-');
        }
        separator = false;
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// The version a single specifier asks for at least (`==2.0.0b6`,
/// `>=2.0.0`, `~=2.0.0a3`), as SemVer for comparing with the CLI's; `None`
/// for anything else, or a version Encore does not publish (`.dev`, `.post`).
fn least_version(spec: &str) -> Option<semver::Version> {
    if spec.contains(',') {
        return None;
    }
    let version = ["===", "==", "~=", ">="]
        .iter()
        .find_map(|op| spec.strip_prefix(op))?;
    pep440_to_semver(version.trim())
}

/// `2.0.0b6` as `2.0.0-beta.6`: the inverse of the release's mapping
/// (`xtask/src/python.rs`), for the versions it publishes.
fn pep440_to_semver(version: &str) -> Option<semver::Version> {
    let split = version
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(version.len());
    let (base, pre) = version.split_at(split);
    let pre = match pre {
        "" => String::new(),
        _ => {
            let (channel, number) = ["a", "b", "rc"]
                .iter()
                .find_map(|c| pre.strip_prefix(c).map(|n| (*c, n)))?;
            if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let channel = match channel {
                "a" => "alpha",
                "b" => "beta",
                _ => "rc",
            };
            format!("-{channel}.{number}")
        }
    };
    semver::Version::parse(&format!("{base}{pre}")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_requirements() {
        let r =
            Requirement::parse("Encore_Dev[httpx] == 2.0.0a15 ; python_version >= '3.10'").unwrap();
        assert_eq!(normalize(r.name), "encore-dev");
        assert_eq!(r.extras, "[httpx]");
        assert_eq!(r.spec, "== 2.0.0a15");
        assert_eq!(r.markers, "python_version >= '3.10'");
        assert_eq!(
            r.with_spec("==2.0.0b6"),
            "encore-dev[httpx]==2.0.0b6; python_version >= '3.10'"
        );
        let r = Requirement::parse("encore-dev").unwrap();
        assert_eq!((r.extras, r.spec, r.markers), ("", "", ""));
    }

    #[test]
    fn splits_comments_and_line_endings() {
        assert_eq!(split_ending("a\r\n"), ("a", "\r\n"));
        assert_eq!(split_ending("a\n"), ("a", "\n"));
        assert_eq!(split_ending("a"), ("a", ""));
        assert_eq!(
            split_comment("encore-dev==2.0.0  # the SDK"),
            ("encore-dev==2.0.0", "  # the SDK")
        );
        assert_eq!(split_comment("# all of it"), ("", "# all of it"));
        // A URL's fragment is no comment.
        let url = "encore-dev @ file:///sdk/encore_dev.whl#sha256=ab";
        assert_eq!(split_comment(url), (url, ""));
    }

    #[test]
    fn reads_published_versions() {
        let v = |s: &str| semver::Version::parse(s).unwrap();
        assert_eq!(least_version("==2.0.0b6"), Some(v("2.0.0-beta.6")));
        assert_eq!(least_version(">=2.0.0a3"), Some(v("2.0.0-alpha.3")));
        assert_eq!(least_version("~=2.0.0"), Some(v("2.0.0")));
        assert_eq!(least_version("==2.0.0.dev3"), None);
        assert_eq!(least_version(">=2,<3"), None);
        assert_eq!(least_version("<2.0.0"), None);
    }
}
