//! The development checkout's `.env.local`.
//!
//! An installed Encore finds its parts relative to the binary (see
//! [`crate::toolchain`]). A development checkout cannot: `target/debug/encore`
//! has no `runtimes` or `sdk` beside it, so the runtime modules and the Infra
//! SDK have to be pointed at by hand. Doing that through the shell means every
//! terminal that runs `encore` needs the same exports set, and a build that
//! silently used the wrong SDK is a bad way to find out one of them was
//! missing.
//!
//! So the checkout records them in a `.env.local` at its root — gitignored,
//! since the paths are one developer's — and this reads it.
//!
//! Two ways in, for two different needs. [`var`] reads the file on demand and
//! is what [`crate::toolchain`] resolves through, so a path resolves for any
//! caller — including a test, which never runs a `main`. [`load`] copies the
//! file into the process environment, so everything *else* that goes looking
//! agrees with it.
//!
//! # Precedence
//!
//! A variable already set in the environment **wins**. The file is a default
//! for a checkout, not an override of what a caller asked for — otherwise a
//! one-off `ENCORE_SDK_PATH=… encore build` would be quietly ignored.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The file's name, at the root of the checkout.
pub const FILE_NAME: &str = ".env.local";

/// A variable's value: the environment first, then `.env.local`.
///
/// The read [`crate::toolchain`] uses, rather than [`std::env::var_os`]. Going
/// through here means the checkout's paths resolve for *any* caller — a test, a
/// library consumer — and not only for a process whose `main` remembered to
/// call [`load`]. Nothing is mutated, so it is sound to call at any time from
/// any thread.
pub fn var(key: &str) -> Option<OsString> {
    if let Some(value) = std::env::var_os(key).filter(|v| !v.is_empty()) {
        return Some(value);
    }
    file()
        .vars
        .get(key)
        .filter(|v| !v.is_empty())
        .map(OsString::from)
}

/// The file's path, if a checkout has one — for reporting where a value came
/// from.
pub fn path() -> Option<&'static Path> {
    file().path.as_deref()
}

/// The parsed file, read once.
struct File {
    path: Option<PathBuf>,
    vars: BTreeMap<String, String>,
}

fn file() -> &'static File {
    static FILE: OnceLock<File> = OnceLock::new();
    FILE.get_or_init(|| {
        let Some(path) = find() else {
            return File {
                path: None,
                vars: BTreeMap::new(),
            };
        };
        let vars = std::fs::read_to_string(&path)
            .map(|text| parse(&text))
            .unwrap_or_default();
        File {
            path: Some(path),
            vars,
        }
    })
}

/// Loads `.env.local` into the process environment, returning the file it read.
///
/// [`var`] already reads the file, so this is not what makes the paths resolve.
/// It is here so the *rest* of the environment agrees: a subprocess that reads
/// `ENCORE_RUNTIMES_PATH` itself, a log level a developer put in the file, anything
/// that goes looking without coming through this module.
///
/// `None` when there is no file, which is the normal case for an installed
/// Encore. Call it from `main` before spawning anything: the environment is
/// process state, and writing it once a thread exists is not sound.
pub fn load() -> Option<PathBuf> {
    let file = file();
    for (key, value) in &file.vars {
        // Already set: the caller's wins.
        if std::env::var_os(key).is_some_and(|v| !v.is_empty()) {
            continue;
        }
        // SAFETY: called from `main` before any thread is spawned, which is
        // what makes writing the process environment sound.
        unsafe { std::env::set_var(key, value) };
    }
    file.path.clone()
}

/// Finds the file by walking up from the executable.
///
/// From the executable rather than the working directory: the daemon runs with
/// the *application* as its working directory, which is somewhere else
/// entirely, while `target/debug/encore` is always inside the checkout.
fn find() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = crate::paths::canonicalize(&exe).unwrap_or(exe);
    for dir in exe.ancestors().skip(1) {
        let candidate = dir.join(FILE_NAME);
        if candidate.is_file() {
            return Some(candidate);
        }
        // A checkout root is recognizable, and stopping there keeps the walk
        // from reaching a `.env.local` of some unrelated project further up.
        if is_checkout_root(dir) {
            break;
        }
    }
    None
}

fn is_checkout_root(dir: &Path) -> bool {
    dir.join("crates").is_dir() && dir.join("xtask").is_dir()
}

/// Reads `KEY=VALUE` lines.
///
/// Deliberately small: this reads a file one developer wrote for their own
/// checkout, not a configuration format. Blank lines and `#` comments are
/// skipped, a leading `export` is allowed because people paste from their
/// shell, and a value may be quoted so a path with a space survives.
fn parse(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        out.insert(key.to_string(), value.to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_key_value_lines() {
        let vars = parse(
            "# a comment\n\
             \n\
             ENCORE_RUNTIMES_PATH=/tmp/runtimes\n\
             export ENCORE_SDK_PATH=/tmp/sdk\n",
        );
        assert_eq!(vars["ENCORE_RUNTIMES_PATH"], "/tmp/runtimes");
        // A leading `export` is allowed: people paste these from a shell.
        assert_eq!(vars["ENCORE_SDK_PATH"], "/tmp/sdk");
        assert_eq!(vars.len(), 2);
    }

    #[test]
    fn a_quoted_value_keeps_its_spaces() {
        let vars = parse("A=\"/tmp/with space\"\nB='/tmp/other space'\n");
        assert_eq!(vars["A"], "/tmp/with space");
        assert_eq!(vars["B"], "/tmp/other space");
    }

    #[test]
    fn a_value_may_contain_an_equals_sign() {
        // Only the first `=` separates, so a value that is itself an assignment
        // survives.
        let vars = parse("GOFLAGS=-ldflags=-s\n");
        assert_eq!(vars["GOFLAGS"], "-ldflags=-s");
    }

    #[test]
    fn junk_is_skipped_rather_than_failing() {
        // The file is one developer's note to themselves; refusing to start
        // over a stray line would not help them.
        let vars = parse("not an assignment\n=novalue\nA=1\n");
        assert_eq!(vars, BTreeMap::from([("A".to_string(), "1".to_string())]));
    }
}
