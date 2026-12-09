//! A unit's dev hooks: the `before` and `after` of its `dev`, which `encore
//! run` runs around its process.
//!
//! Each is a command line run by the platform's shell (`sh -c` on Unix,
//! `cmd.exe /d /s /c` on Windows), as a build hook is, in the unit's root and
//! environment, with the variables the hook gives over it:
//!
//! - `before` runs to completion each time before the process starts, ahead
//!   of the unit's build step and as part of its build: its output is the
//!   build's, and its failure fails the start as a failed build does.
//! - `after` runs once the process has exited for any reason — it exited or
//!   crashed, or the run stopped or restarted it — told how in
//!   [`EXIT_CODE_ENV`], and is killed after [`DEV_AFTER_TIMEOUT`] so that a
//!   stop never hangs on it. A restart runs it before the next `before`. It
//!   is best-effort: if the daemon itself goes away, it does not run.
//!
//! The process manager runs them (a unit's `exec_build_pre` and
//! `exec_stop_post`): [`apply`] sets them on any unit with a process, a
//! service's, a Worker's or a frontend's.

use encore_parser::ir::{DEV_AFTER_TIMEOUT, Hook, Hooks};
use encore_procmgr::{CommandSpec, ExecStopPost, Unit};

/// The variable a dev process's `after` is told its exit code in: its code
/// when it exited on its own, and empty when the run stopped it or a signal
/// ended it.
pub const EXIT_CODE_ENV: &str = "ENCORE_EXIT_CODE";

/// Sets `hooks` on `unit`, replacing any it had.
pub(super) fn apply(unit: &mut Unit, hooks: &Hooks) {
    unit.exec_build_pre = hooks.before.iter().map(command).collect();
    unit.exec_stop_post = ExecStopPost {
        commands: hooks.after.iter().map(command).collect(),
        exit_code_env: Some(EXIT_CODE_ENV.to_string()),
        timeout: Some(DEV_AFTER_TIMEOUT),
    };
}

/// The command running `hook`: its line, by the platform's shell, with its
/// variables over the unit's.
fn command(hook: &Hook) -> CommandSpec {
    let mut command = CommandSpec::shell(&hook.command);
    command.env = hook.env.clone();
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_become_the_commands_around_the_units_process() {
        let mut unit = Unit::new("svc", CommandSpec::new("svc", Vec::<String>::new()));
        let hooks = Hooks {
            before: Some(Hook {
                command: "docker compose up -d".to_string(),
                env: [("PROFILE".to_string(), "dev".to_string())].into(),
            }),
            after: Some(Hook {
                command: "docker compose stop".to_string(),
                env: Default::default(),
            }),
        };
        apply(&mut unit, &hooks);

        let before = CommandSpec {
            env: [("PROFILE".to_string(), "dev".to_string())].into(),
            ..CommandSpec::shell("docker compose up -d")
        };
        assert_eq!(unit.exec_build_pre, [before]);
        assert_eq!(
            unit.exec_stop_post,
            ExecStopPost {
                commands: vec![CommandSpec::shell("docker compose stop")],
                exit_code_env: Some("ENCORE_EXIT_CODE".to_string()),
                timeout: Some(std::time::Duration::from_secs(10)),
            }
        );

        // None: nothing around it.
        apply(&mut unit, &Hooks::default());
        assert!(unit.exec_build_pre.is_empty());
        assert!(unit.exec_stop_post.is_empty());
    }
}
