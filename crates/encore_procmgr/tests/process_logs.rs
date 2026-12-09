//! Integration tests for process log files. Unix-only, since they rely on `sh`.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use encore_log_files::{self as log_files, CriLine, Stream};
use encore_procmgr::process_logs::MAX_LINE;
use encore_procmgr::{
    CommandSpec, Manager, ProcessLogs, StatusSnapshot, SupervisorConfig, SupervisorEvent, Unit,
    UnitName, UnitState,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn sh(name: &str, script: &str) -> BTreeMap<UnitName, Unit> {
    let unit = Unit::new(name, CommandSpec::new("sh", ["-c", script]));
    BTreeMap::from([(unit.name.clone(), unit)])
}

fn config(logs: ProcessLogs) -> SupervisorConfig {
    SupervisorConfig::new(logs)
}

/// Every line of the file at `path`, parsed.
fn lines(path: &Path) -> Vec<(Stream, bool, Vec<u8>)> {
    let bytes = std::fs::read(path).unwrap_or_default();
    bytes
        .split_inclusive(|&b| b == b'\n')
        .map(|line| {
            let CriLine {
                stream,
                partial,
                content,
                ..
            } = log_files::parse_line(line).unwrap_or_else(|| panic!("not a CRI line: {line:?}"));
            (stream, partial, content.to_vec())
        })
        .collect()
}

fn text(lines: &[(Stream, bool, Vec<u8>)]) -> Vec<String> {
    lines
        .iter()
        .map(|(_, _, c)| String::from_utf8_lossy(c).into_owned())
        .collect()
}

/// Poll until the file at `path` has `n` lines.
async fn wait_for_lines(path: &Path, n: usize) -> Vec<(Stream, bool, Vec<u8>)> {
    wait_for_file(path, &format!("{n} lines"), |found| found.len() >= n).await
}

/// Poll until the lines of the file at `path` satisfy `done`, `what` naming
/// it for the failure.
async fn wait_for_file(
    path: &Path,
    what: &str,
    done: impl Fn(&[(Stream, bool, Vec<u8>)]) -> bool,
) -> Vec<(Stream, bool, Vec<u8>)> {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let found = lines(path);
            if done(&found) {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{what} expected in {}, found {:?}",
            path.display(),
            text(&lines(path))
        )
    })
}

/// Poll until `unit` reaches `target`, returning the snapshot.
async fn wait_for_state(m: &Manager, unit: &str, target: UnitState) -> StatusSnapshot {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let snap = m.status().await.unwrap();
            if snap
                .units
                .iter()
                .any(|u| u.name.as_str() == unit && u.state == target)
            {
                return snap;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{unit} should reach {target:?}"))
}

fn log_path(dir: &Path, unit: &str) -> PathBuf {
    dir.join(log_files::file_name(unit))
}

#[tokio::test]
async fn writes_both_streams_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let units = sh(
        "svc",
        "echo out-1; sleep 0.05; echo err-1 >&2; sleep 0.05; printf 'out-2\\r\\n'; sleep 0.05; printf tail >&2",
    );
    let (manager, _events) = Manager::with_events(units, config(ProcessLogs::new(dir.path())));
    manager.start("svc").await.unwrap();

    let found = wait_for_lines(&log_path(dir.path(), "svc"), 4).await;
    assert_eq!(
        found,
        vec![
            (Stream::Stdout, false, b"out-1".to_vec()),
            (Stream::Stderr, false, b"err-1".to_vec()),
            (Stream::Stdout, false, b"out-2".to_vec()),
            (Stream::Stderr, false, b"tail".to_vec()),
        ]
    );
}

#[tokio::test]
async fn splits_long_lines_into_pieces() {
    let dir = tempfile::tempdir().unwrap();
    let len = MAX_LINE * 2 + 100;
    let units = sh(
        "svc",
        &format!("head -c {len} /dev/zero | tr '\\0' a; echo; echo after"),
    );
    let (manager, _events) = Manager::with_events(units, config(ProcessLogs::new(dir.path())));
    manager.start("svc").await.unwrap();

    let found = wait_for_lines(&log_path(dir.path(), "svc"), 4).await;
    let shape: Vec<(bool, usize)> = found.iter().map(|(_, p, c)| (*p, c.len())).collect();
    assert_eq!(
        shape,
        vec![(true, MAX_LINE), (true, MAX_LINE), (false, 100), (false, 5)]
    );
}

