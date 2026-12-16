//! Parsing, filesystem discovery, workspace matching, and validation of
//! consumer-declared GraphQL operation query paths and globs in `clients` and
//! `gateways` manifest entries.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::db::Db;
use crate::discover::{is_skipped_dir, resolve_spec_path};
use crate::ir::{self, ClientGraphQl, GatewayGraphQl};
use crate::queries::{FileRole, SourceFile, Workspace};

/// Whether `pattern` contains glob metacharacters.
pub(crate) fn is_glob(pattern: &str) -> bool {
    pattern.contains(['*', '?', '[', '{'])
}

/// Normalizes a relative path/glob to `/`-separated form with no leading `./`.
pub(crate) fn normalize_rel(pattern: &str) -> String {
    let replaced = pattern.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    parts.join("/")
}

/// Validates a single relative file/directory/glob pattern inside a consumer
/// root directory (no empty string, no absolute/drive path, no `..`, valid glob
/// syntax if it contains metacharacters).
pub(crate) fn validate_pattern(pattern: &str, context: &str) -> Result<(), String> {
    if pattern.is_empty() {
        return Err(format!("{context} path must not be empty"));
    }
    let p = Path::new(pattern);
    let on_a_drive = matches!(p.components().next(), Some(Component::Prefix(_)));
    if p.has_root() || on_a_drive {
        return Err(format!(
            "{context} path must be relative to the package root (got {pattern:?})"
        ));
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "{context} path must not escape the package root with \"..\" (got {pattern:?})"
        ));
    }
    let norm = normalize_rel(pattern);
    if norm.is_empty() {
        return Err(format!(
            "{context} path must name a file, directory, or glob pattern (got {pattern:?})"
        ));
    }
    if is_glob(&norm) {
        globset::Glob::new(&norm)
            .map_err(|e| format!("{context} has invalid glob pattern {pattern:?}: {e}"))?;
    }
    Ok(())
}

/// Parses a single string or non-empty array of strings into validated patterns.
fn parse_patterns(value: Value, context: &str) -> Result<Vec<String>, String> {
    let patterns = match value {
        Value::String(s) => vec![s],
        Value::Array(items) => {
            if items.is_empty() {
                return Err(format!("{context} must not be empty"));
            }
            items
                .into_iter()
                .enumerate()
                .map(|(i, v)| match v {
                    Value::String(s) => Ok(s),
                    _ => Err(format!("{context}[{i}] must be a path or glob string")),
                })
                .collect::<Result<Vec<_>, _>>()?
        }
        _ => {
            return Err(format!(
                "{context} must be a path/glob string or an array of path/glob strings"
            ));
        }
    };
    for p in &patterns {
        validate_pattern(p, context)?;
    }
    Ok(patterns)
}

/// Parses a `"graphql"` field on a `clients` entry:
/// - string or array of strings (`ClientGraphQl::Single`), OR
/// - object mapping GraphQL API entry name -> string / array of strings (`ClientGraphQl::ByApi`).
pub(crate) fn parse_client_graphql(value: Value, context: &str) -> Result<ClientGraphQl, String> {
    match value {
        Value::String(_) | Value::Array(_) => {
            Ok(ClientGraphQl::Single(parse_patterns(value, context)?))
        }
        Value::Object(map) => {
            if map.is_empty() {
                return Err(format!("{context} object must not be empty"));
            }
            let mut by_api = BTreeMap::new();
            for (api_name, v) in map {
                if api_name.is_empty() {
                    return Err(format!("{context} API name key must not be empty"));
                }
                let entry_ctx = format!("{context}.{api_name:?}");
                by_api.insert(api_name, parse_patterns(v, &entry_ctx)?);
            }
            Ok(ClientGraphQl::ByApi(by_api))
        }
        _ => Err(format!(
            "{context} must be a path/glob string, an array of strings, or an object keyed by GraphQL API name"
        )),
    }
}

