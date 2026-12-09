//! The protoc plugins the client generators run, as the daemon runs them
//! (parser ADR 0019): each is a component (`protoc-gen/go`, `protoc-gen/es`,
//! `protoc-gen/py`), installed when a client first needs it as `postgres`
//! is for a database, when `components.auto-install` allows it, and run with
//! the consumer's own runtime:
//!
//! - `protoc-gen-go` is a native binary, run as it is.
//! - `protoc-gen-es` is one script, run with Bun when the consumer's
//!   package manager is Bun (its `package.json`'s `packageManager`, else
//!   its lockfile, as the daemon picks the tool that runs its scripts), and
//!   with Node.js otherwise; with the other when that one is not on `PATH`.
//!   Its output is the same on either.
//! - `protoc-gen-py` is pure Python, run with the consumer's Python: through
//!   the package manager its lockfile names, as its service is run
//!   (`uv run --no-sync python`, `poetry run python`, …). Without one, uv
//!   picks a Python new enough for protobuf-py (3.11), installing it if it
//!   must, and only without uv is it `python3`, which the plugin checks.
//!   `uv` is told not to sync, since nothing of the environment is needed
//!   but the interpreter.
//!
//! Each runs in the consumer's directory, which is how its tool finds its
//! environment. Generation runs off the async workers, so the install it
//! may wait for is driven from a thread of its own, on the daemon's runtime.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use encore_clientgen::plugin::{self, Plugin, Plugins};
use encore_lib::components::Platform;
use encore_parser::ir::ServiceLang;

use crate::components::Installer;
use crate::daemon::{js, python};

/// Runs the plugins for one consumer, in `root`, whose clients are in
/// `lang`.
pub struct ComponentPlugins {
    root: PathBuf,
    lang: ServiceLang,
    installer: Arc<Installer>,
}

impl ComponentPlugins {
    pub fn new(root: PathBuf, lang: ServiceLang, installer: Arc<Installer>) -> Self {
        ComponentPlugins {
            root,
            lang,
            installer,
        }
    }

    /// Where `plugin`'s component is installed, installing it first if it
    /// is not.
    fn installed(&self, plugin: Plugin) -> Result<PathBuf, String> {
        let component = plugin.component();
        let platform = Platform::host();
        let entry = self
            .installer
            .manifest()
            .get(component)
            .cloned()
            .ok_or_else(|| {
                format!("component {component:?} is not available in this version of Encore")
            })?;
        if let Some(found) = self.installer.installed(&entry, platform) {
            found.touch();
            return Ok(found.dir);
        }
        let installer = self.installer.clone();
        let installed = block_on(async move { installer.need_entry(&entry, platform).await })
            .map_err(|err| {
                format!(
                    "failed to install component {component} (required for {} gRPC client \
                     generation): {err}. Install it with `encore component add {component}`",
                    super::generate::clientgen_lang(self.lang)
                )
            })?;
        Ok(installed.dir)
    }

    /// The runtime `plugin`'s script runs with, for this consumer.
    fn runtime(&self, plugin: Plugin) -> Vec<OsString> {
        let argv: Vec<&str> = match plugin {
            Plugin::Go => Vec::new(),
            Plugin::Es => {
                let bun = js::JsTool::detect(&self.root) == js::JsTool::Bun;
                let (first, other) = if bun {
                    ("bun", "node")
                } else {
                    ("node", "bun")
                };
                match which::which(first).is_err() && which::which(other).is_ok() {
                    true => vec![other],
                    false => vec![first],
                }
            }
            Plugin::Py => match python::PythonTool::detect(&self.root) {
                python::PythonTool::Uv => vec!["uv", "run", "--no-sync", "python"],
                python::PythonTool::Poetry => vec!["poetry", "run", "python"],
                python::PythonTool::Pipenv => vec!["pipenv", "run", "python"],
                python::PythonTool::Pdm => vec!["pdm", "run", "python"],
                // No package manager names an interpreter: uv picks one new
                // enough, installing it if it must, rather than whatever
                // `python3` is on `PATH`, which may predate protobuf-py.
                python::PythonTool::Plain if which::which("uv").is_ok() => {
                    vec!["uv", "run", "--no-project", "--python", ">=3.11", "python"]
                }
                python::PythonTool::Plain => vec![if cfg!(windows) { "python" } else { "python3" }],
            },
        };
        argv.into_iter().map(OsString::from).collect()
    }
}

impl Plugins for ComponentPlugins {
    fn run(&self, plugin: Plugin, request: &[u8]) -> Result<Vec<u8>, String> {
        let dir = self.installed(plugin)?;
        let mut command = plugin::installed(plugin, &dir, &self.runtime(plugin));
        if self.root.is_dir() {
            command = command.current_dir(&self.root);
        }
        command.run(plugin, request)
    }
}