#[tokio::test]
async fn rotates_keeping_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    let logs = ProcessLogs {
        dir: dir.path().to_path_buf(),
        max_bytes: 300,
        keep: 2,
    };
    let units = sh("svc", "for i in $(seq 1 60); do echo line-$i; done");
    let (manager, _events) = Manager::with_events(units, config(logs));
    manager.start("svc").await.unwrap();
    wait_for_state(&manager, "svc", UnitState::Inactive).await;

    let current = log_path(dir.path(), "svc");
    let newest = tokio::time::timeout(TIMEOUT, async {
        loop {
            let found = text(&lines(&current));
            if found.last().map(String::as_str) == Some("line-60") {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the last line should land in the current file");

    let rotated: Vec<_> = log_files::rotated_files(&current)
        .unwrap()
        .into_iter()
        .map(|(_, path)| path)
        .collect();
    assert_eq!(rotated.len(), 2, "{rotated:?}");
    let mut all = text(&lines(&rotated[0]));
    all.extend(text(&lines(&rotated[1])));
    all.extend(newest);
    // A contiguous tail of the output, oldest first.
    let first: usize = all[0].strip_prefix("line-").unwrap().parse().unwrap();
    let expected: Vec<String> = (first..=60).map(|i| format!("line-{i}")).collect();
    assert_eq!(all, expected);
    assert!(first > 1, "the oldest lines should have been rotated away");
    for path in [&current, &rotated[0], &rotated[1]] {
        let size = std::fs::metadata(path).unwrap().len();
        assert!(size <= 300, "{} is {size} bytes", path.display());
    }
}

#[tokio::test]
async fn a_burst_at_exit_is_in_the_file_once_drained() {
    let dir = tempfile::tempdir().unwrap();
    let units = sh("svc", "seq 1 200000 >&2; exit 1");
    let (manager, _events) = Manager::with_events(units, config(ProcessLogs::new(dir.path())));
    manager.start("svc").await.unwrap();
    wait_for_state(&manager, "svc", UnitState::Failed).await;
    manager.drain_logs(TIMEOUT).await.unwrap();
    let current = log_path(dir.path(), "svc");
    let rotated: usize = log_files::rotated_files(&current)
        .unwrap()
        .into_iter()
        .map(|(_, path)| lines(&path).len())
        .sum();
    assert_eq!(lines(&current).len() + rotated, 200_000);
    assert_eq!(manager.status().await.unwrap().dropped_log_lines, 0);
}

#[tokio::test]
async fn draining_waits_for_output_after_exit() {
    let dir = tempfile::tempdir().unwrap();
    // A background child keeps the pipes open and writes after the unit
    // exited.
    let units = sh("svc", "(sleep 0.3; seq 1 1000 >&2) & echo started");
    let (manager, _events) = Manager::with_events(units, config(ProcessLogs::new(dir.path())));
    manager.start("svc").await.unwrap();
    wait_for_state(&manager, "svc", UnitState::Inactive).await;
    manager.drain_logs(TIMEOUT).await.unwrap();
    assert_eq!(lines(&log_path(dir.path(), "svc")).len(), 1001);
}

#[tokio::test]
async fn restarts_append() {
    let dir = tempfile::tempdir().unwrap();
    let units = sh("svc", "echo run; printf tail");
    let (manager, _events) = Manager::with_events(units, config(ProcessLogs::new(dir.path())));
    let path = log_path(dir.path(), "svc");

    manager.start("svc").await.unwrap();
    wait_for_state(&manager, "svc", UnitState::Inactive).await;
    wait_for_lines(&path, 2).await;
    manager.start("svc").await.unwrap();
    wait_for_state(&manager, "svc", UnitState::Inactive).await;

    let found = wait_for_lines(&path, 4).await;
    assert_eq!(text(&found), ["run", "tail", "run", "tail"]);
    // An unterminated tail is a full line, never joined with the next run's.
    assert!(found.iter().all(|(_, partial, _)| !partial), "{found:?}");
}

#[tokio::test]
async fn a_restart_replaces_the_instance_id_in_the_child_and_measurements() {
    let dir = tempfile::tempdir().unwrap();
    let mut units = sh("svc", "echo \"$ENCORE_SERVICE_INSTANCE_ID\"; exec sleep 60");
    let unit = units.values_mut().next().unwrap();
    unit.env
        .insert("ENCORE_SERVICE_INSTANCE_ID".into(), "spoofed".into());
    let (manager, _events) = Manager::with_events(units, config(ProcessLogs::new(dir.path())));
    let path = log_path(dir.path(), "svc");

    manager.start("svc").await.unwrap();
    let mut measured = manager.measured_processes().await.unwrap();
    assert_eq!(measured.len(), 1);
    let first = measured.remove(0);
    assert_eq!(first.unit.as_str(), "svc");
    assert_eq!(
        text(&wait_for_lines(&path, 1).await),
        std::slice::from_ref(&first.service_instance_id)
    );
    assert_eq!(first.service_instance_id.len(), 32);

    manager.restart("svc").await.unwrap();
    let mut measured = manager.measured_processes().await.unwrap();
    assert_eq!(measured.len(), 1);
    let second = measured.remove(0);
    let found = wait_for_lines(&path, 2).await;
    manager.shutdown().await.unwrap();
    assert!(manager.measured_processes().await.unwrap().is_empty());

    assert_ne!(first.service_instance_id, second.service_instance_id);
    assert_eq!(
        text(&found),
        [first.service_instance_id, second.service_instance_id]
    );
}

#[tokio::test]
async fn an_unwritable_dir_does_not_block_the_child() {
    let dir = tempfile::tempdir().unwrap();
    // A directory under a regular file can never be created, even by root.
    let blocker = dir.path().join("file");
    std::fs::write(&blocker, "").unwrap();
    let units = sh(
        "svc",
        "for i in $(seq 1 2000); do echo line-$i; echo err-$i >&2; done",
    );
    let (manager, _events) =
        Manager::with_events(units, config(ProcessLogs::new(blocker.join("logs"))));
    manager.start("svc").await.unwrap();

    // The child exits cleanly, having written more than a pipe buffer holds.
    wait_for_state(&manager, "svc", UnitState::Inactive).await;
    let exit = manager.status().await.unwrap().units[0]
        .last_exit
        .clone()
        .unwrap();
    assert_eq!(exit.code, Some(0));

    // Every line is counted once both pipes are drained.
    tokio::time::timeout(TIMEOUT, async {
        while manager.status().await.unwrap().dropped_log_lines != 4000 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("every line should be counted as dropped");
}

#[tokio::test]
async fn lifecycle_commands_write_to_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let hook = |script: &str| CommandSpec::new("sh", ["-c", script]);
    let mut unit = Unit::new("svc", hook("echo main; exec sleep 30"));
    unit.exec_start_pre = vec![hook(
        "echo pre; echo pre-err >&2; printf 'hook-id=%s\\n' \"$ENCORE_SERVICE_INSTANCE_ID\"",
    )];
    unit.exec_start_post = vec![hook("echo post")];
    unit.exec_reload = vec![hook("echo reload")];
    unit.exec_stop = vec![hook("echo stop")];
    let units = BTreeMap::from([(unit.name.clone(), unit)]);
    let (manager, _events) = Manager::with_events(units, config(ProcessLogs::new(dir.path())));
    let path = log_path(dir.path(), "svc");

    manager.start("svc").await.unwrap();
    // Stopped before it prints, the main process would print nothing.
    wait_for_file(&path, "main's line", |found| {
        text(found).iter().any(|l| l == "main")
    })
    .await;
    manager.reload("svc").await.unwrap();
    manager.stop("svc").await.unwrap();

    let lines = wait_for_lines(&path, 7).await;
    let bytes = std::fs::read(&path).unwrap();
    let records = bytes
        .split_inclusive(|&byte| byte == b'\n')
        .map(|line| log_files::parse_line(line).unwrap());
    let id = records
        .clone()
        .find_map(|line| std::str::from_utf8(line.content.strip_prefix(b"hook-id=")?).ok())
        .unwrap();
    assert_eq!(id.len(), 32);
    let main = records
        .clone()
        .find(|line| line.content == b"main")
        .unwrap();
    assert_ne!(main.instance, Some(id));
    for payload in [b"pre".as_slice(), b"pre-err"] {
        assert_eq!(
            records
                .clone()
                .find(|line| line.content == payload)
                .unwrap()
                .instance,
            Some(id)
        );
    }
    let mut found: Vec<(Stream, String)> = lines
        .into_iter()
        .filter(|(_, _, content)| !content.starts_with(b"hook-id="))
        .map(|(stream, _, c)| (stream, String::from_utf8(c).unwrap()))
        .collect();
    found.sort();
    let out = |s: &str| (Stream::Stdout, s.to_owned());
    let mut expected = vec![
        out("main"),
        out("pre"),
        (Stream::Stderr, "pre-err".to_owned()),
        out("post"),
        out("reload"),
        out("stop"),
    ];
    expected.sort();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn an_exit_is_reported_once_its_output_is_written() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        // More than a pipe holds, so some is still in it at the exit.
        let units = sh("svc", "seq 1 20000; exit 3");
        let (manager, mut events) =
            Manager::with_events(units, config(ProcessLogs::new(dir.path())));
        manager.start("svc").await.unwrap();
        tokio::time::timeout(TIMEOUT, async {
            while !matches!(
                events.recv().await.expect("the event stream ended"),
                SupervisorEvent::ProcessExited(_)
            ) {}
        })
        .await
        .expect("svc should exit");
        let found = text(&lines(&log_path(dir.path(), "svc")));
        assert!(
            found.iter().any(|l| l == "20000"),
            "{} lines written at the exit",
            found.len()
        );
    }
}
