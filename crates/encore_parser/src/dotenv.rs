//! The environment variables the app's `.env` files set (ADR 0012).
//!
//! The `.env` and `.env.local` at the app root set variables for the whole
//! app, and those beside a service's `encore.service.json` for that service.
//! In each directory `.env.local` takes precedence over `.env`, and `$NAME`
//! resolves within the two files alone, never against the environment the
//! parser runs in: a value is the same wherever the app is built. The files
//! are ordinary workspace inputs ([`FileRole::DotEnv`]); one anywhere else
//! sets nothing.
//!
//! A value may read secrets, where a file writes `${secret:<name>}`
//! ([`encore_lib::dotenv::Value`]): each is resolved where a process of the
//! service starts, from the secrets given to that service, so every service a
//! variable is given to must have the secret — its own of that name, or a
//! shared or global one ([`validate_dotenv`]) — and being given the variable
//! counts as reading it ([`secret_reads`], for the service's usage).
//!
//! A name Encore sets for the app's processes itself (`ENCORE_*`, `PORT`) is
//! left out of the metadata, with a warning unless an `.env` file is expected
//! to set it (`PORT`, `ENCORE_LISTEN_ADDR`, where a program run without Encore
//! listens): no process of a service is ever given it, `encore run` setting its own and the supervisor refusing one, so
//! the metadata records only what a service is given. A command `encore exec`
//! runs is no service's process, so what it reads from disk ([`read`]) keeps
//! them.
//!
//! ```text
//!   scope_vars(ws, scope)   one directory's two files, parsed and merged,
//!        │                  positioned, with what is wrong with them
//!        ├──► dotenv_vars(ws)      the span-free values, for the metadata
//!        ├──► dotenv_locations(ws) where each is set, for `defined_at`
//!        ▼
//!   secret_reads(ws)        the secrets each service's values read
//!        ▼
//!   validate_dotenv(ws)     the diagnostics
//! ```

use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use salsa::Accumulator;

use crate::FileInput;
use crate::db::{Database, Db};
use crate::ir::{
    Diagnostic, DotEnvValue, DotEnvVar, ErrorCode, SecretScope, Severity, SourceLocation,
    SourceRange,
};
use crate::queries::{Diag, FileRole, SourceFile, Workspace, app_manifest_file, app_services};
use crate::usage::{line_starts, location};

pub use encore_lib::dotenv::{FILES, Value};
use encore_runtimecfg::env_vars::is_reserved;

/// Whose a directory's `.env` files are: the app's, or a service's.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, salsa::Update)]
pub struct Scope {
    /// The service; `None` for the app root.
    pub service: Option<String>,
    /// The directory the files are in, as workspace paths are.
    pub dir: String,
}

/// The directories whose `.env` files set variables, app root first: the app
/// root, when the app has an `encore.app.json`, and each service's root other
/// than the app root (a service rooted there shares the app's files). Depends
/// on the parse alone.
#[salsa::tracked(returns(ref))]
pub fn scopes(db: &dyn Db, ws: Workspace) -> Vec<Scope> {
    let root = app_manifest_file(db, ws).and_then(|manifest| {
        Path::new(manifest.path(db))
            .parent()
            .map(|dir| dir.to_string_lossy().into_owned())
    });
    let mut out: Vec<Scope> = root
        .iter()
        .map(|dir| Scope {
            service: None,
            dir: dir.clone(),
        })
        .collect();
    for service in app_services(db, ws) {
        if service.root_dir.is_empty() || Some(&service.root_dir) == root.as_ref() {
            continue;
        }
        out.push(Scope {
            service: Some(service.name.clone()),
            dir: service.root_dir.clone(),
        });
    }
    out
}

/// One variable a scope's files set, where its value comes from.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct ScopeVar {
    pub name: String,
    pub value: DotEnvValue,
    pub location: SourceLocation,
    /// The lines that set it.
    pub range: SourceRange,
}

