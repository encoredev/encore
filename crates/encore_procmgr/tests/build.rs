//! Integration tests for the build step and readiness probe. Unix-only, since
//! they rely on `sh` and `sleep`.
#![cfg(unix)]

mod closed_addr;
mod temp_logs;

use std::collections::BTreeMap;
use std::time::Duration;

use closed_addr::closed_addr;
use encore_procmgr::{
    CommandSpec, ExitReason, Manager, ManagerError, Probe, Readiness, SupervisorEvent, Unit,
    UnitName, UnitState,
};

fn map(units: Vec<Unit>) -> BTreeMap<UnitName, Unit> {
    units.into_iter().map(|u| (u.name.clone(), u)).collect()
}

fn sh(script: &str) -> CommandSpec {
    CommandSpec::new("sh", ["-c", script])
}

fn sleeper(name: &str) -> Unit {
    Unit::new(name, CommandSpec::new("sleep", ["30"]))
}

async fn state_of(m: &Manager, unit: &str) -> Option<UnitState> {
    m.status()
        .await
        .unwrap()
        .units
        .into_iter()
        .find(|u| u.name.as_str() == unit)
        .map(|u| u.state)
}

async fn wait_for(m: &Manager, unit: &str, target: UnitState) -> bool {
    tokio::time::timeout(Duration::from_secs(5), async {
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

/// The states `unit` moved into, in order, from the events seen so far.
fn entered(events: &[SupervisorEvent], unit: &str) -> Vec<UnitState> {
    events
        .iter()
        .filter_map(|e| match e {
            SupervisorEvent::UnitStateChanged(c) if c.unit.as_str() == unit => Some(c.new),
            _ => None,
        })
        .collect()
}

fn drain(rx: &mut tokio::sync::mpsc::Receiver<SupervisorEvent>) -> Vec<SupervisorEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn a_build_step_runs_before_the_unit_starts() {
    let mut unit = sleeper("svc");
    unit.exec_build = Some(sh("echo compiling"));
    let (manager, mut rx, _logs) = temp_logs::with_events(map(vec![unit]));

    manager.start("svc").await.unwrap();
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Active));

    let events = drain(&mut rx);
    assert_eq!(
        entered(&events, "svc"),
        vec![UnitState::Building, UnitState::Starting, UnitState::Active]
    );
    let build_output: Vec<u8> = events
        .iter()
        .filter_map(|e| match e {
            SupervisorEvent::Output(o) => Some(o.bytes.to_vec()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(String::from_utf8_lossy(&build_output), "compiling\n");
}

#[tokio::test]
async fn a_unit_without_a_build_step_never_builds() {
    let (manager, mut rx, _logs) = temp_logs::with_events(map(vec![sleeper("svc")]));

    manager.start("svc").await.unwrap();

    assert_eq!(
        entered(&drain(&mut rx), "svc"),
        vec![UnitState::Starting, UnitState::Active]
    );
}

#[tokio::test]
async fn a_failed_build_fails_the_start_without_spawning() {
    let marker = tempfile::NamedTempFile::new().unwrap();
    let path = marker.path().to_path_buf();
    std::fs::remove_file(&path).unwrap();
    let mut unit = Unit::new("svc", sh(&format!("touch {}; sleep 30", path.display())));
    unit.exec_build = Some(sh("echo 'syntax error' >&2; exit 2"));
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let err = manager.start("svc").await.unwrap_err();
    assert!(
        matches!(err, ManagerError::BuildFailed { code: 2, .. }),
        "unexpected error: {err}"
    );
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Failed));
    let status = manager.status().await.unwrap();
    let exit = status.units[0].last_exit.clone().unwrap();
    assert_eq!(exit.reason, ExitReason::BuildFailed);
    assert_eq!(exit.code, Some(2));
    assert!(!path.exists(), "the main command must not have run");
}

#[tokio::test]
async fn the_manager_stays_responsive_during_a_build() {
    let mut slow = sleeper("slow");
    slow.exec_build = Some(sh("sleep 30"));
    let (manager, _logs) = temp_logs::manager(map(vec![slow, sleeper("other")]));

    let building = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start("slow").await })
    };
    assert!(wait_for(&manager, "slow", UnitState::Building).await);

    // Another unit starts while the build is still running.
    manager.start("other").await.unwrap();
    assert_eq!(state_of(&manager, "other").await, Some(UnitState::Active));

    // Stopping the building unit cancels the build and fails its start.
    manager.stop("slow").await.unwrap();
    let err = building.await.unwrap().unwrap_err();
    assert!(
        matches!(err, ManagerError::Aborted { .. }),
        "unexpected error: {err}"
    );
    assert_eq!(state_of(&manager, "slow").await, Some(UnitState::Inactive));
}

