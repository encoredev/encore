//! Build hooks (ADR 0011): the `before` and `after` commands a service's or
//! static frontend's `build` declares.
//!
//! Each is a command line run by the platform's shell (`sh -c` on Unix,
//! `cmd.exe /d /s /c` on Windows) in the unit's root, in the environment its
//! build commands run in, with the variables the hook gives over it. Its
//! output streams to the client as the build's own does, and one that fails
//! fails the unit's build, saying which hook of which unit it was.
//!
//! When they run is the caller's: around the strategy on the build host
//! (`stage`, a static frontend's build), and for an image `docker buildx`
//! builds, `build.before` on the host before the container build.

use std::path::Path;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use encore_parser::ir::{BuildHook, BuildHooks};

use super::strategy::{self, BuildError};
use super::{BuildEnv, BuildTx};

/// Which of a unit's hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Hook {
    /// Before the strategy builds, once the unit's packages are installed.
    Prebuild,
    /// Once the strategy has built.
    Postbuild,
}

impl Hook {
    /// Its key in the config, a service's and a static frontend's alike.
    pub(super) fn key(self) -> &'static str {
        match self {
            Hook::Prebuild => "build.before",
            Hook::Postbuild => "build.after",
        }
    }

    /// The unit's hook of this kind, if it has one.
    pub(super) fn of(self, hooks: &BuildHooks) -> Option<&BuildHook> {
        match self {
            Hook::Prebuild => hooks.prebuild.as_ref(),
            Hook::Postbuild => hooks.postbuild.as_ref(),
        }
    }
}

/// Where and how a unit's hooks run.
pub(super) struct HookCx<'a> {
    /// The unit, as errors name it: `service "web"`, `frontend "web"`.
    pub unit: String,
    /// Its root, where they run.
    pub dir: &'a Path,
    /// The environment its build commands run in.
    pub env: &'a BuildEnv,
    /// What Encore sets for its build commands over `env`, such as
    /// `ENCORE_OUTPUT_DIR`. A hook's own variables go over these.
    pub encore_env: Vec<(&'static str, String)>,
    pub tx: &'a BuildTx,
    pub cancel: &'a CancellationToken,
}

impl HookCx<'_> {
    /// Runs the unit's `which` hook of `hooks`, if it has one.
    pub(super) async fn run(&self, which: Hook, hooks: &BuildHooks) -> Result<(), BuildError> {
        let Some(hook) = which.of(hooks) else {
            return Ok(());
        };
        self.tx
            .status(format!("running {} hook: {}", which.key(), hook.command))
            .await;
        // The hook's own go over what Encore sets, which the parser keeps
        // them from naming but for one it may mean to change.
        let mut envs: Vec<(&str, String)> = self
            .encore_env
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        envs.extend(hook.env.iter().map(|(k, v)| (k.as_str(), v.clone())));
        let (cmd, program) = shell(&hook.command);
        strategy::run_prepared(
            cmd,
            program,
            self.dir,
            self.env,
            self.tx,
            self.cancel,
            &envs,
        )
        .await
        .map_err(|e| BuildError::Hook {
            hook: which.key(),
            unit: self.unit.clone(),
            why: match e {
                BuildError::CommandFailed(code) => {
                    format!("`{}` exited with code {code}", hook.command)
                }
                other => other.to_string(),
            },
        })
    }
}

/// The command running `line` with the platform's shell, and the shell's name
/// for errors.
#[cfg(not(windows))]
pub(crate) fn shell(line: &str) -> (Command, &'static str) {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(line);
    (cmd, "sh")
}

/// On Windows, `cmd.exe /d /s /c "<line>"`: with `/s`, cmd strips the outer
/// quotes and runs what is between them as written, which Rust's argument
/// quoting would not leave alone. `/d` skips AutoRun commands.
#[cfg(windows)]
pub(crate) fn shell(line: &str) -> (Command, &'static str) {
    let mut cmd = Command::new("cmd.exe");
    cmd.args(["/d", "/s", "/c"]).raw_arg(format!("\"{line}\""));
    (cmd, "cmd.exe")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn hooks(pre: &str, post: &str) -> BuildHooks {
        let hook = |command: &str| {
            (!command.is_empty()).then(|| BuildHook {
                command: command.to_string(),
                env: [("GREETING".to_string(), "hello".to_string())].into(),
            })
        };
        BuildHooks {
            prebuild: hook(pre),
            postbuild: hook(post),
        }
    }

    /// Runs `which` of `hooks` in `dir`, returning its result and the lines
    /// it sent the client.
    async fn run(
        dir: &Path,
        which: Hook,
        hooks: &BuildHooks,
    ) -> (Result<(), BuildError>, Vec<String>) {
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<Result<super::super::BuildMessage, tonic::Status>>(64);
        let collected = tokio::spawn(async move {
            let mut lines = Vec::new();
            while let Some(Ok(msg)) = rx.recv().await {
                if let Some(super::super::build_message::Msg::Output(out)) = msg.msg {
                    lines.push(String::from_utf8_lossy(&out.stdout).into_owned());
                    lines.push(String::from_utf8_lossy(&out.stderr).into_owned());
                }
            }
            lines
        });
        let result = {
            let tx = BuildTx::root(tx);
            let env = BuildEnv::default();
            let cancel = CancellationToken::new();
            let cx = HookCx {
                unit: "service \"web\"".to_string(),
                dir,
                env: &env,
                encore_env: vec![("ENCORE_SERVICE", "web".to_string())],
                tx: &tx,
                cancel: &cancel,
            };
            cx.run(which, hooks).await
        };
        (result, collected.await.unwrap())
    }

    #[tokio::test]
    async fn a_hook_is_a_shell_command_line_in_the_units_root() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = hooks(
            "echo \"$GREETING from $ENCORE_SERVICE\" > pre.txt && pwd >> pre.txt && echo said",
            "",
        );
        let (result, lines) = run(dir.path(), Hook::Prebuild, &hooks).await;
        result.unwrap();
        let written = std::fs::read_to_string(dir.path().join("pre.txt")).unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(
            written,
            format!("hello from web\n{}\n", root.display()),
            "it runs in the root, with its own and Encore's variables"
        );
        assert!(lines.iter().any(|l| l.contains("said")), "{lines:?}");
    }

    #[tokio::test]
    async fn a_unit_without_the_hook_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = hooks("touch pre.txt", "");
        let (result, _) = run(dir.path(), Hook::Postbuild, &hooks).await;
        result.unwrap();
        assert!(!dir.path().join("pre.txt").exists());
    }

    #[tokio::test]
    async fn a_failing_hook_says_which_and_whose() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = hooks("", "echo broken >&2; exit 3");
        let (result, lines) = run(dir.path(), Hook::Postbuild, &hooks).await;
        let err = result.unwrap_err();
        assert_eq!(
            err.to_string(),
            "the build.after hook of service \"web\" failed: \
             `echo broken >&2; exit 3` exited with code 3"
        );
        assert!(lines.iter().any(|l| l.contains("broken")), "{lines:?}");
    }
}
