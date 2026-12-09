//! Integration tests for the commands around a unit's process: those run ahead
//! of its build step (`exec_build_pre`), and those run once its process has
//! exited (`exec_stop_post`). Unix-only, since they rely on `sh`.
#![cfg(unix)]

mod temp_logs;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use encore_procmgr::{
    CommandSpec, ExecStopPost, ExitReason, Manager, ManagerError, Readiness, RestartPolicy,
    SupervisorEvent, Unit, UnitName, UnitState,
};

fn map(units: Vec<Unit>) -> BTreeMap<UnitName, Unit> {
    units.into_iter().map(|u| (u.name.clone(), u)).collect()
}

/// A unit whose process appends `start` to `journal` and then runs `then`.
fn journaling(journal: &Path, then: &str) -> Unit {
    Unit::new(
        "svc",
        CommandSpec::shell(format!("echo start >> {}; {then}", journal.display())),
    )
}

/// A unit whose process appends `start` to `journal` and then stays up,
/// active once it has written that.
fn serving(journal: &Path) -> Unit {
    let mut unit = journaling(journal, "sleep 30");
    unit.readiness = Some(Readiness {
        timeout: Some(Duration::from_secs(5)),
        ..Readiness::alive(Duration::from_millis(200))
    });
    unit
}

/// A shell command appending `word` to `journal`.
fn note(journal: &Path, word: &str) -> CommandSpec {
    CommandSpec::shell(format!("echo {word} >> {}", journal.display()))
}

/// The process's `after`: notes `after=<its exit code>`.
fn after(journal: &Path) -> ExecStopPost {
    ExecStopPost {
        commands: vec![CommandSpec::shell(format!(
            "echo \"after=$EXIT_CODE\" >> {}",
            journal.display()
        ))],
        exit_code_env: Some("EXIT_CODE".to_string()),
        timeout: Some(Duration::from_secs(10)),
    }
}

fn read(journal: &Path) -> Vec<String> {
    std::fs::read_to_string(journal)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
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

/// Waits until `journal` has `lines` lines, for up to five seconds.
async fn wait_for_lines(journal: &Path, lines: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let read = read(journal);
        if read.len() >= lines || Instant::now() > deadline {
            return read;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn commands_ahead_of_the_build_run_before_it_as_part_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let mut unit = serving(&journal);
    unit.exec_build_pre = vec![note(&journal, "before"), CommandSpec::shell("echo said")];
    unit.exec_build = Some(note(&journal, "build"));
    let (manager, mut rx, _logs) = temp_logs::with_events(map(vec![unit]));

    manager.start("svc").await.unwrap();
    assert_eq!(read(&journal), ["before", "build", "start"]);

    let mut entered = Vec::new();
    let mut output = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            SupervisorEvent::UnitStateChanged(c) => entered.push(c.new),
            SupervisorEvent::Output(o) => output.extend_from_slice(&o.bytes),
            _ => {}
        }
    }
    assert_eq!(
        entered,
        [UnitState::Building, UnitState::Starting, UnitState::Active]
    );
    // Their output is the build's.
    assert_eq!(String::from_utf8_lossy(&output), "said\n");
}

#[tokio::test]
async fn commands_ahead_of_the_build_build_a_unit_without_a_build_step() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let mut unit = serving(&journal);
    unit.exec_build_pre = vec![note(&journal, "before")];
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    manager.start("svc").await.unwrap();
    assert_eq!(read(&journal), ["before", "start"]);
}

#[tokio::test]
async fn a_failing_command_ahead_of_the_build_fails_the_start_as_a_build_does() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let mut unit = serving(&journal);
    unit.exec_build_pre = vec![CommandSpec::shell("echo broken >&2; exit 4")];
    unit.exec_build = Some(note(&journal, "build"));
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let err = manager.start("svc").await.unwrap_err();
    match &err {
        ManagerError::BuildFailed { program, code, .. } => {
            assert_eq!(program, "echo broken >&2; exit 4", "named by its line");
            assert_eq!(*code, 4);
        }
        other => panic!("unexpected error: {other}"),
    }
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Failed));
    let status = manager.status().await.unwrap();
    let exit = status.units[0].last_exit.clone().unwrap();
    assert_eq!(exit.reason, ExitReason::BuildFailed);
    // Neither the build nor the process ran.
    assert!(read(&journal).is_empty(), "{:?}", read(&journal));
}

#[tokio::test]
async fn commands_after_the_process_are_told_how_it_exited() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let mut unit = journaling(&journal, "sleep 0.2; exit 3");
    unit.exec_stop_post = after(&journal);
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    manager.start("svc").await.unwrap();
    assert_eq!(wait_for_lines(&journal, 2).await, ["start", "after=3"]);
    // The exit is reported once they have run.
    let deadline = Instant::now() + Duration::from_secs(5);
    while state_of(&manager, "svc").await != Some(UnitState::Failed) {
        assert!(Instant::now() < deadline, "the exit was never reported");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn commands_after_a_stopped_process_have_run_once_the_stop_has() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let mut unit = serving(&journal);
    unit.exec_stop_post = after(&journal);
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    manager.start("svc").await.unwrap();
    manager.stop("svc").await.unwrap();
    // Stopped by the manager: no code of its own to tell.
    assert_eq!(read(&journal), ["start", "after="]);
}

#[tokio::test]
async fn a_restart_runs_the_old_process_commands_after_before_the_new_ones_ahead() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let mut unit = serving(&journal);
    unit.exec_build_pre = vec![note(&journal, "before")];
    unit.exec_stop_post = after(&journal);
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    manager.start("svc").await.unwrap();
    manager.restart("svc").await.unwrap();
    assert_eq!(
        read(&journal),
        ["before", "start", "after=", "before", "start"]
    );
}

#[tokio::test]
async fn an_automatic_restart_waits_for_the_commands_after_the_exit() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let mut unit = journaling(&journal, "exit 1");
    unit.exec_build_pre = vec![note(&journal, "before")];
    unit.exec_stop_post = after(&journal);
    unit.exec_stop_post
        .commands
        .insert(0, CommandSpec::shell("sleep 0.2"));
    unit.restart = RestartPolicy::OnFailure;
    unit.restart_delay = Duration::ZERO;
    unit.max_restarts = Some(1);
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let _ = manager.start("svc").await;
    assert_eq!(
        wait_for_lines(&journal, 6).await,
        ["before", "start", "after=1", "before", "start", "after=1"]
    );
}

#[tokio::test]
async fn a_command_after_the_process_that_hangs_is_killed_so_the_stop_ends() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let mut unit = serving(&journal);
    unit.exec_stop_post = ExecStopPost {
        commands: vec![
            CommandSpec::shell("sleep 30"),
            // Those after it still run.
            note(&journal, "next"),
        ],
        exit_code_env: None,
        timeout: Some(Duration::from_millis(300)),
    };
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    manager.start("svc").await.unwrap();
    let began = Instant::now();
    manager.stop("svc").await.unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "the stop took {:?}",
        began.elapsed()
    );
    assert_eq!(read(&journal), ["start", "next"]);
    assert_eq!(state_of(&manager, "svc").await, Some(UnitState::Inactive));
}

#[tokio::test]
async fn a_shell_command_runs_its_line_as_written() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let mut unit = serving(&journal);
    let mut before = CommandSpec::shell(format!(
        "echo \"quoted $GREETING\" 'single' >> {}",
        journal.display()
    ));
    before.env.insert("GREETING".into(), "hello".into());
    unit.exec_build_pre = vec![before];
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    manager.start("svc").await.unwrap();
    assert_eq!(read(&journal), ["quoted hello single", "start"]);
}
