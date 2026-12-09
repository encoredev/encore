//! A unit runs as instances; those of a unit that is not exclusive overlap.
//! See `docs/adr/0001-a-unit-runs-as-instances.md`. Unix-only, since the units
//! are `sh` scripts.
#![cfg(unix)]

mod temp_logs;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use encore_procmgr::{
    CommandSpec, InstanceId, Manager, ManagerError, SupervisorEvent, Unit, UnitName, UnitState,
    UnitStatus,
};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A unit running `script` under `sh`.
fn script(name: &str, script: &str) -> Unit {
    Unit::new(name, CommandSpec::new("sh", ["-c", script]))
}

/// A unit that sleeps, and whose instances overlap.
fn overlapping(name: &str) -> Unit {
    let mut unit = script(name, "sleep 30");
    unit.exclusive = false;
    unit
}

/// A unit that takes `secs` to stop: it ignores the request to terminate, and
/// is killed when its stop timeout runs out. Started with [`start_slow`], which
/// gives it the moment it takes to begin ignoring it.
fn slow_to_stop(name: &str, secs: u64) -> Unit {
    let mut unit = script(name, "trap '' TERM; while true; do sleep 0.1; done");
    unit.stop_timeout = Duration::from_secs(secs);
    unit
}

/// Starts a [`slow_to_stop`] unit, and waits for its shell to have set its
/// trap: a stop before that ends it at once.
async fn start_slow(m: &Manager, unit: &str) {
    m.start(unit).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
}

fn map(units: Vec<Unit>) -> BTreeMap<UnitName, Unit> {
    units.into_iter().map(|u| (u.name.clone(), u)).collect()
}

async fn status_of(m: &Manager, unit: &str) -> UnitStatus {
    m.status()
        .await
        .unwrap()
        .units
        .into_iter()
        .find(|u| u.name.as_str() == unit)
        .expect("the unit is configured")
}

fn instance_state(status: &UnitStatus, id: InstanceId) -> Option<UnitState> {
    status
        .instances
        .iter()
        .find(|i| i.id == id)
        .map(|i| i.state)
}

fn pid_of(status: &UnitStatus, id: InstanceId) -> u32 {
    status
        .instances
        .iter()
        .find(|i| i.id == id)
        .and_then(|i| i.pid)
        .expect("the instance runs a process")
}

fn alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

async fn until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

#[tokio::test]
async fn an_instance_starts_beside_a_running_one_and_each_stops_alone() {
    let (manager, _logs) = temp_logs::manager(map(vec![overlapping("svc")]));
    let first = manager.instance_id();
    let second = manager.instance_id();
    assert_ne!(first, second);

    manager.start_instance("svc", first, None).await.unwrap();
    manager.start_instance("svc", second, None).await.unwrap();
    let status = status_of(&manager, "svc").await;
    assert_eq!(instance_state(&status, first), Some(UnitState::Active));
    assert_eq!(instance_state(&status, second), Some(UnitState::Active));
    assert_ne!(pid_of(&status, first), pid_of(&status, second));
    // The newest instance that is up is the unit's.
    assert_eq!(status.instance, Some(second));
    let first_pid = pid_of(&status, first);

    manager.stop_instance(first).await.unwrap();
    assert!(
        until(|| !alive(first_pid)).await,
        "the first instance's process is gone"
    );
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.state, UnitState::Active);
    assert_eq!(instance_state(&status, second), Some(UnitState::Active));
    assert_eq!(status.instances.len(), 1, "{:?}", status.instances);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_start_does_not_wait_for_an_instance_on_its_way_down() {
    let mut unit = slow_to_stop("svc", 3);
    unit.exclusive = false;
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    start_slow(&manager, "svc").await;
    let old = status_of(&manager, "svc").await.instance.unwrap();
    let _stopping = manager.begin_stop("svc").await.unwrap();

    let started = Instant::now();
    manager.start("svc").await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the start waited {:?} for the old instance",
        started.elapsed()
    );
    let status = status_of(&manager, "svc").await;
    let new = status.instance.unwrap();
    assert_ne!(new, old);
    assert_eq!(instance_state(&status, old), Some(UnitState::Stopping));
    assert_eq!(instance_state(&status, new), Some(UnitState::Active));

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_exclusive_units_start_waits_for_its_instance_on_its_way_down() {
    let (manager, _logs) = temp_logs::manager(map(vec![slow_to_stop("svc", 1)]));

    start_slow(&manager, "svc").await;
    let _stopping = manager.begin_stop("svc").await.unwrap();
    let started = Instant::now();
    manager.start("svc").await.unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "the start ran beside the stopping instance after {:?}",
        started.elapsed()
    );
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.instances.len(), 1, "{:?}", status.instances);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_exclusive_unit_refuses_a_second_instance() {
    let (manager, _logs) = temp_logs::manager(map(vec![script("svc", "sleep 30")]));
    manager.start("svc").await.unwrap();
    let err = manager
        .start_instance("svc", manager.instance_id(), None)
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::Exclusive { .. }), "{err}");
    manager.shutdown().await.unwrap();
}

