//! Integration tests driving the manager against real OS processes. Unix-only,
//! since they rely on `sleep`, `sh`, `true`, and `false`.
#![cfg(unix)]

mod temp_logs;

use std::collections::BTreeMap;
use std::time::Duration;

use encore_procmgr::{
    CommandSpec, Manager, ManagerError, RestartPolicy, SupervisorEvent, Unit, UnitName, UnitState,
};

/// A long-running unit that just sleeps.
fn sleeper(name: &str) -> Unit {
    Unit::new(name, CommandSpec::new("sleep", ["30"]))
}

fn map(units: Vec<Unit>) -> BTreeMap<UnitName, Unit> {
    units.into_iter().map(|u| (u.name.clone(), u)).collect()
}

/// The state of `unit` in the manager right now, if known.
async fn state_of(m: &Manager, unit: &str) -> Option<UnitState> {
    m.status()
        .await
        .unwrap()
        .units
        .into_iter()
        .find(|u| u.name.as_str() == unit)
        .map(|u| u.state)
}

/// Poll until `unit` reaches `target` or the timeout elapses.
async fn wait_for(m: &Manager, unit: &str, target: UnitState, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, async {
        loop {
            if state_of(m, unit).await == Some(target) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .is_ok()
}

const TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn start_and_stop_a_unit() {
    let (manager, _logs) = temp_logs::manager(map(vec![sleeper("svc")]));

    manager.start("svc").await.unwrap();
    let status = manager.status().await.unwrap();
    let svc = status
        .units
        .iter()
        .find(|u| u.name.as_str() == "svc")
        .unwrap();
    assert_eq!(svc.state, UnitState::Active);
    assert!(svc.pid.is_some(), "an active unit should report a pid");

    manager.stop("svc").await.unwrap();
    let svc = state_of(&manager, "svc").await.unwrap();
    assert_eq!(svc, UnitState::Inactive);
}

#[tokio::test]
async fn starting_pulls_in_required_dependencies() {
    let mut api = sleeper("api");
    api.dependencies.requires.insert(UnitName::new("database"));
    let (manager, _logs) = temp_logs::manager(map(vec![sleeper("database"), api]));

    // Starting api alone should bring database up first.
    manager.start("api").await.unwrap();
    assert_eq!(
        state_of(&manager, "database").await,
        Some(UnitState::Active)
    );
    assert_eq!(state_of(&manager, "api").await, Some(UnitState::Active));
}

#[tokio::test]
async fn clean_exit_without_restart_becomes_inactive() {
    let (manager, _logs) = temp_logs::manager(map(vec![Unit::new(
        "once",
        CommandSpec::new("true", Vec::<String>::new()),
    )]));

    manager.start("once").await.unwrap();
    assert!(
        wait_for(&manager, "once", UnitState::Inactive, TIMEOUT).await,
        "a clean exit with Restart=Never should settle Inactive"
    );
}

#[tokio::test]
async fn failing_exit_without_restart_becomes_failed() {
    let (manager, _logs) = temp_logs::manager(map(vec![Unit::new(
        "boom",
        CommandSpec::new("sh", ["-c", "exit 1"]),
    )]));

    manager.start("boom").await.unwrap();
    assert!(
        wait_for(&manager, "boom", UnitState::Failed, TIMEOUT).await,
        "a non-zero exit with Restart=Never should settle Failed"
    );
}

#[tokio::test]
async fn restart_policy_retries_until_max_then_fails() {
    let mut crasher = Unit::new("crasher", CommandSpec::new("sh", ["-c", "exit 7"]));
    crasher.restart = RestartPolicy::Always;
    crasher.restart_delay = Duration::from_millis(10);
    crasher.max_restarts = Some(2);
    let (manager, _logs) = temp_logs::manager(map(vec![crasher]));

    manager.start("crasher").await.unwrap();
    assert!(
        wait_for(&manager, "crasher", UnitState::Failed, TIMEOUT).await,
        "exceeding max_restarts should land in Failed"
    );

    let status = manager.status().await.unwrap();
    let crasher = status
        .units
        .iter()
        .find(|u| u.name.as_str() == "crasher")
        .unwrap();
    assert!(
        crasher.restarts > 2,
        "should have attempted more than max_restarts (got {})",
        crasher.restarts
    );
}

#[tokio::test]
async fn restarts_outside_the_window_do_not_count_towards_the_cap() {
    // Every restart comes after the one before it has left the window.
    let mut crasher = Unit::new("crasher", CommandSpec::new("sh", ["-c", "exit 7"]));
    crasher.restart = RestartPolicy::Always;
    crasher.restart_delay = Duration::from_millis(60);
    crasher.max_restarts = Some(1);
    crasher.restart_window = Some(Duration::from_millis(30));
    let (manager, _logs) = temp_logs::manager(map(vec![crasher]));

    manager.start("crasher").await.unwrap();
    let restarts = tokio::time::timeout(TIMEOUT, async {
        loop {
            let status = manager.status().await.unwrap();
            let crasher = status
                .units
                .iter()
                .find(|u| u.name.as_str() == "crasher")
                .unwrap();
            assert_ne!(
                crasher.state,
                UnitState::Failed,
                "gave up on a spread-out crash"
            );
            if crasher.restarts >= 4 {
                return crasher.restarts;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the unit stopped restarting");
    assert!(restarts >= 4);
}

#[tokio::test]
async fn restarts_inside_the_window_give_up_at_the_cap() {
    let mut crasher = Unit::new("crasher", CommandSpec::new("sh", ["-c", "exit 7"]));
    crasher.restart = RestartPolicy::Always;
    crasher.restart_delay = Duration::from_millis(10);
    crasher.max_restarts = Some(2);
    crasher.restart_window = Some(Duration::from_secs(60));
    let (manager, _logs) = temp_logs::manager(map(vec![crasher]));

    manager.start("crasher").await.unwrap();
    assert!(wait_for(&manager, "crasher", UnitState::Failed, TIMEOUT).await);

    // An explicit start clears the count, so the unit gets its full budget back.
    manager.start("crasher").await.unwrap();
    let status = manager.status().await.unwrap();
    let crasher = status
        .units
        .iter()
        .find(|u| u.name.as_str() == "crasher")
        .unwrap();
    assert_eq!(crasher.restarts, 0);
}

#[tokio::test]
async fn the_restart_delay_backs_off() {
    let mut crasher = Unit::new("crasher", CommandSpec::new("sh", ["-c", "exit 7"]));
    crasher.restart = RestartPolicy::Always;
    crasher.restart_delay = Duration::from_millis(50);
    crasher.restart_delay_max = Some(Duration::from_secs(1));
    crasher.max_restarts = Some(3);
    let (manager, mut events, _logs) = temp_logs::with_events(map(vec![crasher]));

    manager.start("crasher").await.unwrap();
    let mut started = Vec::new();
    tokio::time::timeout(TIMEOUT, async {
        while let Some(event) = events.recv().await {
            if let SupervisorEvent::UnitStateChanged(c) = event {
                match c.new {
                    UnitState::Active => started.push(c.timestamp),
                    UnitState::Failed => return,
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("the unit never gave up");

    // The first start, then one per restart. Each gap is at least its delay:
    // 50ms, doubling.
    assert_eq!(started.len(), 4);
    let gaps: Vec<Duration> = started
        .windows(2)
        .map(|pair| pair[1].duration_since(pair[0]).unwrap())
        .collect();
    for (gap, delay_ms) in gaps.iter().zip([50, 100, 200]) {
        assert!(
            *gap >= Duration::from_millis(delay_ms),
            "restarted after {gap:?}, before its {delay_ms}ms delay (gaps: {gaps:?})"
        );
    }
}

#[tokio::test]
async fn exec_start_pre_failure_fails_the_start() {
    let mut unit = sleeper("svc");
    unit.exec_start_pre = vec![CommandSpec::new("false", Vec::<String>::new())];
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let err = manager.start("svc").await;
    assert!(err.is_err(), "a failing ExecStartPre must fail the start");
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Failed));
}

#[tokio::test]
async fn binds_to_cascades_on_stop() {
    // sidecar binds to main but does not require it.
    let mut sidecar = sleeper("sidecar");
    sidecar.dependencies.binds_to.insert(UnitName::new("main"));
    let (manager, _logs) = temp_logs::manager(map(vec![sleeper("main"), sidecar]));

    manager.start("main").await.unwrap();
    manager.start("sidecar").await.unwrap();
    assert_eq!(state_of(&manager, "sidecar").await, Some(UnitState::Active));

    // Stopping main should drag the bound sidecar down with it.
    manager.stop("main").await.unwrap();
    assert!(
        wait_for(&manager, "sidecar", UnitState::Inactive, TIMEOUT).await,
        "a unit bound to a stopped unit should stop too"
    );
}

#[tokio::test]
async fn reload_config_restarts_changed_adds_and_removes() {
    let (manager, _logs) = temp_logs::manager(map(vec![sleeper("svc"), sleeper("gone")]));
    manager.start("svc").await.unwrap();
    manager.start("gone").await.unwrap();

    // New config: change svc's environment (forces a restart), drop `gone`, add
    // `newbie`. The command also changes, but the executor is excluded from
    // `Unit` equality, so it's the env change that the reconciler detects; the
    // restart then brings up the new command too.
    let mut changed_svc = Unit::new("svc", CommandSpec::new("sleep", ["31"]));
    changed_svc.description = Some("v2".into());
    changed_svc.env.insert("ROLE".into(), "v2".into());
    let report = manager
        .reload_config(map(vec![changed_svc, sleeper("newbie")]))
        .await
        .unwrap();

    assert!(report.restarted.iter().any(|n| n.as_str() == "svc"));
    assert!(report.removed.iter().any(|n| n.as_str() == "gone"));
    assert!(report.stopped.iter().any(|n| n.as_str() == "gone"));
    assert!(report.added.iter().any(|n| n.as_str() == "newbie"));

    // svc comes back up — the restart is under way when the reload returns,
    // not finished; the removed unit is being stopped and no longer exists; the
    // added unit is registered but not started automatically.
    assert!(wait_for(&manager, "svc", UnitState::Active, TIMEOUT).await);
    assert_eq!(state_of(&manager, "gone").await, None);
    assert_eq!(
        state_of(&manager, "newbie").await,
        Some(UnitState::Inactive)
    );
}

#[tokio::test]
async fn shutdown_stops_everything() {
    let mut api = sleeper("api");
    api.dependencies.requires.insert(UnitName::new("database"));
    let (manager, _logs) = temp_logs::manager(map(vec![sleeper("database"), api]));

    manager.start("api").await.unwrap();
    manager.shutdown().await.unwrap();

    assert_eq!(state_of(&manager, "api").await, Some(UnitState::Inactive));
    assert_eq!(
        state_of(&manager, "database").await,
        Some(UnitState::Inactive)
    );
}

/// A unit that takes `drain` to exit after SIGTERM.
fn slow_to_stop(name: &str, drain: &str) -> Unit {
    let script = format!("trap 'sleep {drain}; exit 0' TERM; while true; do sleep 0.05; done");
    let mut unit = Unit::new(name, CommandSpec::new("sh", ["-c", script.as_str()]));
    unit.stop_timeout = Duration::from_secs(5);
    unit
}

#[tokio::test]
async fn independent_units_drain_in_parallel_on_shutdown() {
    let (manager, _logs) = temp_logs::manager(map(vec![
        slow_to_stop("users", "1"),
        slow_to_stop("billing", "1"),
    ]));
    manager.start("users").await.unwrap();
    manager.start("billing").await.unwrap();
    // Let both shells install their traps.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let started = std::time::Instant::now();
    manager.shutdown().await.unwrap();
    let took = started.elapsed();

    // One after the other would be at least 2s.
    assert!(took < Duration::from_millis(1800), "shutdown took {took:?}");
    assert!(took >= Duration::from_secs(1), "shutdown took {took:?}");
    assert_eq!(state_of(&manager, "users").await, Some(UnitState::Inactive));
    assert_eq!(
        state_of(&manager, "billing").await,
        Some(UnitState::Inactive)
    );
}

#[tokio::test]
async fn a_dependency_stops_only_once_its_dependents_have() {
    let mut service = slow_to_stop("service", "0.3");
    service.dependencies.after.insert(UnitName::new("gateway"));
    let (manager, mut events, _logs) =
        temp_logs::with_events(map(vec![slow_to_stop("gateway", "0"), service]));
    manager.start("gateway").await.unwrap();
    manager.start("service").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    manager.shutdown().await.unwrap();

    let mut transitions = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SupervisorEvent::UnitStateChanged(c) = event {
            transitions.push((c.unit.as_str().to_string(), c.new));
        }
    }
    let at = |unit: &str, state: UnitState| {
        transitions
            .iter()
            .position(|(u, s)| u == unit && *s == state)
            .unwrap_or_else(|| panic!("{unit} never became {state:?}: {transitions:?}"))
    };
    assert!(
        at("service", UnitState::Inactive) < at("gateway", UnitState::Stopping),
        "{transitions:?}"
    );
}

#[tokio::test]
async fn manager_gone_after_handle_dropped() {
    // Dropping every handle ends the actor once nothing is running.
    let (manager, _logs) = temp_logs::manager(map(vec![sleeper("svc")]));
    let clone = manager.clone();
    drop(manager);
    // The clone still works while a handle exists.
    clone.status().await.unwrap();
}

/// A unit that ignores the request to terminate, so stopping it takes its whole
/// stop timeout.
fn stubborn(name: &str, stop_timeout: Duration) -> Unit {
    let mut unit = Unit::new(
        name,
        CommandSpec::new(
            "sh",
            ["-c", "trap '' TERM; while true; do sleep 0.05; done"],
        ),
    );
    unit.stop_timeout = stop_timeout;
    unit
}

#[tokio::test]
async fn retiring_a_unit_does_not_hold_up_the_manager() {
    let mut units = BTreeMap::new();
    let old = stubborn("old", Duration::from_secs(2));
    units.insert(old.name.clone(), old);
    let new = Unit::new("new", CommandSpec::new("sleep", ["30"]));
    units.insert(new.name.clone(), new);
    let (manager, mut events, _logs) = temp_logs::with_events(units);
    manager.start("old").await.unwrap();
    // Give the shell a moment to install its trap.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let began = std::time::Instant::now();
    manager.retire("old").await.unwrap();
    // The manager is free at once: other units start while `old` is still
    // being asked, politely and in vain, to stop.
    manager.start("new").await.unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "retire and the start after it took {:?}",
        began.elapsed()
    );

    // It is gone from the configuration: not in the status, not startable.
    let status = manager.status().await.unwrap();
    let names: Vec<&str> = status.units.iter().map(|u| u.name.as_str()).collect();
    assert_eq!(names, ["new"]);
    assert!(matches!(
        manager.start("old").await,
        Err(ManagerError::UnknownUnit(_))
    ));

    // Its wind-down is still reported: stopping now, inactive once killed.
    let mut states = Vec::new();
    while !states.contains(&UnitState::Inactive) {
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the retired unit stops within its timeout")
            .expect("the event stream is open");
        if let SupervisorEvent::UnitStateChanged(c) = event
            && c.unit.as_str() == "old"
        {
            states.push(c.new);
        }
    }
    assert_eq!(
        states,
        [
            UnitState::Starting,
            UnitState::Active,
            UnitState::Stopping,
            UnitState::Inactive
        ]
    );
    assert!(
        began.elapsed() >= Duration::from_secs(2),
        "killed only at its timeout"
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_sees_a_retiring_unit_out() {
    let mut units = BTreeMap::new();
    let old = stubborn("old", Duration::from_millis(600));
    units.insert(old.name.clone(), old);
    let (manager, mut events, _logs) = temp_logs::with_events(units);
    manager.start("old").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    manager.retire("old").await.unwrap();
    manager.shutdown().await.unwrap();

    // By the time shutdown returns the unit has been stopped, not abandoned.
    let mut last = None;
    while let Ok(event) = events.try_recv() {
        if let SupervisorEvent::UnitStateChanged(c) = event {
            last = Some(c.new);
        }
    }
    assert_eq!(last, Some(UnitState::Inactive));
}

#[tokio::test]
async fn retiring_a_unit_that_is_not_running_just_forgets_it() {
    let mut units = BTreeMap::new();
    let idle = Unit::new("idle", CommandSpec::new("sleep", ["30"]));
    units.insert(idle.name.clone(), idle);
    let (manager, _logs) = temp_logs::manager(units);
    manager.retire("idle").await.unwrap();
    assert!(manager.status().await.unwrap().units.is_empty());
    assert!(matches!(
        manager.retire("idle").await,
        Err(ManagerError::UnknownUnit(_))
    ));
}

/// The states `unit` has been reported in so far, in order.
fn states_of(
    events: &mut tokio::sync::mpsc::Receiver<SupervisorEvent>,
    unit: &str,
) -> Vec<UnitState> {
    let mut states = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SupervisorEvent::UnitStateChanged(c) = event
            && c.unit.as_str() == unit
        {
            states.push(c.new);
        }
    }
    states
}

#[tokio::test]
async fn stopping_a_unit_does_not_hold_up_the_manager() {
    let (manager, _logs) = temp_logs::manager(map(vec![
        stubborn("slow", Duration::from_secs(2)),
        sleeper("other"),
    ]));
    manager.start("slow").await.unwrap();
    // Give the shell a moment to install its trap.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let began = std::time::Instant::now();
    let stopping = manager.begin_stop("slow").await.unwrap();
    // The manager is free at once: another unit starts, and it answers, while
    // `slow` is still being asked, politely and in vain, to stop.
    manager.start("other").await.unwrap();
    assert_eq!(state_of(&manager, "slow").await, Some(UnitState::Stopping));
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "the start beside the stop took {:?}",
        began.elapsed()
    );

    // The stop itself takes as long as it takes, and says when it is done.
    stopping.finished().await.unwrap();
    assert!(
        began.elapsed() >= Duration::from_secs(2),
        "killed only at its timeout"
    );
    assert_eq!(state_of(&manager, "slow").await, Some(UnitState::Inactive));
    // Stopped, not forgotten: it starts again.
    manager.start("slow").await.unwrap();
    assert_eq!(state_of(&manager, "slow").await, Some(UnitState::Active));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_start_of_a_unit_on_its_way_down_waits_for_it_to_be_down() {
    let (manager, mut events, _logs) =
        temp_logs::with_events(map(vec![slow_to_stop("svc", "0.5")]));
    manager.start("svc").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let began = std::time::Instant::now();
    let stopping = manager.begin_stop("svc").await.unwrap();
    // Asked for while the old instance is still draining: it is carried out,
    // but not until that instance has gone — the two never run side by side.
    manager.start("svc").await.unwrap();
    assert!(
        began.elapsed() >= Duration::from_millis(500),
        "started after only {:?}",
        began.elapsed()
    );
    stopping.finished().await.unwrap();
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Active));
    assert_eq!(
        states_of(&mut events, "svc"),
        [
            UnitState::Starting,
            UnitState::Active,
            UnitState::Stopping,
            UnitState::Inactive,
            UnitState::Starting,
            UnitState::Active,
        ]
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_second_stop_of_a_unit_joins_the_first() {
    let (manager, mut events, _logs) =
        temp_logs::with_events(map(vec![slow_to_stop("svc", "0.4")]));
    manager.start("svc").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let first = manager.begin_stop("svc").await.unwrap();
    let second = manager.begin_stop("svc").await.unwrap();
    first.finished().await.unwrap();
    second.finished().await.unwrap();
    // One stop, heard of twice: the unit went down once.
    assert_eq!(
        states_of(&mut events, "svc"),
        [
            UnitState::Starting,
            UnitState::Active,
            UnitState::Stopping,
            UnitState::Inactive,
        ]
    );
    // A unit that is not running has nothing to wait for.
    manager.stop("svc").await.unwrap();
}

#[tokio::test]
async fn a_stop_cancels_a_start_that_was_waiting_for_the_unit_to_be_down() {
    let (manager, _logs) = temp_logs::manager(map(vec![slow_to_stop("svc", "0.4")]));
    manager.start("svc").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let first = manager.begin_stop("svc").await.unwrap();
    let start = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start("svc").await })
    };
    // Let the start reach the manager and be parked.
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Whoever asks last decides: the unit is to be down, so the start that was
    // waiting its turn is not carried out.
    let second = manager.begin_stop("svc").await.unwrap();
    assert!(matches!(
        start.await.unwrap(),
        Err(ManagerError::Aborted { .. })
    ));
    first.finished().await.unwrap();
    second.finished().await.unwrap();
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Inactive));
}

#[tokio::test]
async fn a_stop_cancels_the_start_of_a_restart_it_catches_on_the_way_down() {
    let (manager, _logs) = temp_logs::manager(map(vec![slow_to_stop("svc", "0.4")]));
    manager.start("svc").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let restart = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.restart("svc").await })
    };
    // Let the restart reach the manager and begin its stop.
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Whoever asks last decides: the unit is to be down, so the restart does
    // not bring it back up.
    manager.stop("svc").await.unwrap();
    assert!(matches!(
        restart.await.unwrap(),
        Err(ManagerError::Aborted { .. })
    ));
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Inactive));
    // And it stays down.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Inactive));
}

