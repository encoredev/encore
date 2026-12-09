//! Integration tests for the generic [`UnitExecutor`] seam: a processless
//! ("resource") executor participates in the dependency graph exactly like a
//! process unit — it is activated in dependency order before its dependents, is
//! deduped when shared, fails its dependents' start when activation fails, and is
//! deactivated in reverse order on shutdown.

mod temp_logs;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use encore_procmgr::{
    CommandSpec, ExecError, Manager, ManagerError, Running, StartContext, Unit, UnitExecutor,
    UnitName, UnitState,
};

fn map(units: Vec<Unit>) -> BTreeMap<UnitName, Unit> {
    units.into_iter().map(|u| (u.name.clone(), u)).collect()
}

async fn state_of(manager: &Manager, name: &str) -> Option<UnitState> {
    manager
        .status()
        .await
        .unwrap()
        .units
        .into_iter()
        .find(|u| u.name.as_str() == name)
        .map(|u| u.state)
}

/// Append-only log of activate/deactivate events, shared across executors so a
/// test can assert ordering.
#[derive(Debug, Default)]
struct Log(Mutex<Vec<String>>);

impl Log {
    fn push(&self, s: impl Into<String>) {
        self.0.lock().unwrap().push(s.into());
    }
    fn events(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

/// A processless executor: records its activation/deactivation in a shared log
/// and counts activations (to prove dedup). When `fail` is set, activation errors.
#[derive(Debug)]
struct ResourceExec {
    name: String,
    activations: Arc<AtomicUsize>,
    log: Arc<Log>,
    fail: bool,
}

impl ResourceExec {
    fn unit(name: &str, log: &Arc<Log>) -> (Unit, Arc<AtomicUsize>) {
        Self::unit_inner(name, log, false)
    }

    fn failing_unit(name: &str, log: &Arc<Log>) -> Unit {
        Self::unit_inner(name, log, true).0
    }

    fn unit_inner(name: &str, log: &Arc<Log>, fail: bool) -> (Unit, Arc<AtomicUsize>) {
        let activations = Arc::new(AtomicUsize::new(0));
        let exec = ResourceExec {
            name: name.to_string(),
            activations: activations.clone(),
            log: log.clone(),
            fail,
        };
        (
            Unit::with_exec(UnitName::from(name), Arc::new(exec)),
            activations,
        )
    }
}

#[async_trait]
impl UnitExecutor for ResourceExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        if self.fail {
            return Err(ExecError::new(format!("{} cannot activate", self.name)));
        }
        self.activations.fetch_add(1, Ordering::SeqCst);
        self.log.push(format!("activate {}", self.name));
        let name = self.name.clone();
        let log = self.log.clone();
        Ok(Running::resource_with(cx.incarnation, move || async move {
            log.push(format!("deactivate {name}"));
        }))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Make `unit` require `dep`.
fn require(mut unit: Unit, dep: &str) -> Unit {
    unit.dependencies.requires.insert(UnitName::from(dep));
    unit
}

#[tokio::test]
async fn resource_activates_before_dependent_and_deactivates_in_reverse() {
    let log = Arc::new(Log::default());
    let (db, _) = ResourceExec::unit("db", &log);
    let (api, _) = ResourceExec::unit("api", &log);
    let api = require(api, "db");

    let (manager, _logs) = temp_logs::manager(map(vec![db, api]));
    manager.start("api").await.unwrap();

    // Starting `api` pulled in `db` first, in dependency order.
    assert_eq!(log.events(), vec!["activate db", "activate api"]);
    assert_eq!(state_of(&manager, "db").await, Some(UnitState::Active));
    assert_eq!(state_of(&manager, "api").await, Some(UnitState::Active));

    manager.shutdown().await.unwrap();

    // Teardown is reverse-dependency order: dependents before their deps.
    assert_eq!(
        log.events(),
        vec![
            "activate db",
            "activate api",
            "deactivate api",
            "deactivate db",
        ]
    );
    assert_eq!(state_of(&manager, "api").await, Some(UnitState::Inactive));
    assert_eq!(state_of(&manager, "db").await, Some(UnitState::Inactive));
}

#[tokio::test]
async fn shared_resource_is_activated_once() {
    let log = Arc::new(Log::default());
    let (db, db_activations) = ResourceExec::unit("db", &log);
    let (svc_a, _) = ResourceExec::unit("svc-a", &log);
    let (svc_b, _) = ResourceExec::unit("svc-b", &log);

    let (manager, _logs) =
        temp_logs::manager(map(vec![db, require(svc_a, "db"), require(svc_b, "db")]));

    manager.start("svc-a").await.unwrap();
    manager.start("svc-b").await.unwrap();

    // The shared dependency is brought up exactly once: the second start sees it
    // already up and skips re-activation.
    assert_eq!(db_activations.load(Ordering::SeqCst), 1);
    assert_eq!(state_of(&manager, "svc-a").await, Some(UnitState::Active));
    assert_eq!(state_of(&manager, "svc-b").await, Some(UnitState::Active));
}

#[tokio::test]
async fn failing_resource_fails_the_dependent_start() {
    let log = Arc::new(Log::default());
    let db = ResourceExec::failing_unit("db", &log);
    let (api, _) = ResourceExec::unit("api", &log);

    let (manager, _logs) = temp_logs::manager(map(vec![db, require(api, "db")]));

    let err = manager
        .start("api")
        .await
        .expect_err("activation should fail");
    match err {
        ManagerError::DependencyFailed {
            unit, dependency, ..
        } => {
            assert_eq!(unit.as_str(), "api");
            assert_eq!(dependency.as_str(), "db");
        }
        other => panic!("expected DependencyFailed, got {other:?}"),
    }

    // The dependency failed; the dependent never started.
    assert_eq!(state_of(&manager, "db").await, Some(UnitState::Failed));
    assert_eq!(state_of(&manager, "api").await, Some(UnitState::Inactive));
}

#[tokio::test]
async fn process_unit_can_require_a_resource() {
    let log = Arc::new(Log::default());
    let (db, db_activations) = ResourceExec::unit("db", &log);
    // A real (process) unit that depends on the resource.
    let api = require(Unit::new("api", CommandSpec::new("sleep", ["30"])), "db");

    let (manager, _logs) = temp_logs::manager(map(vec![db, api]));
    manager.start("api").await.unwrap();

    // The resource was activated (before the process could start), and the
    // process is running.
    assert_eq!(db_activations.load(Ordering::SeqCst), 1);
    assert_eq!(log.events(), vec!["activate db"]);
    assert_eq!(state_of(&manager, "db").await, Some(UnitState::Active));
    assert_eq!(state_of(&manager, "api").await, Some(UnitState::Active));

    manager.shutdown().await.unwrap();
    assert_eq!(state_of(&manager, "api").await, Some(UnitState::Inactive));
    assert_eq!(state_of(&manager, "db").await, Some(UnitState::Inactive));
}
