//! Verify manager cleanup using a wrapper with a listening descendant.
mod support;
mod temp_logs;

use std::collections::BTreeMap;
use std::time::Duration;

use encore_procmgr::{Manager, Unit, UnitName};

fn alive(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_err()
}

fn wrapper_unit(name: &str, portfile: &std::path::Path) -> Unit {
    Unit::new(name, support::fixture("wrapper", portfile))
}

/// Starts `unit` and returns the grandchild's listening port once it has been recorded.
async fn start_and_read_grandchild(
    manager: &Manager,
    name: &str,
    portfile: &std::path::Path,
) -> u16 {
    manager.start(UnitName::from(name)).await.unwrap();
    for _ in 0..200 {
        if let Ok(text) = std::fs::read_to_string(portfile)
            && let Ok(port) = text.trim().parse::<u16>()
        {
            return port;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the unit never recorded a grandchild port");
}

async fn wait_until_gone(port: u16) -> bool {
    for _ in 0..200 {
        if !alive(port) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

#[tokio::test]
async fn stopping_a_unit_stops_what_its_command_started() {
    let dir = tempfile::tempdir().unwrap();
    let portfile = dir.path().join("grandchild.port");
    let unit = wrapper_unit("wrapped", &portfile);
    let (manager, _logs) = temp_logs::manager([(unit.name.clone(), unit)].into_iter().collect());

    let grandchild = start_and_read_grandchild(&manager, "wrapped", &portfile).await;
    assert!(alive(grandchild), "the grandchild should be running");

    manager.stop(UnitName::from("wrapped")).await.unwrap();

    assert!(
        wait_until_gone(grandchild).await,
        "the grandchild survived the stop: signalling only the process we \
         spawned orphans whatever it started"
    );
}

#[tokio::test]
async fn a_manager_shutdown_stops_what_its_commands_started() {
    // The path a run's teardown takes, as distinct from stopping one unit.
    let dir = tempfile::tempdir().unwrap();
    let portfile = dir.path().join("grandchild.port");
    let unit = wrapper_unit("wrapped", &portfile);
    let (manager, _logs) = temp_logs::manager([(unit.name.clone(), unit)].into_iter().collect());

    let grandchild = start_and_read_grandchild(&manager, "wrapped", &portfile).await;
    manager.shutdown().await.unwrap();

    assert!(
        wait_until_gone(grandchild).await,
        "the grandchild survived the manager's shutdown"
    );
}

#[tokio::test]
async fn each_unit_gets_its_own_group_so_a_stop_spares_the_others() {
    // Groups isolate as well as collect: stopping one unit must not take down
    // another's processes, nor anything of the manager's.
    let dir = tempfile::tempdir().unwrap();
    let (a_portfile, b_portfile) = (dir.path().join("a.port"), dir.path().join("b.port"));
    let a = wrapper_unit("a", &a_portfile);
    let b = wrapper_unit("b", &b_portfile);
    let units: BTreeMap<UnitName, Unit> = [(a.name.clone(), a), (b.name.clone(), b)]
        .into_iter()
        .collect();
    let (manager, _logs) = temp_logs::manager(units);

    let a_grandchild = start_and_read_grandchild(&manager, "a", &a_portfile).await;
    let b_grandchild = start_and_read_grandchild(&manager, "b", &b_portfile).await;

    manager.stop(UnitName::from("a")).await.unwrap();
    assert!(
        wait_until_gone(a_grandchild).await,
        "a's tree should be gone"
    );
    assert!(
        alive(b_grandchild),
        "stopping a must not touch b's processes"
    );

    manager.shutdown().await.unwrap();
    assert!(wait_until_gone(b_grandchild).await);
}