#[tokio::test]
async fn a_restart_caught_on_the_way_down_by_another_still_comes_back() {
    let (manager, _logs) = temp_logs::manager(map(vec![slow_to_stop("svc", "0.4")]));
    manager.start("svc").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let first = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.restart("svc").await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Both mean the unit to come back: neither is cancelled.
    manager.restart("svc").await.unwrap();
    first.await.unwrap().unwrap();
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Active));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stop_takes_dependents_down_first_and_waits_for_them_all() {
    let mut api = slow_to_stop("api", "0.3");
    api.dependencies.requires.insert(UnitName::new("database"));
    let (manager, mut events, _logs) =
        temp_logs::with_events(map(vec![slow_to_stop("database", "0"), api]));
    manager.start("api").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    manager.stop("database").await.unwrap();
    // Both are down by the time the stop is reported finished…
    assert_eq!(state_of(&manager, "api").await, Some(UnitState::Inactive));
    assert_eq!(
        state_of(&manager, "database").await,
        Some(UnitState::Inactive)
    );
    // …and the one that needed the other went first.
    let mut down = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SupervisorEvent::UnitStateChanged(c) = event
            && c.new == UnitState::Inactive
        {
            down.push(c.unit.as_str().to_string());
        }
    }
    assert_eq!(down, ["api", "database"]);
}

