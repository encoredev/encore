//! Which container CLI the daemon shells out to.
//!
//! Encore prefers `docker`, but falls back to `podman` when the `docker` binary
//! is not on `PATH`, so a Podman-only machine works without configuration. The
//! two are close enough that most commands are identical (`load`, `tag`, `push`,
//! `run`, `pull`, `volume …`); where they diverge — notably `buildx`'s output
//! flags — callers branch on [`Engine`] rather than assuming Docker.

use std::ffi::OsStr;
use std::path::Path;
use std::sync::OnceLock;

/// A container CLI available on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Docker,
    Podman,
}

impl Engine {
    /// The binary to invoke.
    pub fn binary(self) -> &'static str {
        match self {
            Engine::Docker => "docker",
            Engine::Podman => "podman",
        }
    }

    /// The human-facing product name, for messages.
    pub fn name(self) -> &'static str {
        match self {
            Engine::Docker => "Docker",
            Engine::Podman => "Podman",
        }
    }
}

impl std::fmt::Display for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.binary())
    }
}

/// The container CLI to use, resolved against *this process's* `PATH`:
/// `docker` if it is there, otherwise `podman`. `None` when neither is
/// installed.
///
/// Probed once per process, which is sound only because this process's own
/// `PATH` cannot change. Work done on behalf of a client that supplied its own
/// environment must use [`engine_in`] instead — a daemon's `PATH` and its
/// caller's routinely differ, and resolving against the wrong one can pick an
/// engine the caller doesn't have.
pub fn engine() -> Option<Engine> {
    static RESOLVED: OnceLock<Option<Engine>> = OnceLock::new();
    *RESOLVED.get_or_init(|| engine_in(std::env::var_os("PATH").as_deref()))
}

/// The container CLI available on `path`, a `PATH`-formatted list of
/// directories. `None` when neither engine is on it (including when `path` is
/// `None`).
///
/// Uncached, unlike [`engine()`]: the answer is only valid for the `PATH` it
/// was asked about, and a daemon serves clients with differing ones. The probe
/// is a walk over a handful of directories, and a build shells out only a few
/// times, so re-walking costs little.
pub fn engine_in(path: Option<&OsStr>) -> Option<Engine> {
    [Engine::Docker, Engine::Podman]
        .into_iter()
        .find(|e| on_path(e.binary(), path))
}

/// Whether `bin` resolves to an executable on `path`.
///
/// This deliberately does not run the binary: probing with `--version` would
/// make resolution cost a process spawn, and a container CLI that is installed
/// but whose daemon is down still needs to be *found* so the caller can report
/// "the daemon is not running" rather than "not installed".
fn on_path(bin: &str, path: Option<&OsStr>) -> bool {
    let Some(path) = path else {
        return false;
    };
    std::env::split_paths(path).any(|dir| {
        if dir.as_os_str().is_empty() {
            return false;
        }
        let candidate = dir.join(bin);
        if is_executable(&candidate) {
            return true;
        }
        // Windows carries the extension in PATHEXT; `.exe` covers both CLIs.
        cfg!(windows) && is_executable(&candidate.with_extension("exe"))
    })
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_and_name_are_distinct_per_engine() {
        assert_eq!(Engine::Docker.binary(), "docker");
        assert_eq!(Engine::Podman.binary(), "podman");
        assert_eq!(Engine::Docker.to_string(), "docker");
        assert_eq!(Engine::Podman.name(), "Podman");
    }

    #[test]
    fn on_path_finds_an_executable_and_rejects_a_plain_file() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("encore-probe-exe");
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();
        let plain = dir.path().join("encore-probe-plain");
        std::fs::write(&plain, b"not executable").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        // The PATH to probe is a parameter, so no process-global override
        // (and no racing with other tests) is needed.
        let path = dir.path().as_os_str();
        let found_exe = on_path("encore-probe-exe", Some(path));
        let found_plain = on_path("encore-probe-plain", Some(path));
        let found_missing = on_path("encore-probe-absent", Some(path));

        assert!(found_exe, "an executable on PATH should be found");
        assert!(!found_missing, "a missing binary should not be found");
        #[cfg(unix)]
        assert!(!found_plain, "a non-executable file should not count");
    }
}
