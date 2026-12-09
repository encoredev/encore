//! Managers writing their process log files to a temporary directory.
#![allow(dead_code)]

use std::collections::BTreeMap;

use encore_procmgr::{Manager, ProcessLogs, SupervisorConfig, SupervisorEvent, Unit, UnitName};
use tempfile::TempDir;
use tokio::sync::mpsc::Receiver;

/// A manager of `units`. Its process log files live as long as the directory.
pub fn manager(units: BTreeMap<UnitName, Unit>) -> (Manager, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let manager = Manager::new(units, ProcessLogs::new(dir.path()));
    (manager, dir)
}

/// [`manager`], with its event stream.
pub fn with_events(
    units: BTreeMap<UnitName, Unit>,
) -> (Manager, Receiver<SupervisorEvent>, TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = SupervisorConfig::new(ProcessLogs::new(dir.path()));
    let (manager, events) = Manager::with_events(units, config);
    (manager, events, dir)
}