#[tokio::test]
async fn restarting_a_unit_does_not_hold_up_the_manager() {
    let (manager, _logs) = temp_logs::manager(map(vec![
        stubborn("slow", Duration::from_secs(1)),
        sleeper("other"),
    ]));
    manager.start("slow").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let began = std::time::Instant::now();
    let restart = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.restart("slow").await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    manager.start("other").await.unwrap();
    assert!(
        began.elapsed() < Duration::from_millis(800),
        "the start beside the restart took {:?}",
        began.elapsed()
    );

    // The restart is done when the unit is back up, which is after the old
    // instance has been killed at its timeout.
    restart.await.unwrap().unwrap();
    assert!(began.elapsed() >= Duration::from_secs(1));
    assert_eq!(state_of(&manager, "slow").await, Some(UnitState::Active));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn removing_a_running_unit_does_not_hold_up_the_manager() {
    let (manager, mut events, _logs) = temp_logs::with_events(map(vec![
        stubborn("gone", Duration::from_secs(1)),
        sleeper("kept"),
    ]));
    manager.start("gone").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let began = std::time::Instant::now();
    let report = manager
        .reload_config(map(vec![sleeper("kept")]))
        .await
        .unwrap();
    manager.start("kept").await.unwrap();
    assert!(
        began.elapsed() < Duration::from_millis(800),
        "the reload and the start after it took {:?}",
        began.elapsed()
    );
    assert!(report.stopped.iter().any(|n| n.as_str() == "gone"));
    assert_eq!(state_of(&manager, "gone").await, None);

    // Its wind-down is still reported, and shutdown sees it out.
    manager.shutdown().await.unwrap();
    assert_eq!(
        states_of(&mut events, "gone").last(),
        Some(&UnitState::Inactive)
    );
}

#[tokio::test]
async fn shutdown_sees_a_stop_in_flight_out_and_drops_what_waited_on_it() {
    let (manager, _logs) =
        temp_logs::manager(map(vec![stubborn("slow", Duration::from_millis(600))]));
    manager.start("slow").await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let stopping = manager.begin_stop("slow").await.unwrap();
    let start = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start("slow").await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;

    manager.shutdown().await.unwrap();
    // Down by the time shutdown returns, and whoever asked for the stop is
    // told so.
    assert_eq!(state_of(&manager, "slow").await, Some(UnitState::Inactive));
    stopping.finished().await.unwrap();
    // The start that was waiting for the unit to be down is not carried out:
    // everything was to stop.
    assert!(matches!(
        start.await.unwrap(),
        Err(ManagerError::Aborted { .. })
    ));
    assert_eq!(state_of(&manager, "slow").await, Some(UnitState::Inactive));
}