/// What a scope's files set, by name, and what is wrong with them.
#[derive(Debug, Clone, Default, PartialEq, salsa::Update)]
pub struct ScopeVars {
    pub vars: Vec<ScopeVar>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Index only the workspace's dotenv files once for all scopes. Keep the
/// first file at each equivalent path, including paths containing `./`.
/// A text edit only affects the scope that reads the file.
#[salsa::tracked(returns(ref))]
fn dotenv_files(db: &dyn Db, ws: Workspace) -> BTreeMap<PathBuf, SourceFile> {
    let mut files = BTreeMap::new();
    for &file in ws.files(db) {
        if file.role(db) == FileRole::DotEnv {
            files.entry(PathBuf::from(file.path(db))).or_insert(file);
        }
    }
    files
}

/// The byte range of lines `first..=last` (1-based) of `text`, without the
/// final line break.
fn line_range(text: &str, starts: &[u32], first: usize, last: usize) -> (u32, u32) {
    let end = text.len() as u32;
    let lo = starts.get(first - 1).copied().unwrap_or(end);
    let mut hi = starts.get(last).map_or(end, |next| next - 1).max(lo);
    if hi > lo && text.as_bytes()[hi as usize - 1] == b'\r' {
        hi -= 1;
    }
    (lo, hi)
}

/// What `scope`'s `.env` and `.env.local` set, the latter's values over the
/// former's, sorted by name; and what is wrong with them. A file that does not
/// parse sets nothing.
#[salsa::tracked(returns(ref))]
pub fn scope_vars(db: &dyn Db, ws: Workspace, scope: Scope) -> ScopeVars {
    let files = dotenv_files(db, ws);
    if files.is_empty() {
        return ScopeVars::default();
    }
    let mut out = ScopeVars::default();
    let mut vars: BTreeMap<String, ScopeVar> = BTreeMap::new();
    // What the files set so far, which `$NAME` in a later one resolves to.
    let mut lower: BTreeMap<String, Value> = BTreeMap::new();
    let none = BTreeMap::new();
    for name in FILES {
        let Some(&file) = files.get(&Path::new(&scope.dir).join(name)) else {
            continue;
        };
        let text = file.text(db);
        // Empty and comment-only files need no source ranges.
        let starts = LazyCell::new(|| line_starts(db, file));
        let range = |first: usize, last: usize| {
            let (lo, hi) = line_range(text, &starts, first, last);
            SourceRange::new(file.file_id(db), lo, hi)
        };
        let parse_scope = encore_lib::dotenv::Scope {
            overrides: &none,
            lower: &lower,
        };
        let entries = match encore_lib::dotenv::parse_entries(text, &parse_scope) {
            Ok(entries) => entries,
            Err((line, message)) => {
                out.diagnostics.push(Diagnostic::error(
                    ErrorCode::InvalidDotEnv,
                    format!("{}: {message}", file.path(db)),
                    Some(range(line, line)),
                ));
                continue;
            }
        };
        for entry in entries {
            let at = range(entry.line, entry.end_line);
            for undefined in &entry.undefined {
                out.diagnostics.push(Diagnostic::warning(
                    ErrorCode::UndefinedDotEnvName,
                    format!(
                        "${undefined} is not defined earlier in this directory's .env files and \
                         will expand to an empty string (.env files do not read from the shell \
                         environment)"
                    ),
                    Some(at),
                ));
            }
            if is_reserved(&entry.key) && !EXPECTED.contains(&entry.key.as_str()) {
                out.diagnostics.push(Diagnostic::warning(
                    ErrorCode::ReservedDotEnvName,
                    format!(
                        "{} is reserved by Encore (along with PORT and all ENCORE_* variables) \
                         and will not be passed to services",
                        entry.key
                    ),
                    Some(at),
                ));
            }
            lower.insert(entry.key.clone(), entry.value.clone());
            vars.insert(
                entry.key.clone(),
                ScopeVar {
                    name: entry.key,
                    value: DotEnvValue(entry.value),
                    location: location(db, file, at),
                    range: at,
                },
            );
        }
    }
    out.vars = vars.into_values().collect();
    out
}

/// Every variable the app's `.env` files give its services, span-free, in
/// [`scopes`] order and then by name: the metadata's. A name Encore sets
/// itself is left out ([`given`]).
#[salsa::tracked(returns(ref))]
pub fn dotenv_vars(db: &dyn Db, ws: Workspace) -> Vec<DotEnvVar> {
    all_vars(db, ws)
        .into_iter()
        .filter(|var| given(&var.name))
        .collect()
}

/// Every variable the app's `.env` files set, Encore's own names included, as
/// [`dotenv_vars`] lists them.
fn all_vars(db: &dyn Db, ws: Workspace) -> Vec<DotEnvVar> {
    scopes(db, ws)
        .iter()
        .flat_map(|scope| {
            scope_vars(db, ws, scope.clone())
                .vars
                .iter()
                .map(|var| DotEnvVar {
                    service: scope.service.clone(),
                    name: var.name.clone(),
                    value: var.value.clone(),
                })
        })
        .collect()
}

/// Where each of [`dotenv_vars`] is set, in the same order.
pub fn dotenv_locations(db: &dyn Db, ws: Workspace) -> Vec<SourceLocation> {
    scopes(db, ws)
        .iter()
        .flat_map(|scope| {
            scope_vars(db, ws, scope.clone())
                .vars
                .iter()
                .filter(|var| given(&var.name))
                .map(|var| var.location.clone())
        })
        .collect()
}

/// Whether a service's processes are given a variable named `name` that the
/// app's `.env` files set: any but the names Encore sets itself, which
/// `encore run` sets over the files' and the supervisor drops.
fn given(name: &str) -> bool {
    !is_reserved(name)
}

/// The names Encore sets itself that an `.env` file is expected to set: where
/// a program run without Encore listens. They are left out of the metadata as
/// the others are, but with no warning.
const EXPECTED: [&str; 2] = ["PORT", "ENCORE_LISTEN_ADDR"];

/// A secret a value given to a service reads, and where the variable is set.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct SecretRead {
    pub secret: String,
    pub variable: String,
    pub location: SourceLocation,
    pub range: SourceRange,
}

