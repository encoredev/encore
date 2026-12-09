//! Config-reload reconciliation: diff the old desired config against the new
//! one and decide, per unit, what (if anything) needs to happen at runtime.
//!
//! Reload is deliberately conservative and *declarative*: the new config is
//! made the desired state, then a [`ReloadPlan`] is computed by comparing it to
//! the old config and the current runtime. Only units that are actually running
//! are touched — adding a unit never starts it, and changing an inactive unit
//! just updates its config.

use std::collections::{BTreeMap, BTreeSet};

use crate::unit::{Unit, UnitName};

/// How much a change to a unit's config disturbs a running instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitChangeImpact {
    /// The change (if any) doesn't affect a running process.
    NoRuntimeImpact,
    /// The unit can be updated in place via `ExecReload`.
    Reload,
    /// The unit must be stopped and started again.
    Restart,
}

/// Decide what a config edit to a unit requires at runtime.
///
/// Only fields that define *how the unit runs* force a restart (the build step
/// and the commands ahead of it, the readiness probe, `ExecStartPre`/
/// `ExecStartPost`, `ExecStopPost`, env, working dir, dependencies). A running
/// process runs the `ExecStopPost` it was started with, so a changed one
/// takes a restart to apply. Changes confined to
/// stop/reload commands, the restart policy, timeouts, or the description have no
/// runtime impact. The unit's executor is *not* compared (it is excluded from
/// `Unit` equality — see [`crate::executor`]), so changing it alone is not
/// detected. When a restart would be required but the unit defines an
/// `ExecReload`, an in-place reload is preferred instead.
pub fn classify_unit_change(old: &Unit, new: &Unit) -> UnitChangeImpact {
    if old == new {
        return UnitChangeImpact::NoRuntimeImpact;
    }

    let restart_required = old.exec_build != new.exec_build
        || old.exec_build_pre != new.exec_build_pre
        || old.exec_stop_post != new.exec_stop_post
        || old.readiness != new.readiness
        || old.exec_start_pre != new.exec_start_pre
        || old.exec_start_post != new.exec_start_post
        || old.env != new.env
        || old.working_dir != new.working_dir
        || old.dependencies != new.dependencies;

    if restart_required {
        if new.exec_reload.is_empty() {
            UnitChangeImpact::Restart
        } else {
            UnitChangeImpact::Reload
        }
    } else {
        UnitChangeImpact::NoRuntimeImpact
    }
}

/// The set of runtime actions a reload should perform, derived from a config
/// diff. Names in `stop`/`restart`/`reload` are all currently-running units.
#[derive(Debug, Default, Clone)]
pub struct ReloadPlan {
    /// Removed units that are running and must be stopped.
    pub stop: Vec<UnitName>,
    /// Changed running units that must be restarted.
    pub restart: Vec<UnitName>,
    /// Changed running units that can be reloaded in place.
    pub reload: Vec<UnitName>,
    /// Units present in the new config but absent from the old.
    pub added: Vec<UnitName>,
    /// Units present in the old config but absent from the new.
    pub removed: Vec<UnitName>,
    /// Units whose config changed but which need no runtime action (either
    /// unchanged, or changed while not running).
    pub unchanged: Vec<UnitName>,
}

/// A human-facing summary of what a reload actually did, returned by
/// [`crate::Manager::reload_config`].
#[derive(Debug, Default, Clone)]
pub struct ReloadReport {
    pub added: Vec<UnitName>,
    pub removed: Vec<UnitName>,
    /// Units that were reloaded or restarted.
    pub changed: Vec<UnitName>,
    pub unchanged: Vec<UnitName>,
    pub restarted: Vec<UnitName>,
    pub reloaded: Vec<UnitName>,
    pub stopped: Vec<UnitName>,
}