/// Parses a `"graphql"` field on a `gateways` entry:
/// - string or array of strings (`GatewayGraphQl::Single`), OR
/// - object mapping service name -> `ClientGraphQl` (`GatewayGraphQl::ByService`).
pub(crate) fn parse_gateway_graphql(value: Value, context: &str) -> Result<GatewayGraphQl, String> {
    match value {
        Value::String(_) | Value::Array(_) => {
            Ok(GatewayGraphQl::Single(parse_patterns(value, context)?))
        }
        Value::Object(map) => {
            if map.is_empty() {
                return Err(format!("{context} object must not be empty"));
            }
            let mut by_service = BTreeMap::new();
            for (svc_name, v) in map {
                if svc_name.is_empty() {
                    return Err(format!("{context} service name key must not be empty"));
                }
                let entry_ctx = format!("{context}.{svc_name:?}");
                by_service.insert(svc_name, parse_client_graphql(v, &entry_ctx)?);
            }
            Ok(GatewayGraphQl::ByService(by_service))
        }
        _ => Err(format!(
            "{context} must be a path/glob string, an array of strings, or an object keyed by service name"
        )),
    }
}

/// Parses a `clients` array whose elements are either service name strings or
/// `{ "service": "...", "graphql"?: ... }` objects.
pub(crate) fn parse_client_list(
    value: Value,
    what: &str,
    self_service: Option<&str>,
) -> Result<(Vec<String>, BTreeMap<String, ClientGraphQl>), String> {
    let Value::Array(items) = value else {
        return Err(format!(
            "{what} must be an array of service names or client objects"
        ));
    };
    let mut names = Vec::with_capacity(items.len());
    let mut graphql = BTreeMap::new();
    let mut seen = std::collections::HashSet::new();
    for (i, item) in items.into_iter().enumerate() {
        let (service, gql) = match item {
            Value::String(s) => (s, None),
            Value::Object(mut obj) => {
                let service = match obj.remove("service") {
                    Some(Value::String(s)) => s,
                    Some(_) => return Err(format!("{what}[{i}].service must be a string")),
                    None => {
                        return Err(format!(
                            "{what}[{i}] must set \"service\" to the target service name"
                        ));
                    }
                };
                let gql = match obj.remove("graphql") {
                    Some(v) => Some(parse_client_graphql(v, &format!("{what}[{i}].graphql"))?),
                    None => None,
                };
                if let Some(extra) = obj.keys().next() {
                    return Err(format!(
                        "{what}[{i}] has unknown key {extra:?} (expected \"service\" or \"graphql\")"
                    ));
                }
                (service, gql)
            }
            _ => {
                return Err(format!(
                    "{what}[{i}] must be a service name string or an object {{ \"service\": \"...\", \"graphql\": \"...\" }}"
                ));
            }
        };
        if service.is_empty() {
            return Err(format!("{what} entries must not be empty"));
        }
        if self_service == Some(service.as_str()) {
            return Err(format!(
                "{what} must not contain the service itself ({service:?})"
            ));
        }
        if !seen.insert(service.clone()) {
            return Err(format!("{what} contains {service:?} more than once"));
        }
        if let Some(g) = gql {
            graphql.insert(service.clone(), g);
        }
        names.push(service);
    }
    Ok((names, graphql))
}

/// Parses a `gateways` array whose elements are either gateway name strings or
/// `{ "gateway": "...", "graphql"?: ... }` objects.
pub(crate) fn parse_gateway_list(
    value: Value,
    what: &str,
    allow_empty: bool,
) -> Result<(Vec<String>, BTreeMap<String, GatewayGraphQl>), String> {
    let Value::Array(items) = value else {
        return Err(format!(
            "{what} must be a list of gateway names or gateway objects"
        ));
    };
    if !allow_empty && items.is_empty() {
        return Err(format!("{what} must name at least one gateway"));
    }
    let mut names = Vec::with_capacity(items.len());
    let mut graphql = BTreeMap::new();
    let mut seen = std::collections::HashSet::new();
    for (i, item) in items.into_iter().enumerate() {
        let (gateway, gql) = match item {
            Value::String(s) => (s, None),
            Value::Object(mut obj) => {
                let gateway = match obj.remove("gateway") {
                    Some(Value::String(s)) => s,
                    Some(_) => return Err(format!("{what}[{i}].gateway must be a string")),
                    None => {
                        return Err(format!(
                            "{what}[{i}] must set \"gateway\" to the target gateway name"
                        ));
                    }
                };
                let gql = match obj.remove("graphql") {
                    Some(v) => Some(parse_gateway_graphql(v, &format!("{what}[{i}].graphql"))?),
                    None => None,
                };
                if let Some(extra) = obj.keys().next() {
                    return Err(format!(
                        "{what}[{i}] has unknown key {extra:?} (expected \"gateway\" or \"graphql\")"
                    ));
                }
                (gateway, gql)
            }
            _ => {
                return Err(format!(
                    "{what}[{i}] must be a gateway name string or an object {{ \"gateway\": \"...\", \"graphql\": \"...\" }}"
                ));
            }
        };
        if gateway.is_empty() {
            return Err(format!("{what} contains an empty gateway name"));
        }
        if !seen.insert(gateway.clone()) {
            return Err(format!("{what} names gateway {gateway:?} more than once"));
        }
        if let Some(g) = gql {
            graphql.insert(gateway.clone(), g);
        }
        names.push(gateway);
    }
    Ok((names, graphql))
}