/// The bug instances were introduced for: a unit retired, and one of the same
/// name configured and started while the retired one is still on its way
/// down. The old one's end must not be taken for the new one's.
#[tokio::test]
async fn a_name_used_again_while_its_retired_unit_stops_is_another_instance() {
    let mut unit = slow_to_stop("svc", 1);
    unit.exclusive = false;
    let (manager, _logs) = temp_logs::manager(map(vec![unit.clone()]));

    start_slow(&manager, "svc").await;
    let old = status_of(&manager, "svc").await;
    let old_pid = old.pid.unwrap();

    manager.retire("svc").await.unwrap();
    manager.reload_config(map(vec![unit])).await.unwrap();
    manager.start("svc").await.unwrap();
    let new = status_of(&manager, "svc").await;
    let new_pid = new.pid.unwrap();
    assert_ne!(new.instance, old.instance);

    // Once the old one is gone, the new one is still the unit's, and running.
    assert!(
        until(|| !alive(old_pid)).await,
        "the retired instance stopped"
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.state, UnitState::Active);
    assert_eq!(status.pid, Some(new_pid));
    assert!(alive(new_pid));

    // And it is still the manager's to stop.
    manager.stop("svc").await.unwrap();
    assert!(until(|| !alive(new_pid)).await, "the new instance stopped");
}

