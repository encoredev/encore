//! Sampling what each unit of a run costs the machine.
//!
//! The pid procmgr tracks for a unit is often not the process doing the work:
//! `npm run dev` is a shell that starts node, `uv run` starts python, a build
//! step fans out into a compiler per core. So a unit's usage is summed over
//! everything descended from that pid.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio_util::sync::CancellationToken;

use encore_procmgr::{Manager, UnitState};

use super::proc::{OutputTx, stamped, unix_ms};
use super::state::{Activity, add_activity, classify_service};
use crate::daemon::pb::{RunStats, RunUnitStats, run_message};

/// How often usage is sampled. CPU usage is the average over the interval, so
/// this is also how smoothed the figure is.
const INTERVAL: Duration = Duration::from_secs(2);

/// Samples the usage of every running service and frontend until `cancel`
/// fires, streaming each sample as a [`RunStats`], with what `activity` says
/// of each service's requests.
///
/// Holds a clone of the manager, which keeps the run's event stream open; the
/// cancellation is what lets go of it at teardown.
pub(super) async fn sample(
    manager: Manager,
    activity: Activity,
    out: OutputTx,
    cancel: CancellationToken,
) {
    let mut system = System::new();
    let mut ticker = tokio::time::interval(INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = ticker.tick() => {}
        }
        let Ok(status) = manager.status().await else {
            return; // the manager is gone, and the run with it
        };
        // Every instance that runs: while a new build comes up beside the
        // serving one, both cost the machine.
        let roots = unit_roots(status.units.iter().flat_map(|u| {
            u.instances
                .iter()
                .map(move |i| (u.name.as_str(), i.state, i.pid))
        }));
        if roots.is_empty() {
            continue;
        }

        // Reading the process table is a syscall per process; keep it off the
        // async workers.
        let sampled = tokio::task::spawn_blocking(move || {
            system.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                ProcessRefreshKind::nothing().with_cpu().with_memory(),
            );
            let units = usage(&system, &roots);
            (system, units)
        })
        .await;
        let Ok((sys, mut units)) = sampled else {
            return;
        };
        system = sys;
        let wall = SystemTime::now();
        add_activity(&activity, &mut units, wall);
        let msg = stamped(run_message::Msg::Stats(RunStats {
            units,
            at_unix_ms: unix_ms(wall),
        }));
        if out.send(Ok(msg)).await.is_err() {
            return; // the client hung up
        }
    }
}

/// The process each instance of a service or frontend runs as, by which it is,
/// the serving build's first: while a new build comes up beside it, its pid is
/// the one kept. Infrastructure runs in the daemon's own process, and its
/// usage isn't shown.
fn unit_roots<'a>(
    units: impl IntoIterator<Item = (&'a str, UnitState, Option<u32>)>,
) -> Vec<((String, bool), u32)> {
    let mut roots: Vec<_> = units
        .into_iter()
        .filter_map(|(unit, state, pid)| {
            Some((state != UnitState::Active, classify_service(unit)?, pid?))
        })
        .collect();
    roots.sort_by_key(|(behind, ..)| *behind);
    roots
        .into_iter()
        .map(|(_, unit, pid)| (unit, pid))
        .collect()
}