/// Static directory prefix of a glob pattern (all segments before the first
/// segment containing glob metacharacters).
fn glob_static_prefix(pattern: &str) -> PathBuf {
    let norm = normalize_rel(pattern);
    let mut prefix = PathBuf::new();
    for seg in norm.split('/') {
        if is_glob(seg) {
            break;
        }
        prefix.push(seg);
    }
    prefix
}

fn is_graphql_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("graphql" | "gql")
    )
}

/// Whether `dir` is reached from `root` without traversing any symlink or
/// skipped directory. `root` itself may be reached however it is.
fn dir_reached_without_symlinks(root: &Path, dir: &Path) -> bool {
    let Ok(rel) = dir.strip_prefix(root) else {
        return false;
    };
    let mut at = root.to_path_buf();
    for part in rel.components() {
        at.push(part);
        let Ok(meta) = std::fs::symlink_metadata(&at) else {
            return false;
        };
        if !meta.is_dir() || is_skipped_dir(&at) {
            return false;
        }
    }
    std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_dir())
}

/// Pass-2 filesystem discovery for consumer-referenced GraphQL query patterns.
/// Adds matched regular files (reached without following symlinks) as
/// `FileRole::GraphQlQuery`, and adds directory/glob watch roots into `dirs`.
pub(crate) fn discover_patterns(
    root: &Path,
    patterns: &[&str],
    files: &mut BTreeMap<PathBuf, FileRole>,
    dirs: &mut BTreeSet<PathBuf>,
    warnings: &mut Vec<String>,
) {
    for &pattern in patterns {
        if !is_glob(pattern) {
            let resolved = resolve_spec_path(root, pattern);
            if dir_reached_without_symlinks(root, &resolved) {
                dirs.insert(resolved.clone());
                collect_graphql_dir(&resolved, files, warnings);
            } else if crate::session::walked_to(root, &resolved) {
                files.entry(resolved).or_insert(FileRole::GraphQlQuery);
            } else if let Some(parent) = resolved.parent()
                && dir_reached_without_symlinks(root, parent)
            {
                // Missing or rejected literal under a real directory: watch its
                // parent so creating or replacing it with a safe file later
                // triggers reconciliation, without ever ingesting a symlink.
                dirs.insert(parent.to_path_buf());
            }
        } else {
            let norm = normalize_rel(pattern);
            let Ok(glob) = globset::Glob::new(&norm) else {
                continue;
            };
            let matcher = glob.compile_matcher();
            let prefix = glob_static_prefix(&norm);
            let walk_root = if prefix.as_os_str().is_empty() {
                root.components().collect::<PathBuf>()
            } else {
                resolve_spec_path(root, &prefix.to_string_lossy())
            };
            if dir_reached_without_symlinks(root, &walk_root) {
                dirs.insert(walk_root.clone());
                collect_graphql_glob(root, &walk_root, &matcher, files, warnings);
            }
        }
    }
}