/// Compute the [`ReloadPlan`] for replacing `old` with `new`, given the units
/// that are `running`: that have (or are bringing up) a process.
///
/// A changed unit that is not [exclusive](Unit::exclusive) is left as it is:
/// its running instances keep the definition they were started from, and the
/// next instance takes the new one. Its caller replaces instances itself.
pub fn build_reload_plan(
    old: &BTreeMap<UnitName, Unit>,
    new: &BTreeMap<UnitName, Unit>,
    running: &BTreeSet<UnitName>,
) -> ReloadPlan {
    let mut plan = ReloadPlan::default();

    // Removed units: stop them if running, and always note the removal.
    for name in old.keys() {
        if !new.contains_key(name) {
            plan.removed.push(name.clone());
            if running.contains(name) {
                plan.stop.push(name.clone());
            }
        }
    }

    // Added units: registered but not started automatically.
    for name in new.keys() {
        if !old.contains_key(name) {
            plan.added.push(name.clone());
        }
    }

    // Units in both configs: act only on running ones whose change matters.
    for (name, new_unit) in new {
        let Some(old_unit) = old.get(name) else {
            continue;
        };
        if !new_unit.exclusive {
            plan.unchanged.push(name.clone());
            continue;
        }
        match classify_unit_change(old_unit, new_unit) {
            UnitChangeImpact::Restart if running.contains(name) => {
                plan.restart.push(name.clone());
            }
            UnitChangeImpact::Reload if running.contains(name) => {
                plan.reload.push(name.clone());
            }
            // Either no impact, or a change to a unit that isn't running (its
            // new config simply takes effect next time it starts).
            _ => plan.unchanged.push(name.clone()),
        }
    }

    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unit::{CommandSpec, RestartPolicy};

    fn base() -> Unit {
        Unit::new("svc", CommandSpec::new("svc", ["--serve"]))
    }

    #[test]
    fn identical_units_have_no_impact() {
        assert_eq!(
            classify_unit_change(&base(), &base()),
            UnitChangeImpact::NoRuntimeImpact
        );
    }

    #[test]
    fn command_change_alone_is_not_detected() {
        // The executor is excluded from `Unit` equality, so a unit that differs
        // only in its command compares equal and reports no runtime impact. If
        // restart-on-command-change is ever needed, add a fingerprint to the
        // executor (see crate::executor).
        let new = Unit::new("svc", CommandSpec::new("svc", ["--serve", "--v2"]));
        assert_eq!(
            classify_unit_change(&base(), &new),
            UnitChangeImpact::NoRuntimeImpact
        );
    }

    #[test]
    fn env_change_reloads_when_reloadable() {
        let mut old = base();
        old.exec_reload = vec![CommandSpec::new("svc", ["reload"])];
        let mut new = old.clone();
        new.env.insert("LOG".into(), "debug".into());
        assert_eq!(classify_unit_change(&old, &new), UnitChangeImpact::Reload);
    }

    #[test]
    fn restart_policy_change_alone_has_no_impact() {
        let mut new = base();
        new.restart = RestartPolicy::Always;
        assert_eq!(
            classify_unit_change(&base(), &new),
            UnitChangeImpact::NoRuntimeImpact
        );
    }

    #[test]
    fn a_change_to_the_commands_around_the_process_restarts_it() {
        let mut before = base();
        before.exec_build_pre = vec![CommandSpec::shell("docker compose up -d")];
        assert_eq!(
            classify_unit_change(&base(), &before),
            UnitChangeImpact::Restart
        );

        let mut after = base();
        after.exec_stop_post.commands = vec![CommandSpec::shell("echo stopped")];
        assert_eq!(
            classify_unit_change(&base(), &after),
            UnitChangeImpact::Restart
        );
    }

    #[test]
    fn exec_stop_change_alone_has_no_impact() {
        let mut new = base();
        new.exec_stop = vec![CommandSpec::new("svc", ["drain"])];
        assert_eq!(
            classify_unit_change(&base(), &new),
            UnitChangeImpact::NoRuntimeImpact
        );
    }
}