#[tokio::test]
async fn a_definition_change_reaches_only_the_instances_started_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("marker");
    let make = |marker: &str| {
        let mut unit = script(
            "svc",
            &format!("echo $MARKER >> {}; sleep 30", out.display()),
        );
        unit.exclusive = false;
        unit.env.insert("MARKER".into(), marker.into());
        unit
    };
    let (manager, _logs) = temp_logs::manager(map(vec![make("one")]));

    let first = manager.instance_id();
    manager.start_instance("svc", first, None).await.unwrap();
    let pid = status_of(&manager, "svc").await.pid.unwrap();
    // A start returns once the process is spawned, not once it has written
    // anything: else the second instance's marker can land first.
    assert!(
        until(|| std::fs::read_to_string(&out).is_ok_and(|s| s == "one\n")).await,
        "the first instance wrote its marker"
    );

    let report = manager.reload_config(map(vec![make("two")])).await.unwrap();
    assert!(report.restarted.is_empty(), "{report:?}");
    assert!(report.reloaded.is_empty(), "{report:?}");
    assert_eq!(pid_of(&status_of(&manager, "svc").await, first), pid);

    let second = manager.instance_id();
    manager.start_instance("svc", second, None).await.unwrap();
    assert!(
        until(|| std::fs::read_to_string(&out).is_ok_and(|s| s.lines().count() == 2)).await,
        "both instances wrote their marker"
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "one\ntwo\n");

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn events_name_the_instance_they_are_about() {
    let (manager, mut events, _logs) = temp_logs::with_events(map(vec![overlapping("svc")]));
    let first = manager.instance_id();
    let second = manager.instance_id();
    manager.start_instance("svc", first, None).await.unwrap();
    manager.start_instance("svc", second, None).await.unwrap();

    let mut active = Vec::new();
    while active.len() < 2 {
        let event = tokio::time::timeout(TIMEOUT, events.recv())
            .await
            .unwrap()
            .unwrap();
        if let SupervisorEvent::UnitStateChanged(c) = event
            && c.new == UnitState::Active
        {
            active.push(c.instance);
        }
    }
    assert_eq!(active, [first, second]);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn overlapping_instances_write_process_log_files_of_their_own() {
    let mut unit = script("svc", "echo started; sleep 30");
    unit.exclusive = false;
    let (manager, logs) = temp_logs::manager(map(vec![unit]));
    let first = manager.instance_id();
    let second = manager.instance_id();
    manager.start_instance("svc", first, None).await.unwrap();
    manager.start_instance("svc", second, None).await.unwrap();

    let file = |id: InstanceId| {
        let name = encore_procmgr::instance_log_name(&UnitName::from("svc"), id);
        logs.path().join(encore_log_files::file_name(name.as_str()))
    };
    assert!(
        until(|| file(first).exists() && file(second).exists()).await,
        "each instance has its own file in {:?}",
        std::fs::read_dir(logs.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>()
    );
    manager.shutdown().await.unwrap();
}

/// A caller that takes an id and starts it off-task can be asked to stop it
/// before the start has reached the manager. The instance is then stopped
/// before it ran: its start, once it arrives, is refused, and nothing runs.
#[tokio::test]
async fn an_instance_stopped_before_its_start_arrives_never_runs() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let mut unit = script("svc", &format!("touch {}; sleep 30", marker.display()));
    unit.exclusive = false;
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let id = manager.instance_id();
    manager.stop_instance(id).await.unwrap();
    let err = manager.start_instance("svc", id, None).await.unwrap_err();
    assert!(matches!(err, ManagerError::Aborted { .. }), "{err}");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!marker.exists(), "the stopped instance ran");
    assert!(status_of(&manager, "svc").await.instances.is_empty());

    // An id never handed out is still unknown.
    let err = manager
        .stop_instance(InstanceId(u64::MAX))
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::UnknownInstance(_)), "{err}");
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_instance_of_one_unit_is_not_started_as_another() {
    let (manager, _logs) = temp_logs::manager(map(vec![overlapping("a"), overlapping("b")]));
    let id = manager.instance_id();
    manager.start_instance("a", id, None).await.unwrap();

    let err = manager.start_instance("b", id, None).await.unwrap_err();
    assert!(
        matches!(&err, ManagerError::InstanceOfAnotherUnit { instance, unit }
            if *instance == id && unit.as_str() == "a"),
        "{err}"
    );
    assert!(status_of(&manager, "b").await.instances.is_empty());
}

#[tokio::test]
async fn an_instance_id_never_handed_out_is_not_started() {
    let (manager, _logs) = temp_logs::manager(map(vec![overlapping("svc")]));
    let handed_out = manager.instance_id();
    for id in [InstanceId(handed_out.0 + 1), InstanceId(u64::MAX)] {
        let err = manager.start_instance("svc", id, None).await.unwrap_err();
        assert!(matches!(err, ManagerError::UnknownInstance(_)), "{err}");
    }
    assert!(status_of(&manager, "svc").await.instances.is_empty());
    // The next id handed out is the one refused, and starts.
    let next = manager.instance_id();
    assert_eq!(next, InstanceId(handed_out.0 + 1));
    manager.start_instance("svc", next, None).await.unwrap();
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_instance_is_restarted_though_a_newer_one_was_stopped() {
    let mut unit = overlapping("svc");
    unit.restart = encore_procmgr::RestartPolicy::OnFailure;
    unit.restart_delay = Duration::from_millis(50);
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));
    let older = manager.instance_id();
    let newer = manager.instance_id();
    manager.start_instance("svc", older, None).await.unwrap();
    manager.start_instance("svc", newer, None).await.unwrap();
    manager.stop_instance(newer).await.unwrap();

    // The older one, killed, is the unit's newest that runs: it is restarted.
    let pid = pid_of(&status_of(&manager, "svc").await, older);
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    let mut restarted = false;
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        let status = status_of(&manager, "svc").await;
        if instance_state(&status, older) == Some(UnitState::Active)
            && status
                .instances
                .iter()
                .find(|i| i.id == older)
                .and_then(|i| i.pid)
                .is_some_and(|p| p != pid)
        {
            restarted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(restarted, "the older instance was restarted");
}