fn collect_graphql_dir(
    dir: &Path,
    files: &mut BTreeMap<PathBuf, FileRole>,
    warnings: &mut Vec<String>,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warnings.push(format!("skipping {}: {e}", dir.display()));
            return;
        }
    };
    for entry in entries.flatten() {
        let child = entry.path();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() && !is_skipped_dir(&child) => {
                collect_graphql_dir(&child, files, warnings);
            }
            Ok(ft) if ft.is_file() && is_graphql_file(&child) => {
                files
                    .entry(child.components().collect())
                    .or_insert(FileRole::GraphQlQuery);
            }
            _ => {}
        }
    }
}

fn collect_graphql_glob(
    root: &Path,
    dir: &Path,
    matcher: &globset::GlobMatcher,
    files: &mut BTreeMap<PathBuf, FileRole>,
    warnings: &mut Vec<String>,
) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warnings.push(format!("skipping {}: {e}", dir.display()));
            return;
        }
    };
    for entry in entries.flatten() {
        let child = entry.path();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() && !is_skipped_dir(&child) => {
                collect_graphql_glob(root, &child, matcher, files, warnings);
            }
            Ok(ft) if ft.is_file() => {
                if let Ok(rel) = child.strip_prefix(root) {
                    let rel_str = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join("/");
                    if matcher.is_match(&rel_str) {
                        files
                            .entry(child.components().collect())
                            .or_insert(FileRole::GraphQlQuery);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Index query paths once per consumer. Validation depends only on the paths;
/// attaching documents reads the contents of the files that actually matched.
#[salsa::tracked(returns(ref))]
fn query_files(db: &dyn Db, ws: Workspace, root_dir: String) -> BTreeMap<String, SourceFile> {
    let root = Path::new(&root_dir);
    let mut files = BTreeMap::new();
    for &file in ws.files(db) {
        let role = file.role(db);
        if role != FileRole::GraphQlQuery {
            continue;
        }
        let path = Path::new(file.path(db));
        let rel = if root_dir.is_empty() {
            path
        } else {
            let Ok(r) = path.strip_prefix(root) else {
                continue;
            };
            r
        };
        if rel.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some("encore_gen" | "encore.gen" | "node_modules")
            )
        }) {
            continue;
        }
        let rel_str = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        files.entry(rel_str).or_insert(file);
    }
    files
}

/// A literal may name a file (of any extension) or a directory of GraphQL
/// files. Keep the two lookups separate so siblings sorting before the slash
/// (e.g. `queries-old` before `queries/`) cannot hide the directory.
fn matches<'a>(
    files: &'a BTreeMap<String, SourceFile>,
    pattern: &str,
) -> Box<dyn Iterator<Item = (&'a String, &'a SourceFile)> + 'a> {
    let norm = normalize_rel(pattern);
    if is_glob(&norm) {
        let Ok(glob) = globset::Glob::new(&norm) else {
            return Box::new(std::iter::empty());
        };
        let matcher = glob.compile_matcher();
        return Box::new(files.iter().filter(move |(path, _)| matcher.is_match(path)));
    }

    let exact = files.get_key_value(&norm);
    let prefix = format!("{norm}/");
    let children = files
        .range(prefix.clone()..)
        .take_while(move |(path, _)| path.starts_with(&prefix))
        .filter(|(path, _)| is_graphql_file(Path::new(path)));
    Box::new(exact.into_iter().chain(children))
}

/// Resolves `patterns` against the Salsa workspace's files under `root_dir`,
/// returning deduplicated [`ir::GraphQlDocument`]s sorted by relative path.
pub(crate) fn match_workspace_documents(
    db: &dyn Db,
    ws: Workspace,
    root_dir: &str,
    patterns: &[String],
) -> Vec<ir::GraphQlDocument> {
    let files = query_files(db, ws, root_dir.to_owned());
    let matched: BTreeMap<_, _> = patterns.iter().flat_map(|p| matches(files, p)).collect();
    matched
        .into_iter()
        .map(|(path, file)| ir::GraphQlDocument {
            path: path.clone(),
            source: file.text(db).clone(),
        })
        .collect()
}

/// Checks whether a single pattern matches at least one workspace file under
/// `root_dir`.
pub(crate) fn pattern_has_matches(
    db: &dyn Db,
    ws: Workspace,
    root_dir: &str,
    pattern: &str,
) -> bool {
    matches(query_files(db, ws, root_dir.to_owned()), pattern)
        .next()
        .is_some()
}
