//! `encore migrate`: moving an existing backend's services onto the Infra
//! SDK, one at a time, with coding agents the daemon runs over ACP and the
//! developer deciding what moves and when. See DESIGN.md beside this file.
//!
//! - [`record`]: the migration's record — the journal in the checkout, the
//!   state folded from it, and the rules what agents report is checked
//!   against.
//! - [`runner`]: the daemon's part of a migration, one per checkout: drives
//!   the agents, runs the checks, tells clients what happens.
//! - [`tools`]: the migration's own MCP server, which the agents report, ask
//!   and talk to each other through.
//! - [`acp`], [`agents`]: talking to a coding agent, and finding the ones a
//!   developer has.
//! - [`checks`], [`snapshot`], [`store`], [`playbook`]: what the runner is
//!   made of.
//! - [`v1meta`], [`v1baseline`]: reading an Encore v1 app's services, and
//!   what they do, through the bundled v1.

pub(crate) mod acp;
pub(crate) mod agents;
pub(crate) mod checks;
pub(crate) mod node;
pub(crate) mod playbook;
pub(crate) mod record;
pub(crate) mod runner;
pub(crate) mod snapshot;
pub(crate) mod store;
pub(crate) mod tools;
pub(crate) mod v1baseline;
pub(crate) mod v1meta;
pub(crate) mod v1rules;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use runner::{Deps, Runner};
use v1rules::Lang;

use super::DaemonService;
use super::app_registry::AppRegistry;
use super::store::DaemonStore;

/// An HTTP client for what a migration downloads (the ACP registry, agents,
/// Node.js): rustls with the webpki and system roots, as Encore's other clients
/// have.
/// `reqwest::Client::new()` would verify with the operating system's verifier
/// instead, which trusts neither the webpki roots nor `SSL_CERT_FILE` on macOS
/// and Windows.
pub(crate) fn http() -> reqwest::Client {
    encore_platform::tls::http_client()
        .build()
        .expect("the HTTP client builds")
}

/// Where the services' worktrees are made: `ENCORE_MIGRATE_WORKTREES`, else
/// `worktrees` in [`encore_lib::paths::encore_home_dir`] (`~/.encore`) —
/// outside every repository, and with no space in it (a path with one trips
/// up build scripts).
fn worktrees_dir() -> PathBuf {
    match std::env::var_os("ENCORE_MIGRATE_WORKTREES") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => encore_lib::paths::encore_home_dir()
            .unwrap_or_else(|| std::env::temp_dir().join(".encore"))
            .join("worktrees"),
    }
}

/// Where an agent session reaches the migration's MCP server: this, then its
/// token.
pub(crate) const MCP_ENDPOINT: &str = "/mcp/migration";

/// The migrations on this machine: a runner for each checkout that has been
/// asked about, made when it first is.
pub(crate) struct Migrations {
    deps: Arc<Deps>,
    runners: Mutex<HashMap<PathBuf, Arc<Runner>>>,
}

impl Migrations {
    pub(crate) fn new(
        daemon: DaemonService,
        db: Arc<DaemonStore>,
        apps: Option<Arc<AppRegistry>>,
        http: Arc<std::sync::OnceLock<String>>,
    ) -> Self {
        Self {
            deps: Arc::new(Deps {
                daemon,
                store: store::Store::new(db),
                apps,
                http,
                registry: tokio::sync::OnceCell::new(),
                connect: runner::Connect::Registry,
                worktrees: worktrees_dir(),
                v1: runner::V1::Bundled,
            }),
            runners: Mutex::default(),
        }
    }

    /// The runner of the checkout `path` is in: the app around it, or — for a
    /// backend not on Encore yet, which has no `encore.app.json` — the directory
    /// itself.
    pub(crate) fn runner(&self, path: &Path) -> Result<Arc<Runner>, String> {
        let root = match encore_lib::paths::find_app_root(path) {
            Ok((root, _)) => root,
            Err(_) => path.to_path_buf(),
        };
        if !root.is_dir() {
            return Err(format!("{} is not a directory", root.display()));
        }
        let root = encore_lib::paths::canonicalize(&root).unwrap_or(root);
        let mut runners = self.runners.lock().expect("migrations poisoned");
        if let Some(runner) = runners.get(&root) {
            return Ok(runner.clone());
        }
        let runner = Runner::new(root.clone(), self.deps.clone())?;
        runners.insert(root, runner.clone());
        Ok(runner)
    }

