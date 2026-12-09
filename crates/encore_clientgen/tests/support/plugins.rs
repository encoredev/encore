//! The protoc plugins the generators run (`encore_clientgen::plugin`), as
//! `cargo xtask stage-components` stages them: the components
//! `components.toml` pins, installed for this machine in the component store
//! `ENCORE_COMPONENTS_DIR`, else the workspace's `target/components`. A test
//! that needs one fails, saying how to stage it, when it is not there.

// Each test crate uses its own part.
#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use encore_clientgen::plugin::{self, Commands, Plugin};

/// The workspace's root.
fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Where staged components are.
pub fn store() -> PathBuf {
    std::env::var_os("ENCORE_COMPONENTS_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace().join("target/components"))
}

/// The version `components.toml` pins of `plugin`'s component.
fn pinned(plugin: Plugin) -> String {
    let text = std::fs::read_to_string(workspace().join("components.toml")).unwrap();
    let pins: toml::Table = text.parse().unwrap();
    let (family, member) = plugin.component().split_once('/').unwrap();
    pins[family][member]["version"]
        .as_str()
        .unwrap_or_else(|| panic!("components.toml pins no {}", plugin.component()))
        .to_string()
}

/// This machine's platform, as the store names it.
fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        arch => arch,
    };
    format!("{os}-{arch}")
}

/// Where `plugin`'s pinned component is staged.
pub fn dir(plugin: Plugin) -> PathBuf {
    let version = pinned(plugin);
    let mut dir = store();
    for segment in plugin.component().split('/') {
        dir.push(segment);
    }
    let dir = dir.join(&version).join(platform());
    assert!(
        dir.join(".component.json").is_file(),
        "{} {version} is not staged in {}: stage the protoc plugins with \
         `cargo xtask stage-components` (into ENCORE_COMPONENTS_DIR, else \
         target/components)",
        plugin.component(),
        store().display(),
    );
    dir
}

/// The first of `candidates` that runs and passes `check` (`-c` code for a
/// Python, `--version` for the others).
fn first_that_runs(candidates: &[&str], args: &[&str]) -> Option<String> {
    candidates
        .iter()
        .find(|p| {
            Command::new(p)
                .args(args)
                .output()
                .is_ok_and(|o| o.status.success())
        })
        .map(|p| p.to_string())
}

/// What runs `plugin`'s script: Node.js (or Bun) for `protoc-gen-es`, a
/// Python 3.11 or later for `protoc-gen-py`.
pub fn runtime(plugin: Plugin) -> Vec<OsString> {
    let found = match plugin {
        Plugin::Go => return Vec::new(),
        Plugin::Es => first_that_runs(&["node", "bun"], &["--version"]),
        Plugin::Py => first_that_runs(
            &[
                "python3",
                "python3.14",
                "python3.13",
                "python3.12",
                "python3.11",
            ],
            &["-c", "import sys; sys.exit(sys.version_info < (3, 11))"],
        ),
    };
    let program = found.unwrap_or_else(|| {
        panic!(
            "running {plugin} needs {}",
            match plugin {
                Plugin::Es => "Node.js or Bun on PATH",
                _ => "a Python 3.11 or later on PATH",
            }
        )
    });
    vec![OsString::from(program)]
}

/// Runs `plugin` as staged.
pub fn command(plugin: Plugin) -> plugin::Command {
    plugin::installed(plugin, &dir(plugin), &runtime(plugin))
}

/// Every plugin, as staged.
pub fn staged() -> Commands {
    Plugin::ALL
        .into_iter()
        .fold(Commands::new(), |c, p| c.with(p, command(p)))
}