/// Sums CPU and memory over each root's process tree, by the service or
/// frontend it is.
fn usage(system: &System, roots: &[((String, bool), u32)]) -> Vec<RunUnitStats> {
    let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
    for (pid, process) in system.processes() {
        // A thread shows up as a process on Linux; its usage is already in its
        // process's.
        if process.thread_kind().is_some() {
            continue;
        }
        if let Some(parent) = process.parent() {
            children.entry(parent).or_default().push(*pid);
        }
    }
    // Two roots can share a name — a service and the rebuild that will
    // replace it — and count as one.
    let mut stats: Vec<RunUnitStats> = Vec::new();
    for ((name, frontend), root) in roots {
        let (mut cpu_pct, mut mem_bytes) = (0.0, 0);
        for pid in tree(Pid::from_u32(*root), &children) {
            if let Some(process) = system.process(pid) {
                cpu_pct += process.cpu_usage();
                mem_bytes += process.memory();
            }
        }
        match stats
            .iter_mut()
            .find(|s| s.name == *name && s.frontend == *frontend)
        {
            // While a rebuild comes up beside the serving build, the pid kept
            // is the serving build's, listed first.
            Some(unit) => {
                unit.cpu_pct += cpu_pct;
                unit.mem_bytes += mem_bytes;
            }
            None => stats.push(RunUnitStats {
                name: name.clone(),
                cpu_pct,
                mem_bytes,
                pid: Some(*root),
                frontend: *frontend,
                ..Default::default()
            }),
        }
    }
    stats
}

/// `root` and every process descended from it, by `children`, each once.
///
/// What a process says its parent is need not make a tree. On Windows it is
/// the pid its parent had, which outlives the parent: once the parent exits,
/// a process started later can be given that pid, one descended from the
/// process itself among them, and the two are then each other's ancestor.
fn tree(root: Pid, children: &HashMap<Pid, Vec<Pid>>) -> Vec<Pid> {
    let mut seen = HashSet::from([root]);
    let mut pending = vec![root];
    let mut tree = Vec::new();
    while let Some(pid) = pending.pop() {
        tree.push(pid);
        if let Some(kids) = children.get(&pid) {
            pending.extend(kids.iter().filter(|kid| seen.insert(**kid)));
        }
    }
    tree
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_services_and_frontends_are_sampled_the_serving_build_first() {
        let roots = unit_roots([
            // A new build of orders, coming up beside the serving one.
            ("orders", UnitState::Starting, Some(3)),
            ("frontend:orders", UnitState::Active, Some(2)),
            ("infra:pubsub", UnitState::Active, Some(9)),
            ("orders", UnitState::Active, Some(1)),
            ("users", UnitState::Building, None),
        ]);
        let orders = |pid| (("orders".to_string(), false), pid);
        assert_eq!(
            roots,
            [(("orders".to_string(), true), 2), orders(1), orders(3)]
        );
    }

    #[test]
    fn a_tree_whose_parents_loop_is_walked_once() {
        let pid = Pid::from_u32;
        // 1 started 2, which started 3; 1 exited, and its pid went to a
        // process 3 started.
        let children = HashMap::from([
            (pid(1), vec![pid(2)]),
            (pid(2), vec![pid(3)]),
            (pid(3), vec![pid(1), pid(4)]),
        ]);
        let mut tree = tree(pid(2), &children);
        tree.sort();
        assert_eq!(tree, [pid(1), pid(2), pid(3), pid(4)]);
    }

    #[test]
    fn a_service_and_a_frontend_of_one_name_are_apart() {
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_cpu().with_memory(),
        );
        let me = std::process::id();
        let roots = [
            (("web".to_string(), false), me),
            (("web".to_string(), true), me),
            (("web".to_string(), false), u32::MAX - 1),
        ];
        let stats = usage(&system, &roots);
        let kept: Vec<_> = stats.iter().map(|s| (s.frontend, s.pid)).collect();
        assert_eq!(kept, [(false, Some(me)), (true, Some(me))]);
    }

    #[test]
    fn a_units_usage_covers_its_own_process() {
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_cpu().with_memory(),
        );
        let me = std::process::id();
        let stats = usage(&system, &[(("self".to_string(), false), me)]);
        assert_eq!(stats.len(), 1);
        assert!(stats[0].mem_bytes > 0, "{:?}", stats[0]);
        // A pid that isn't running costs nothing, rather than failing.
        let gone = usage(&system, &[(("gone".to_string(), false), u32::MAX - 1)]);
        assert_eq!(gone[0].mem_bytes, 0);
    }
}