#[tokio::test]
async fn stopping_a_unit_cancels_its_start_waiting_on_a_dependency() {
    let mut dep = sleeper("dep");
    dep.exec_build = Some(sh("sleep 0.5"));
    let mut svc = sleeper("svc");
    svc.dependencies.requires.insert(UnitName::new("dep"));
    let (manager, _logs) = temp_logs::manager(map(vec![dep, svc]));

    let starting = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start("svc").await })
    };
    assert!(wait_for(&manager, "dep", UnitState::Building).await);

    manager.stop("svc").await.unwrap();
    let err = starting.await.unwrap().unwrap_err();
    assert!(
        matches!(err, ManagerError::Aborted { .. }),
        "unexpected error: {err}"
    );

    // The dependency was not stopped, and coming up does not start the unit.
    assert!(wait_for(&manager, "dep", UnitState::Active).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Inactive));
}

#[tokio::test]
async fn concurrent_starts_share_one_build() {
    let counter = tempfile::NamedTempFile::new().unwrap();
    let mut unit = sleeper("svc");
    unit.exec_build = Some(sh(&format!(
        "echo x >> {}; sleep 0.2",
        counter.path().display()
    )));
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let (a, b) = tokio::join!(manager.start("svc"), manager.start("svc"));
    a.unwrap();
    b.unwrap();

    let builds = std::fs::read_to_string(counter.path()).unwrap();
    assert_eq!(builds.lines().count(), 1, "the build should have run once");
}

#[tokio::test]
async fn a_dependents_start_waits_for_a_building_dependency() {
    let mut db = sleeper("db");
    db.exec_build = Some(sh("sleep 0.2"));
    let mut api = sleeper("api");
    api.dependencies.requires.insert(UnitName::new("db"));
    let (manager, _logs) = temp_logs::manager(map(vec![db, api]));

    manager.start("api").await.unwrap();

    assert_eq!(state_of(&manager, "db").await, Some(UnitState::Active));
    assert_eq!(state_of(&manager, "api").await, Some(UnitState::Active));
}

#[tokio::test]
async fn a_failed_dependency_build_is_blamed_on_the_dependency() {
    let mut db = sleeper("db");
    db.exec_build = Some(sh("exit 1"));
    let mut api = sleeper("api");
    api.dependencies.requires.insert(UnitName::new("db"));
    let (manager, _logs) = temp_logs::manager(map(vec![db, api]));

    let err = manager.start("api").await.unwrap_err();
    match err {
        ManagerError::DependencyFailed {
            dependency, source, ..
        } => {
            assert_eq!(dependency.as_str(), "db");
            assert!(matches!(*source, ManagerError::BuildFailed { .. }));
        }
        other => panic!("unexpected error: {other}"),
    }
    // The dependent was never touched.
    assert_ne!(state_of(&manager, "api").await, Some(UnitState::Active));
}

#[tokio::test]
async fn a_probed_unit_is_starting_until_it_accepts_connections() {
    let closed = closed_addr();
    let mut unit = sleeper("svc");
    unit.readiness = Some(Readiness {
        timeout: None,
        ..Readiness::new(Probe::Tcp(closed.addr()))
    });
    let (manager, mut rx, _logs) = temp_logs::with_events(map(vec![unit]));

    let starting = {
        let manager = manager.clone();
        tokio::spawn(async move { manager.start("svc").await })
    };
    assert!(wait_for(&manager, "svc", UnitState::Starting).await);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!starting.is_finished(), "start must wait for readiness");

    // Stand in for the service binding its port.
    let _listener = closed.listen();
    starting.await.unwrap().unwrap();

    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Active));
    assert_eq!(
        entered(&drain(&mut rx), "svc"),
        vec![UnitState::Starting, UnitState::Active]
    );
}

