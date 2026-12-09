//! Integration tests for [`Unit::base_env`]: the environment a process starts
//! from, replacing the manager's own.
//!
//! The distinction that matters is *replace*, not *extend*. A manager can be a
//! long-lived daemon whose environment belongs to whatever shell started it; a
//! caller that supplies a base env is saying that environment should not apply,
//! so anything left over from it is a leak. These tests observe a real spawned
//! process's environment rather than the `Command` we build, since that is the
//! only place the difference is actually visible.
//!
mod support;
mod temp_logs;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use encore_procmgr::{CommandSpec, Unit};

/// What one probe process saw.
struct Seen {
    path: String,
    home: String,
    marker: String,
}

/// Runs `unit` to completion and returns what its process saw.
async fn probe_env(unit: Unit, path: &std::path::Path) -> Seen {
    let name = unit.name.clone();
    let (manager, _logs) = temp_logs::manager([(name.clone(), unit)].into_iter().collect());
    manager.start(name.clone()).await.unwrap();

    // The command is a one-shot; wait for the file rather than the unit state.
    for _ in 0..200 {
        if let Ok(contents) = std::fs::read_to_string(path) {
            let lines: Vec<&str> = contents.lines().collect();
            if lines.len() >= 3 {
                manager.shutdown().await.unwrap();
                return Seen {
                    path: lines[0].to_string(),
                    home: lines[1].to_string(),
                    marker: lines[2].to_string(),
                };
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("probe never wrote {}", path.display());
}

/// Run the test executable directly, even when the child's PATH is empty.
fn probe_unit(name: &str, path: &std::path::Path) -> Unit {
    Unit::new(name, support::fixture("env", path))
}

fn tmp_path(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("procmgr_env_{}_{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("probe")
}

#[tokio::test]
async fn without_a_base_env_the_managers_own_environment_is_inherited() {
    let inherited_home =
        std::env::var(support::HOME_VAR).expect("this test needs a home directory variable");
    let path = tmp_path("inherit");

    let seen = probe_env(probe_unit("inherit", &path), &path).await;
    assert_eq!(seen.home, inherited_home, "HOME should have been inherited");
    assert_eq!(seen.marker, "UNSET", "nothing supplies the marker here");
}

#[tokio::test]
async fn a_base_env_replaces_the_managers_environment_rather_than_extending_it() {
    std::env::var(support::HOME_VAR).expect("this test needs a home directory variable");
    let path = tmp_path("replace");

    let mut unit = probe_unit("replace", &path);
    // Deliberately holds neither the home variable nor PATH: were the manager's environment
    // merely layered underneath, the inherited ones would survive.
    unit.base_env = Some(Arc::new(BTreeMap::from([(
        "ENCORE_TEST_MARKER".to_string(),
        "from-base".to_string(),
    )])));

    let seen = probe_env(unit, &path).await;
    assert_eq!(
        seen.home, "UNSET",
        "the manager's HOME leaked through the base env"
    );
    assert_eq!(seen.marker, "from-base");
    assert_eq!(seen.path, "UNSET", "the manager's PATH leaked through");
}

#[tokio::test]
async fn unit_and_command_env_layer_over_the_base() {
    let path = tmp_path("layer");
    let mut unit = probe_unit("layer", &path);
    unit.base_env = Some(Arc::new(BTreeMap::from([
        ("ENCORE_TEST_MARKER".to_string(), "from-base".to_string()),
        ("PATH".to_string(), "/usr/bin:/bin".to_string()),
    ])));
    unit.env
        .insert("ENCORE_TEST_MARKER".to_string(), "from-unit".to_string());

    let seen = probe_env(unit, &path).await;
    assert_eq!(seen.path, "/usr/bin:/bin", "the base supplies PATH");
    assert_eq!(
        seen.marker, "from-unit",
        "the unit's env wins over the base"
    );
}

#[tokio::test]
async fn a_bare_program_name_resolves_against_the_base_envs_path() {
    let dir = tempfile::tempdir().unwrap();
    let out_path = dir.path().join("ran");
    let tool_name = format!("encore-baseenv-tool{}", std::env::consts::EXE_SUFFIX);
    std::fs::copy(
        std::env::current_exe().unwrap(),
        dir.path().join(&tool_name),
    )
    .unwrap();

    // Reachable only through the base environment's PATH.
    let mut command = support::fixture("env", &out_path);
    command.program = tool_name;
    let mut unit = Unit::new("resolve", command);
    unit.base_env = Some(Arc::new(BTreeMap::from([(
        "PATH".to_string(),
        dir.path().to_str().unwrap().to_string(),
    )])));

    let seen = probe_env(unit, &out_path).await;
    assert_eq!(seen.path, dir.path().to_str().unwrap());
}

#[test]
fn a_changed_base_env_makes_units_unequal() {
    // The manager restarts a unit whose config changed, and that comparison is
    // `Unit`'s `PartialEq`. An environment change has to count, or a reload
    // would leave the process running with the old one.
    let mut a = Unit::new("svc", CommandSpec::new("unused", Vec::<String>::new()));
    a.base_env = Some(Arc::new(BTreeMap::from([("K".into(), "1".into())])));
    let mut b = a.clone();
    b.base_env = Some(Arc::new(BTreeMap::from([("K".into(), "2".into())])));

    assert_ne!(a, b);
}