/// The secrets the `.env` values given to each service read, by service, in
/// [`scopes`] order: those of the app root's variables its own files don't set
/// too, and of its own. A name Encore sets itself is given to no service, so
/// what it reads is read by none.
#[salsa::tracked(returns(ref))]
pub fn secret_reads(db: &dyn Db, ws: Workspace) -> BTreeMap<String, Vec<SecretRead>> {
    let scopes = scopes(db, ws);
    // Only inherited templates need a shadow check. A service's literal
    // values still count as overrides, so keep its full sorted slice.
    let root: Vec<_> = scopes
        .iter()
        .find(|scope| scope.service.is_none())
        .into_iter()
        .flat_map(|scope| &scope_vars(db, ws, scope.clone()).vars)
        .filter(|var| var.value.as_text().is_none() && given(&var.name))
        .collect();
    let mut out = BTreeMap::new();
    for service in app_services(db, ws) {
        let own = scopes
            .iter()
            .find(|scope| scope.service.as_deref() == Some(service.name.as_str()))
            .map(|scope| scope_vars(db, ws, scope.clone()).vars.as_slice())
            .unwrap_or_default();
        let inherited = root
            .iter()
            .copied()
            .filter(|var| own.binary_search_by(|v| v.name.cmp(&var.name)).is_err());
        let reads: Vec<SecretRead> = inherited
            .chain(own.iter().filter(|var| given(&var.name)))
            .flat_map(|var| {
                var.value.secrets().map(|secret| SecretRead {
                    secret: secret.to_string(),
                    variable: var.name.clone(),
                    location: var.location.clone(),
                    range: var.range,
                })
            })
            .collect();
        if !reads.is_empty() {
            out.insert(service.name.clone(), reads);
        }
    }
    out
}

/// Reports what is wrong with the app's `.env` files: what they don't parse,
/// and a value reading a secret a service it is given to has none of.
#[salsa::tracked]
pub fn validate_dotenv(db: &dyn Db, ws: Workspace) {
    for scope in scopes(db, ws) {
        for diagnostic in &scope_vars(db, ws, scope.clone()).diagnostics {
            Diag(diagnostic.clone()).accumulate(db);
        }
    }

    let reads = secret_reads(db, ws);
    if reads.is_empty() {
        return;
    }
    let declared = crate::secrets::declared_secrets(db, ws);
    let shared = declared.get(&(SecretScope::Shared, None));
    let global = declared.get(&(SecretScope::Global, None));
    // Each line and secret once, naming every service that lacks it.
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct Line {
        path: String,
        line: u32,
        variable: String,
        secret: String,
    }
    let mut lacking: BTreeMap<Line, (SourceRange, Vec<String>)> = BTreeMap::new();
    for (service, reads) in reads {
        let own = declared.get(&(SecretScope::Service, Some(service.clone())));
        let available = [own, shared, global];
        for read in reads {
            if available
                .iter()
                .flatten()
                .any(|names| names.contains_key(&read.secret))
            {
                continue;
            }
            let key = Line {
                path: read.location.path.clone(),
                line: read.location.line_start,
                variable: read.variable.clone(),
                secret: read.secret.clone(),
            };
            lacking
                .entry(key)
                .or_insert_with(|| (read.range, Vec::new()))
                .1
                .push(service.clone());
        }
    }
    for (
        Line {
            variable, secret, ..
        },
        (at, services),
    ) in lacking
    {
        let services = services
            .iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(", ");
        Diag(Diagnostic::error(
            ErrorCode::UnknownDotEnvSecret,
            format!(
                "{variable} references undeclared secret \"{secret}\" for service{} {services}; \
                 declare it as a service-scoped or shared secret",
                if services.contains(',') { "s" } else { "" },
            ),
            Some(at),
        ))
        .accumulate(db);
    }
}

/// Whether `path` is an `.env` file by its name: one this module reads when it
/// is in a [`Scope`]'s directory.
pub fn is_dotenv_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| FILES.contains(&name))
}