#[tokio::test]
async fn a_probe_timeout_stops_the_unit_and_fails_the_start() {
    let closed = closed_addr();
    let mut unit = sleeper("svc");
    unit.readiness = Some(Readiness {
        timeout: Some(Duration::from_millis(150)),
        ..Readiness::new(Probe::Tcp(closed.addr()))
    });
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let err = manager.start("svc").await.unwrap_err();
    assert!(
        matches!(err, ManagerError::NotReady { .. }),
        "unexpected error: {err}"
    );
    let status = manager.status().await.unwrap();
    assert_eq!(status.units[0].state, UnitState::Failed);
    assert!(
        status.units[0].pid.is_none(),
        "the process should be stopped"
    );
}

#[tokio::test]
async fn a_unit_that_exits_before_ready_fails_the_start() {
    let closed = closed_addr();
    let mut unit = Unit::new("svc", sh("exit 3"));
    unit.readiness = Some(Readiness {
        timeout: None,
        ..Readiness::new(Probe::Tcp(closed.addr()))
    });
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let err = manager.start("svc").await.unwrap_err();
    assert!(
        matches!(err, ManagerError::ExitedBeforeReady { code: Some(3), .. }),
        "unexpected error: {err}"
    );
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Failed));
}

/// Collects the `(new state, cause)` of every state change of `unit` seen so
/// far.
fn causes(
    events: &mut tokio::sync::mpsc::Receiver<SupervisorEvent>,
    unit: &str,
) -> Vec<(UnitState, Option<String>)> {
    let mut out = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let SupervisorEvent::UnitStateChanged(c) = event
            && c.unit.as_str() == unit
        {
            out.push((c.new, c.cause.map(|c| c.to_string())));
        }
    }
    out
}

#[tokio::test]
async fn a_start_reports_why_until_the_unit_is_up() {
    let mut units = BTreeMap::new();
    let mut db = sleeper("db");
    db.exec_build = Some(sh("true"));
    units.insert(db.name.clone(), db);
    let mut api = sleeper("api");
    api.dependencies.requires = ["db".into()].into();
    api.dependencies.after = ["db".into()].into();
    units.insert(api.name.clone(), api);

    let (manager, mut events, _logs) = temp_logs::with_events(units);
    manager.start_because("api", "request 7").await.unwrap();
    // A second start of a unit that is already up has nothing to explain.
    manager.start_because("api", "request 8").await.unwrap();

    assert_eq!(
        causes(&mut events, "api"),
        [
            (UnitState::Starting, Some("request 7".to_string())),
            (UnitState::Active, None),
        ]
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_dependency_reports_what_needed_it() {
    let mut units = BTreeMap::new();
    let mut db = sleeper("db");
    db.exec_build = Some(sh("true"));
    units.insert(db.name.clone(), db);
    let mut api = sleeper("api");
    api.dependencies.requires = ["db".into()].into();
    api.dependencies.after = ["db".into()].into();
    units.insert(api.name.clone(), api);

    let (manager, mut events, _logs) = temp_logs::with_events(units);
    manager.start_because("api", "warm").await.unwrap();

    assert_eq!(
        causes(&mut events, "db"),
        [
            (UnitState::Building, Some("needed by api".to_string())),
            (UnitState::Starting, Some("needed by api".to_string())),
            (UnitState::Active, None),
        ]
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failure_reports_how_it_failed() {
    let mut units = BTreeMap::new();
    let mut api = sleeper("api");
    api.exec_build = Some(sh("false"));
    units.insert(api.name.clone(), api);

    let (manager, mut events, _logs) = temp_logs::with_events(units);
    assert!(manager.start("api").await.is_err());

    let mut failure = None;
    while let Ok(event) = events.try_recv() {
        if let SupervisorEvent::UnitStateChanged(c) = event
            && c.new == UnitState::Failed
        {
            failure = c.exit;
        }
    }
    let failure = failure.expect("the failure carries its exit");
    assert_eq!(failure.reason, ExitReason::BuildFailed);
    assert_eq!(failure.code, Some(1));
    manager.shutdown().await.unwrap();
}