    /// Whether a migration of any checkout has something running.
    pub(crate) fn running(&self) -> bool {
        self.runners
            .lock()
            .expect("migrations poisoned")
            .values()
            .any(|runner| runner.running())
    }

    /// The token `session` of the runner's migration reaches its MCP server
    /// with, made if it has none.
    #[cfg(test)]
    pub(crate) fn token(&self, runner: &Runner, session: &str) -> String {
        self.deps
            .store
            .agent_session(&runner.key(), session, "claude-acp")
            .unwrap()
            .token
    }

    /// The runner and session a migration MCP server token was given to.
    pub(crate) fn by_token(&self, token: &str) -> Option<(Arc<Runner>, String)> {
        let session = self.deps.store.by_token(token).ok()??;
        let found = self
            .runners
            .lock()
            .expect("migrations poisoned")
            .values()
            .find(|r| r.key() == session.key)
            .cloned();
        let runner = match found {
            Some(runner) => runner,
            None => {
                let apps = self.deps.apps.as_ref()?;
                let workspace = apps
                    .workspaces(&session.key.app_key)
                    .ok()?
                    .into_iter()
                    .find(|w| w.name == session.key.workspace)?;
                self.runner(Path::new(&workspace.root)).ok()?
            }
        };
        Some((runner, session.session))
    }
}

/// The language of the Encore v1 app at `root`, if it is one: it requires
/// `encore.dev` in its `go.mod` or its `package.json`. `Err` when it requires
/// it in both, which is not an app this can upgrade.
pub(crate) fn v1_lang(root: &Path) -> Result<Option<Lang>, String> {
    match crate::v1::encore_v1_sdks(root) {
        (true, true) => Err(format!(
            "{} requires `encore.dev` in both go.mod and package.json: an app with both Go and \
             TypeScript v1 code can't be upgraded in one migration. Remove the one it doesn't \
             use, then try again",
            root.display()
        )),
        (true, false) => Ok(Some(Lang::TypeScript)),
        (false, true) => Ok(Some(Lang::Go)),
        (false, false) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(package: Option<&str>, go_mod: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        if let Some(package) = package {
            std::fs::write(dir.path().join("package.json"), package).unwrap();
        }
        if let Some(go_mod) = go_mod {
            std::fs::write(dir.path().join("go.mod"), go_mod).unwrap();
        }
        dir
    }

    #[test]
    fn a_package_json_with_encore_dev_is_typescript() {
        let dir = app(Some(r#"{"dependencies": {"encore.dev": "^1.58.0"}}"#), None);
        assert_eq!(v1_lang(dir.path()), Ok(Some(Lang::TypeScript)));
    }

    #[test]
    fn a_half_ported_app_is_still_v1() {
        let dir = app(
            Some(r#"{"dependencies": {"encore.dev": "^1.58.0", "@encore.dev/sdk": "^2.0.0"}}"#),
            None,
        );
        assert_eq!(v1_lang(dir.path()), Ok(Some(Lang::TypeScript)));
    }

    #[test]
    fn a_go_mod_with_encore_dev_is_go() {
        let dir = app(None, Some("module app\n\nrequire encore.dev v1.46.0\n"));
        assert_eq!(v1_lang(dir.path()), Ok(Some(Lang::Go)));
    }

    #[test]
    fn both_languages_are_refused() {
        let dir = app(
            Some(r#"{"dependencies": {"encore.dev": "^1.58.0"}}"#),
            Some("module app\n\nrequire encore.dev v1.46.0\n"),
        );
        assert!(v1_lang(dir.path()).unwrap_err().contains("both"));
    }

    #[test]
    fn a_v2_app_is_not_v1() {
        let dir = app(
            Some(
                r#"{"dependencies": {"@encore.dev/sdk": "^2.0.0", "@encore.dev/framework": "^2.0.0"}}"#,
            ),
            None,
        );
        assert_eq!(v1_lang(dir.path()), Ok(None));
    }

    #[test]
    fn an_app_without_manifests_is_not_v1() {
        let dir = app(None, None);
        assert_eq!(v1_lang(dir.path()), Ok(None));
        let dir = app(Some("not json"), None);
        assert_eq!(v1_lang(dir.path()), Ok(None));
    }
}