/// The variables `vars` (a parse's [`dotenv_vars`]) set for a process of
/// `service`: the app root's, and the service's own over them. With `None`,
/// the app root's alone, for a process of the app that is no service's.
pub fn environment(vars: &[DotEnvVar], service: Option<&str>) -> BTreeMap<String, Value> {
    let mut env: BTreeMap<String, Value> = vars
        .iter()
        .filter(|var| var.service.is_none())
        .map(|var| (var.name.clone(), var.value.0.clone()))
        .collect();
    if let Some(service) = service {
        for var in vars
            .iter()
            .filter(|var| var.service.as_deref() == Some(service))
        {
            env.insert(var.name.clone(), var.value.0.clone());
        }
    }
    env
}

/// What the app's `.env` files set, read from disk by [`read`].
#[derive(Debug, Default)]
pub struct OnDisk {
    /// As a parse's [`dotenv_vars`], but with the names Encore sets for a
    /// service's processes too: a command `encore exec` runs is none of them.
    pub vars: Vec<DotEnvVar>,
    /// Each service's name and root.
    pub services: Vec<(String, PathBuf)>,
    /// Why a file sets nothing, each as `<path>:<line>: <message>`.
    pub errors: Vec<String>,
}

impl OnDisk {
    /// The service whose root holds `dir`, the innermost if roots nest.
    pub fn service_at(&self, dir: &Path) -> Option<&str> {
        self.services
            .iter()
            .filter(|(_, root)| dir.starts_with(root))
            .max_by_key(|(_, root)| root.components().count())
            .map(|(name, _)| name.as_str())
    }
}

/// What the `.env` files of the app at `app_root` set, read from its manifests
/// and the files alone, without parsing its sources: for a command that starts
/// a process of the app with no parse of its own (`encore exec`). Services are
/// found in the app root's tree, as the ignore rules leave it.
pub fn read(app_root: &Path) -> OnDisk {
    let mut files = Vec::new();
    let mut configs = Vec::new();
    for entry in crate::discover::app_walker(app_root).build().flatten() {
        let path = entry.path();
        let manifest = match path.file_name().and_then(|name| name.to_str()) {
            Some("encore.app.json") if path.parent() == Some(app_root) => true,
            Some("encore.service.json") => false,
            _ => continue,
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let path = path.to_string_lossy().into_owned();
        if manifest {
            files.push(FileInput::app_manifest(path, text));
        } else {
            configs.push((path.clone(), text.clone()));
            files.push(FileInput::encore_service(path, text));
        }
    }
    for path in crate::discover::dotenv_files(Some(app_root), &configs) {
        if let Some(text) = crate::discover::read_dotenv(&[app_root], &path) {
            files.push(FileInput::dotenv(path.to_string_lossy().into_owned(), text));
        }
    }

    let texts: Vec<(String, String)> = files
        .iter()
        .map(|f| (f.path.clone(), f.text.clone()))
        .collect();
    let mut db = Database::new();
    let ws = crate::build_workspace(&mut db, files);
    let mut errors = Vec::new();
    for scope in scopes(&db, ws) {
        for diagnostic in &scope_vars(&db, ws, scope.clone()).diagnostics {
            let (Severity::Error, Some(range)) = (diagnostic.severity, diagnostic.range) else {
                continue;
            };
            let (path, text) = &texts[range.file_id as usize];
            let line = text[..range.lo as usize].matches('\n').count() + 1;
            // The message begins with the path, which the line goes after.
            let message = diagnostic
                .message
                .strip_prefix(&format!("{path}: "))
                .unwrap_or(&diagnostic.message);
            errors.push(format!("{path}:{line}: {message}"));
        }
    }
    OnDisk {
        vars: all_vars(&db, ws),
        services: app_services(&db, ws)
            .iter()
            .map(|service| (service.name.clone(), PathBuf::from(&service.root_dir)))
            .collect(),
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_ranges_cover_whole_lines_without_their_break() {
        let mut db = Database::new();
        let text = "A=1\nB=\"two\nlinés\"\r\nC=3";
        let ws = crate::build_workspace(
            &mut db,
            vec![
                FileInput::app_manifest("/app/encore.app.json", "{}"),
                FileInput::dotenv("/app/.env", text),
            ],
        );
        let scope = scopes(&db, ws)[0].clone();
        let vars = &scope_vars(&db, ws, scope).vars;
        let ranges: Vec<_> = vars
            .iter()
            .map(|v| &text[v.range.lo as usize..v.range.hi as usize])
            .collect();
        assert_eq!(ranges, ["A=1", "B=\"two\nlinés\"", "C=3"]);
    }
}