/// Runs `work` to its end from a thread that is no runtime's worker, on the
/// runtime of the calling thread when it has one (the daemon's), else on a
/// runtime of its own.
fn block_on<T: Send>(work: impl std::future::Future<Output = T> + Send) -> T {
    let handle = tokio::runtime::Handle::try_current().ok();
    std::thread::scope(|s| {
        s.spawn(move || match handle {
            Some(handle) => handle.block_on(work),
            None => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime for a component install")
                .block_on(work),
        })
        .join()
        .expect("a component install panicked")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_runs_with_the_consumer_s_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = |root: &std::path::Path, lang| {
            ComponentPlugins::new(root.to_path_buf(), lang, Installer::global())
        };
        let py = dir.path().join("py");
        std::fs::create_dir_all(&py).unwrap();
        std::fs::write(py.join("uv.lock"), "").unwrap();
        assert_eq!(
            plugins(&py, ServiceLang::Python).runtime(Plugin::Py),
            ["uv", "run", "--no-sync", "python"]
        );
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let python = plugins(&plain, ServiceLang::Python).runtime(Plugin::Py);
        if which::which("uv").is_ok() {
            assert_eq!(
                python,
                ["uv", "run", "--no-project", "--python", ">=3.11", "python"]
            );
        } else {
            assert!(python == ["python3"] || python == ["python"], "{python:?}");
        }
        assert!(
            plugins(&plain, ServiceLang::Go)
                .runtime(Plugin::Go)
                .is_empty()
        );

        let ts = dir.path().join("ts");
        std::fs::create_dir_all(&ts).unwrap();
        std::fs::write(ts.join("bun.lock"), "").unwrap();
        let bun = plugins(&ts, ServiceLang::TypeScript).runtime(Plugin::Es);
        // Bun, unless only Node.js is there to run it.
        let only_node = which::which("bun").is_err() && which::which("node").is_ok();
        assert_eq!(bun, [if only_node { "node" } else { "bun" }]);
    }

    /// The plugins `cargo xtask stage-components` staged, run as the daemon
    /// runs them, when they are staged (the client generators' tests need
    /// them; these only check the daemon runs them).
    #[test]
    fn a_staged_plugin_runs_from_its_component() {
        let store = std::env::var_os("ENCORE_COMPONENTS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/components")
            });
        let installer = Arc::new(Installer::new(
            Some(encore_lib::components::Store::at(&store)),
            "http://127.0.0.1:9".to_string(),
            encore_lib::components::Manifest::current().clone(),
        ));
        let dir = tempfile::tempdir().unwrap();
        // `syntax = "proto3"; message X { string s = 1; }`
        let set = prost::Message::encode_to_vec(&prost_types::FileDescriptorSet {
            file: vec![prost_types::FileDescriptorProto {
                name: Some("x.proto".into()),
                syntax: Some("proto3".into()),
                message_type: vec![prost_types::DescriptorProto {
                    name: Some("X".into()),
                    field: vec![prost_types::FieldDescriptorProto {
                        name: Some("s".into()),
                        number: Some(1),
                        label: Some(prost_types::field_descriptor_proto::Label::Optional as i32),
                        r#type: Some(prost_types::field_descriptor_proto::Type::String as i32),
                        json_name: Some("s".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        });
        for (plugin, lang, parameter) in [
            (Plugin::Go, ServiceLang::Go, "Mx.proto=example.com/x"),
            (Plugin::Es, ServiceLang::TypeScript, "target=ts"),
        ] {
            let entry = installer
                .manifest()
                .get(plugin.component())
                .unwrap()
                .clone();
            if installer.installed(&entry, Platform::host()).is_none() {
                eprintln!(
                    "{} is not staged in {}: not running it",
                    plugin.component(),
                    store.display()
                );
                continue;
            }
            let plugins = ComponentPlugins::new(dir.path().to_path_buf(), lang, installer.clone());
            let files = plugin::run(
                &plugins,
                plugin,
                &plugin::Request {
                    descriptor_set: &set,
                    files: &["x.proto".to_string()],
                    parameter,
                },
            )
            .unwrap();
            assert!(!files.is_empty(), "{plugin}");
        }
    }

    #[test]
    fn a_missing_component_says_how_to_add_it() {
        // A store with nothing in it, and nowhere to download from.
        let dir = tempfile::tempdir().unwrap();
        let installer = Arc::new(Installer::new(
            Some(encore_lib::components::Store::at(dir.path())),
            "http://127.0.0.1:9".to_string(),
            encore_lib::components::Manifest::current().clone(),
        ));
        let plugins = ComponentPlugins::new(dir.path().to_path_buf(), ServiceLang::Go, installer);
        let err = plugins.run(Plugin::Go, b"").unwrap_err();
        assert!(
            err.contains("protoc-gen/go") && err.contains("encore component add protoc-gen/go"),
            "{err}"
        );
    }
}