#[tokio::test]
async fn an_instance_a_newer_one_replaced_while_it_waited_to_restart_is_not_restarted() {
    let mut unit = overlapping("svc");
    unit.restart = encore_procmgr::RestartPolicy::OnFailure;
    unit.restart_delay = Duration::from_millis(500);
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));
    let older = manager.instance_id();
    manager.start_instance("svc", older, None).await.unwrap();
    let pid = pid_of(&status_of(&manager, "svc").await, older);
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    let deadline = Instant::now() + TIMEOUT;
    while instance_state(&status_of(&manager, "svc").await, older) == Some(UnitState::Active) {
        assert!(
            Instant::now() < deadline,
            "the older instance never went down"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Started while the older one waits out its restart delay.
    let newer = manager.instance_id();
    manager.start_instance("svc", newer, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1000)).await;

    let status = status_of(&manager, "svc").await;
    assert_eq!(instance_state(&status, newer), Some(UnitState::Active));
    assert!(
        !matches!(
            instance_state(&status, older),
            Some(UnitState::Active | UnitState::Starting)
        ),
        "the older instance was restarted beside the newer"
    );
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_unit_taken_out_mid_restart_is_not_started_again_when_declared_again() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("started");
    let (manager, _logs) = temp_logs::manager(map(vec![slow_to_stop("svc", 1)]));
    start_slow(&manager, "svc").await;

    let restarting = tokio::spawn({
        let manager = manager.clone();
        async move { manager.restart("svc").await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    manager.retire("svc").await.unwrap();
    let again = script("svc", &format!("touch {}; sleep 30", marker.display()));
    manager.reload_config(map(vec![again])).await.unwrap();

    // The restart ends once the old instance is down, without starting the
    // unit declared since.
    let restarted = tokio::time::timeout(TIMEOUT, restarting)
        .await
        .unwrap()
        .unwrap();
    assert!(restarted.is_err(), "the restart went through");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!marker.exists(), "the unit declared again was started");
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_stop_says_when_the_instance_it_stopped_never_ran() {
    let (manager, _logs) = temp_logs::manager(map(vec![overlapping("svc")]));

    // Stopped before its start arrived: once the start is refused, it is
    // known never to run.
    let early = manager.instance_id();
    let mut stopping = manager.begin_stop_instance(early).await.unwrap();
    let err = manager
        .start_instance("svc", early, None)
        .await
        .unwrap_err();
    assert!(matches!(err, ManagerError::Aborted { .. }), "{err}");
    assert!(stopping.withdrawn().await);
    stopping.finished().await.unwrap();

    // One that ran was not withdrawn.
    let ran = manager.instance_id();
    manager.start_instance("svc", ran, None).await.unwrap();
    let mut stopping = manager.begin_stop_instance(ran).await.unwrap();
    assert!(!stopping.withdrawn().await);
    stopping.finished().await.unwrap();
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_overlapping_instance_on_an_older_definition_is_replaced_not_reloaded() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("reloaded");
    let mut unit = overlapping("svc");
    unit.exec_reload = vec![CommandSpec::new(
        "sh",
        ["-c", &format!("touch {}", marker.display())],
    )];
    let (manager, _logs) = temp_logs::manager(map(vec![unit.clone()]));
    let first = manager.instance_id();
    manager.start_instance("svc", first, None).await.unwrap();

    // Started from the definition there is: reloaded in place.
    manager.reload("svc").await.unwrap();
    assert!(marker.exists(), "the reload hook ran");
    std::fs::remove_file(&marker).unwrap();
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.instances.len(), 1);

    // The definition changed since: a new instance takes over, and the new
    // hook never runs against the process the old one started.
    unit.env.insert("CHANGED".into(), "1".into());
    manager.reload_config(map(vec![unit])).await.unwrap();
    manager.reload("svc").await.unwrap();
    assert!(
        !marker.exists(),
        "the new hook ran against the old instance"
    );
    let status = status_of(&manager, "svc").await;
    let newest = status.instances.iter().map(|i| i.id).max().unwrap();
    assert_ne!(newest, first);
    assert_eq!(instance_state(&status, newest), Some(UnitState::Active));
    manager.shutdown().await.unwrap();
}
