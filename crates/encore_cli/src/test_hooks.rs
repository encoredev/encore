//! A service's or static frontend's test hooks: the `before` and `after` of
//! its `test`, which `encore test` runs around its tests.
//!
//! Each is a command line run by the platform's shell (`sh -c` on Unix,
//! `cmd.exe /d /s /c` on Windows), as a build hook is, in the unit's root,
//! in the environment its test command gets with the hook's variables over
//! it. `before` runs to completion before the tests, and its failure fails
//! them without running them; `after` runs once they have passed, and its
//! failure fails them too. Tests that fail are not followed by `after`.

use std::process::Stdio;

use encore_parser::ir::Hook;

use crate::daemon::test::strategy::TestTarget;

/// Which of a service's test hooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Which {
    Before,
    After,
}

impl Which {
    fn key(self) -> &'static str {
        match self {
            Which::Before => "test.before",
            Which::After => "test.after",
        }
    }

    fn of(self, target: &TestTarget) -> Option<&Hook> {
        match self {
            Which::Before => target.hooks.before.as_ref(),
            Which::After => target.hooks.after.as_ref(),
        }
    }
}

/// How a hook's output reaches the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    /// As it is: the only service's, which has the terminal to itself.
    Inherit,
    /// Each line under a `[service]` prefix, as when several run at once.
    Prefixed,
}

/// Runs `target`'s `which` hook, if it has one. `Err` is the exit code its
/// tests fail with, having said why: the hook's, or 1 if it could not run.
pub(crate) async fn run(target: &TestTarget, which: Which, output: Output) -> Result<(), i32> {
    let Some(hook) = which.of(target) else {
        return Ok(());
    };
    let service = &target.service;
    eprintln!(
        "==> {service}: running {} hook: {}",
        which.key(),
        hook.command
    );
    let (mut cmd, _) = crate::daemon::build::hooks::shell(&hook.command);
    cmd.current_dir(dunce::simplified(&target.root_dir))
        .envs(&target.env)
        .envs(&hook.env)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if output == Output::Prefixed {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            eprintln!(
                "==> {service}: could not run {} hook `{}`: {err}",
                which.key(),
                hook.command
            );
            return Err(1);
        }
    };
    let pumps = [
        child
            .stdout
            .take()
            .map(|out| tokio::spawn(crate::pump_prefixed(out, service.clone(), false))),
        child
            .stderr
            .take()
            .map(|err| tokio::spawn(crate::pump_prefixed(err, service.clone(), true))),
    ];
    let status = child.wait().await;
    for pump in pumps.into_iter().flatten() {
        let _ = pump.await;
    }
    let code = match status {
        Ok(status) if status.success() => return Ok(()),
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    };
    eprintln!(
        "==> {service}: {} hook `{}` exited with code {code}",
        which.key(),
        hook.command
    );
    Err(code)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use encore_parser::ir::Hooks;

    fn target(dir: &std::path::Path, before: Option<&str>, after: Option<&str>) -> TestTarget {
        let hook = |command: &str| Hook {
            command: command.to_string(),
            env: [("GREETING".to_string(), "hello".to_string())].into(),
        };
        TestTarget {
            service: "users".to_string(),
            suite: false,
            root_dir: dir.to_path_buf(),
            command: vec!["true".to_string()],
            env: [("FROM_DOTENV".to_string(), "yes".to_string())].into(),
            language: "custom".to_string(),
            reports: None,
            hooks: Hooks {
                before: before.map(hook),
                after: after.map(hook),
            },
            failed: None,
            recursive: None,
        }
    }

    #[tokio::test]
    async fn a_hook_runs_its_line_in_the_root_with_the_tests_environment_and_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let target = target(
            dir.path(),
            Some("echo \"$GREETING $FROM_DOTENV\" > before.txt && pwd >> before.txt"),
            None,
        );
        run(&target, Which::Before, Output::Prefixed).await.unwrap();
        let written = std::fs::read_to_string(dir.path().join("before.txt")).unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(written, format!("hello yes\n{}\n", root.display()));
    }

    #[tokio::test]
    async fn a_failing_hook_fails_with_its_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let target = target(dir.path(), None, Some("exit 3"));
        assert_eq!(run(&target, Which::After, Output::Prefixed).await, Err(3));
        // No hook: nothing to fail.
        assert_eq!(run(&target, Which::Before, Output::Inherit).await, Ok(()));
    }
}
