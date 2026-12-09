//! Integration tests for the [`SupervisorEvent`] stream. Unix-only, since
//! they rely on `sh`/`sleep`.
#![cfg(unix)]

mod temp_logs;

use std::collections::BTreeMap;
use std::time::Duration;

use encore_procmgr::{
    CommandSpec, Manager, ProcessLogs, SupervisorConfig, SupervisorEvent, Unit, UnitName, UnitState,
};
use tokio::sync::mpsc::Receiver;

fn map(units: Vec<Unit>) -> BTreeMap<UnitName, Unit> {
    units.into_iter().map(|u| (u.name.clone(), u)).collect()
}

const TIMEOUT: Duration = Duration::from_secs(5);

/// Collect events until `done` returns true for one (which is included), or the
/// timeout elapses / the stream closes.
async fn collect_until<F>(rx: &mut Receiver<SupervisorEvent>, mut done: F) -> Vec<SupervisorEvent>
where
    F: FnMut(&SupervisorEvent) -> bool,
{
    let mut events = Vec::new();
    let _ = tokio::time::timeout(TIMEOUT, async {
        while let Some(event) = rx.recv().await {
            let stop = done(&event);
            events.push(event);
            if stop {
                return;
            }
        }
    })
    .await;
    events
}

/// All `(old, new)` state transitions seen for `unit`.
fn transitions(events: &[SupervisorEvent], unit: &str) -> Vec<(UnitState, UnitState)> {
    events
        .iter()
        .filter_map(|e| match e {
            SupervisorEvent::UnitStateChanged(c) if c.unit.as_str() == unit => Some((c.old, c.new)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn emits_state_transitions_on_start() {
    let units = map(vec![Unit::new("svc", CommandSpec::new("sleep", ["30"]))]);
    let (manager, mut events, _logs) = temp_logs::with_events(units);

    manager.start("svc").await.unwrap();

    let collected = collect_until(&mut events, |e| {
        matches!(e, SupervisorEvent::UnitStateChanged(c) if c.unit.as_str() == "svc" && c.new == UnitState::Active)
    })
    .await;

    let seen = transitions(&collected, "svc");
    assert!(
        seen.contains(&(UnitState::Inactive, UnitState::Starting)),
        "expected Inactive→Starting, got {seen:?}"
    );
    assert!(
        seen.contains(&(UnitState::Starting, UnitState::Active)),
        "expected Starting→Active, got {seen:?}"
    );
}

#[tokio::test]
async fn emits_process_exited_with_status() {
    let units = map(vec![Unit::new(
        "boom",
        CommandSpec::new("sh", ["-c", "exit 3"]),
    )]);
    let (manager, mut events, _logs) = temp_logs::with_events(units);

    manager.start("boom").await.unwrap();

    let collected = collect_until(
        &mut events,
        |e| matches!(e, SupervisorEvent::ProcessExited(x) if x.unit.as_str() == "boom"),
    )
    .await;

    let exit = collected
        .iter()
        .find_map(|e| match e {
            SupervisorEvent::ProcessExited(x) if x.unit.as_str() == "boom" => Some(x),
            _ => None,
        })
        .expect("should have received a ProcessExited event");
    assert_eq!(exit.status, Some(3));
}

#[tokio::test]
async fn a_stalled_consumer_drops_events_without_stalling_the_manager() {
    // A one-slot buffer with a consumer that never reads: events overflow and
    // are counted, and the manager keeps supervising.
    let dir = tempfile::tempdir().unwrap();
    let config = SupervisorConfig {
        event_buffer: 1,
        ..SupervisorConfig::new(ProcessLogs::new(dir.path()))
    };
    let units = map(vec![Unit::new(
        "spewer",
        CommandSpec::new("sh", ["-c", "for i in $(seq 1 200); do echo line-$i; done"]),
    )]);
    let (manager, events) = Manager::with_events(units, config);
    // Hold the receiver but never read it, simulating a stalled consumer.
    let _stalled = events;

    manager.start("spewer").await.unwrap();

    let dropped = tokio::time::timeout(TIMEOUT, async {
        loop {
            let snap = manager.status().await.unwrap();
            let state = snap
                .units
                .iter()
                .find(|u| u.name.as_str() == "spewer")
                .map(|u| u.state);
            if state == Some(UnitState::Inactive) {
                return snap.dropped_events;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("spewer should reach Inactive without stalling");

    assert!(
        dropped > 0,
        "a stalled consumer with a 1-slot buffer should have dropped events"
    );
}
