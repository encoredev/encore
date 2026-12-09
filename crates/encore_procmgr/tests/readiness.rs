//! Integration tests for readiness probes. Unix-only, since they rely on
//! `sh`/`sleep`.
#![cfg(unix)]

mod closed_addr;
mod temp_logs;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use closed_addr::closed_addr;
use encore_procmgr::{
    CommandSpec, ExecError, ExitReason, Manager, ManagerError, Probe, Readiness, RestartPolicy,
    Running, StartContext, SupervisorEvent, Unit, UnitExecutor, UnitName, UnitState, UnitStatus,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::mpsc::Receiver;
use tokio::task::JoinHandle;

const TIMEOUT: Duration = Duration::from_secs(5);

fn map(units: Vec<Unit>) -> BTreeMap<UnitName, Unit> {
    units.into_iter().map(|u| (u.name.clone(), u)).collect()
}

fn sleeper(name: &str) -> Unit {
    Unit::new(name, CommandSpec::new("sleep", ["30"]))
}

fn probed(mut unit: Unit, probe: Probe, timeout: Duration) -> Unit {
    unit.readiness = Some(Readiness {
        probe,
        timeout: Some(timeout),
        interval: Duration::from_millis(10),
        owned: false,
    });
    unit
}

/// Waits until a listener this process closed at `addr` takes no more
/// connections.
///
/// It lives on a moment in a process another test is spawning: the child
/// starts with a copy of every descriptor the test process has, and closes
/// them only as it executes its program. Until then the listener still
/// takes connections, and passes for something serving there.
async fn let_go(addr: SocketAddr) {
    tokio::time::timeout(TIMEOUT, async {
        while tokio::net::TcpStream::connect(addr).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a listener closed here was never let go")
}

async fn status_of(m: &Manager, unit: &str) -> UnitStatus {
    m.status()
        .await
        .unwrap()
        .units
        .into_iter()
        .find(|u| u.name.as_str() == unit)
        .unwrap()
}

/// Wait for the first event `pick` accepts, failing the test on timeout.
async fn next<T>(
    rx: &mut Receiver<SupervisorEvent>,
    mut pick: impl FnMut(SupervisorEvent) -> Option<T>,
) -> T {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let event = rx.recv().await.expect("event stream closed");
            if let Some(found) = pick(event) {
                return found;
            }
        }
    })
    .await
    .expect("timed out waiting for an event")
}

async fn wait_for_state(m: &Manager, unit: &str, target: UnitState) -> UnitStatus {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let status = status_of(m, unit).await;
            if status.state == target {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{unit} never reached {target:?}"))
}

/// Start `unit` in the background: the start of a probed unit resolves only
/// once the unit is ready, or the manager has given up on it.
fn start(m: &Manager, unit: &'static str) -> JoinHandle<Result<(), ManagerError>> {
    let m = m.clone();
    tokio::spawn(async move { m.start(unit).await })
}

/// Wait for a start to resolve, failing the test on timeout.
async fn outcome(start: JoinHandle<Result<(), ManagerError>>) -> Result<(), ManagerError> {
    tokio::time::timeout(TIMEOUT, start)
        .await
        .expect("the start never resolved")
        .unwrap()
}

#[tokio::test]
async fn a_unit_without_a_probe_is_ready_once_started() {
    let (manager, mut events, _logs) = temp_logs::with_events(map(vec![sleeper("svc")]));

    manager.start("svc").await.unwrap();
    next(&mut events, |e| match e {
        SupervisorEvent::UnitReady(r) if r.unit.as_str() == "svc" => Some(()),
        _ => None,
    })
    .await;
    assert!(status_of(&manager, "svc").await.ready);

    manager.stop("svc").await.unwrap();
    assert!(!status_of(&manager, "svc").await.ready);
}

#[tokio::test]
async fn a_tcp_probe_passes_once_the_port_accepts() {
    let closed = closed_addr();
    let unit = probed(sleeper("svc"), Probe::Tcp(closed.addr()), TIMEOUT);
    let (manager, mut events, _logs) = temp_logs::with_events(map(vec![unit]));

    let starting = start(&manager, "svc");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.state, UnitState::Starting);
    assert!(!status.ready, "nothing listens yet");
    assert!(!starting.is_finished(), "the start waits for the probe");

    let _listener = closed.listen();
    next(&mut events, |e| match e {
        SupervisorEvent::UnitReady(r) if r.unit.as_str() == "svc" => Some(()),
        _ => None,
    })
    .await;
    outcome(starting).await.unwrap();
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.state, UnitState::Active);
    assert!(status.ready);
}

#[tokio::test]
async fn an_alive_probe_passes_once_the_process_has_stayed_up() {
    let mut unit = sleeper("svc");
    unit.readiness = Some(Readiness::alive(Duration::from_millis(300)));
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let starting = start(&manager, "svc");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.state, UnitState::Starting);
    assert!(!status.ready, "it has not been up long enough");
    assert!(!starting.is_finished());

    outcome(starting).await.unwrap();
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.state, UnitState::Active);
    assert!(status.ready);
}

#[tokio::test]
async fn a_process_that_exits_before_it_has_stayed_up_fails_its_start() {
    let mut failing = Unit::new(
        "failing",
        CommandSpec::new("sh", ["-c", "sleep 0.05; exit 3"]),
    );
    failing.readiness = Some(Readiness::alive(Duration::from_secs(2)));
    let mut clean = Unit::new("clean", CommandSpec::new("sh", ["-c", "exit 0"]));
    clean.readiness = Some(Readiness::alive(Duration::from_secs(2)));
    let (manager, _logs) = temp_logs::manager(map(vec![failing, clean]));

    let err = outcome(start(&manager, "failing")).await.unwrap_err();
    assert!(
        matches!(err, ManagerError::ExitedBeforeReady { code: Some(3), .. }),
        "{err}"
    );
    assert_eq!(
        status_of(&manager, "failing").await.state,
        UnitState::Failed
    );

    // Exiting at all is a failed start, cleanly or not.
    let err = outcome(start(&manager, "clean")).await.unwrap_err();
    assert!(
        matches!(err, ManagerError::ExitedBeforeReady { code: Some(0), .. }),
        "{err}"
    );
    assert!(!status_of(&manager, "clean").await.ready);
}

#[tokio::test]
async fn a_unit_whose_own_address_is_already_served_is_not_started() {
    // Another process listens where the unit is to.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut unit = probed(sleeper("svc"), Probe::Tcp(addr), TIMEOUT);
    unit.readiness.as_mut().unwrap().owned = true;
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let err = manager.start("svc").await.unwrap_err();
    assert!(
        matches!(&err, ManagerError::AddressTaken { unit, target }
            if unit.as_str() == "svc" && *target == addr.to_string()),
        "{err}"
    );
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.state, UnitState::Failed);
    assert_eq!(status.pid, None, "it was never spawned");
    assert!(!status.ready);
}

#[tokio::test]
async fn an_owned_address_nothing_serves_yet_is_probed_as_usual() {
    let closed = closed_addr();
    let mut unit = probed(sleeper("svc"), Probe::Tcp(closed.addr()), TIMEOUT);
    unit.readiness.as_mut().unwrap().owned = true;
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let starting = start(&manager, "svc");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(status_of(&manager, "svc").await.state, UnitState::Starting);

    let _listener = closed.listen();
    outcome(starting).await.unwrap();
    assert!(status_of(&manager, "svc").await.ready);
}

/// Runs `inner`, holding a socket on the unit's address until the unit is
/// about to start, and binding the address again as it starts, as its
/// process would.
///
/// So the port is free only while the manager checks the address, not for as
/// long as the test waits to listen there: the OS hands a free port to
/// whatever asks for one, as the tests running beside this one do, and what
/// listens there then passes the probe for the unit.
#[derive(Debug)]
struct Holding {
    addr: SocketAddr,
    held: Mutex<Option<TcpListener>>,
    bound: Mutex<Option<TcpSocket>>,
    inner: Arc<dyn UnitExecutor>,
}

impl Holding {
    /// Listens where the unit bound, as its process does once it is ready.
    fn listen(&self) -> TcpListener {
        let bound = self.bound.lock().unwrap().take();
        bound.expect("the unit was started").listen(16).unwrap()
    }
}

#[async_trait::async_trait]
impl UnitExecutor for Holding {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        // Bound but not listening: nothing answers there yet.
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_reuseaddr(true).unwrap();
        socket
            .bind(self.addr)
            .expect("the port was let go for the unit");
        *self.bound.lock().unwrap() = Some(socket);
        self.inner.start(cx).await
    }

    async fn prepare(&self) {
        let held = self.held.lock().unwrap().take();
        if let Some(held) = held {
            let addr = held.local_addr().unwrap();
            drop(held);
            let_go(addr).await;
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn what_an_executor_held_of_an_owned_address_is_let_go_before_it_is_checked() {
    let held = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = held.local_addr().unwrap();
    let mut unit = probed(sleeper("svc"), Probe::Tcp(addr), TIMEOUT);
    unit.readiness.as_mut().unwrap().owned = true;
    let holding = Arc::new(Holding {
        addr,
        held: Mutex::new(Some(held)),
        bound: Mutex::default(),
        inner: unit.exec.clone(),
    });
    unit.exec = holding.clone();
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    // Its own socket is not something else serving there: it is spawned.
    let starting = start(&manager, "svc");
    // Once its start has got that far: letting go may take a moment.
    let status = tokio::time::timeout(TIMEOUT, async {
        loop {
            let status = status_of(&manager, "svc").await;
            if status.pid.is_some() || status.state == UnitState::Failed {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("its start never got as far as spawning it or failing");
    assert_eq!(status.state, UnitState::Starting);
    assert!(status.pid.is_some());

    let _listener = holding.listen();
    outcome(starting).await.unwrap();
    assert!(status_of(&manager, "svc").await.ready);
}

#[tokio::test]
async fn an_http_probe_waits_for_a_success_status() {
    // Answers 503 twice, then 200, recording the paths it was asked for.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let served = Arc::new(AtomicUsize::new(0));
    let paths = Arc::new(Mutex::new(Vec::new()));
    tokio::spawn({
        let served = served.clone();
        let paths = paths.clone();
        async move {
            loop {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 1024];
                let n = conn.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..n]).to_string();
                paths
                    .lock()
                    .unwrap()
                    .push(request.split_whitespace().nth(1).unwrap_or("").to_string());
                let status = if served.fetch_add(1, Ordering::SeqCst) < 2 {
                    "503 Service Unavailable"
                } else {
                    "200 OK"
                };
                let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                let _ = conn.write_all(response.as_bytes()).await;
            }
        }
    });

    let probe = Probe::Http {
        addr,
        path: "/healthz".into(),
    };
    let unit = probed(sleeper("svc"), probe, TIMEOUT);
    let (manager, mut events, _logs) = temp_logs::with_events(map(vec![unit]));

    manager.start("svc").await.unwrap();
    next(&mut events, |e| match e {
        SupervisorEvent::UnitReady(r) if r.unit.as_str() == "svc" => Some(()),
        _ => None,
    })
    .await;

    assert_eq!(served.load(Ordering::SeqCst), 3);
    assert_eq!(*paths.lock().unwrap(), ["/healthz"; 3]);
}

#[tokio::test]
async fn a_unit_that_is_never_ready_is_stopped_and_fails() {
    let closed = closed_addr();
    let unit = probed(
        sleeper("svc"),
        Probe::Tcp(closed.addr()),
        Duration::from_millis(200),
    );
    let (manager, mut events, _logs) = temp_logs::with_events(map(vec![unit]));

    let err = manager.start("svc").await.unwrap_err();
    assert!(
        matches!(err, ManagerError::NotReady { .. }),
        "unexpected error: {err}"
    );
    let reason = next(&mut events, |e| match e {
        SupervisorEvent::ProcessExited(exit) if exit.unit.as_str() == "svc" => Some(exit.reason),
        _ => None,
    })
    .await;
    assert_eq!(reason, ExitReason::NotReady);

    let status = wait_for_state(&manager, "svc", UnitState::Failed).await;
    assert_eq!(status.pid, None);
    assert!(!status.ready);
    assert_eq!(status.last_exit.unwrap().reason, ExitReason::NotReady);
}

#[tokio::test]
async fn failing_the_probe_counts_as_a_failure_even_after_a_clean_exit() {
    // Exits 0 on SIGTERM, so only the readiness verdict makes it a failure.
    let graceful = Unit::new(
        "svc",
        CommandSpec::new("sh", ["-c", "trap 'exit 0' TERM; sleep 30 & wait"]),
    );
    let closed = closed_addr();
    let mut unit = probed(
        graceful,
        Probe::Tcp(closed.addr()),
        Duration::from_millis(100),
    );
    unit.restart = RestartPolicy::OnFailure;
    unit.restart_delay = Duration::from_millis(10);
    unit.max_restarts = Some(1);
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    // The start waits out the restart, and fails once the manager gives up.
    let err = manager.start("svc").await.unwrap_err();
    assert!(
        matches!(err, ManagerError::NotReady { .. }),
        "unexpected error: {err}"
    );
    let status = wait_for_state(&manager, "svc", UnitState::Failed).await;
    assert_eq!(status.restarts, 2, "one restart, then giving up");
    assert_eq!(status.last_exit.unwrap().reason, ExitReason::NotReady);
}

#[tokio::test]
async fn a_stopped_unit_never_turns_ready() {
    let closed = closed_addr();
    let unit = probed(sleeper("svc"), Probe::Tcp(closed.addr()), TIMEOUT);
    let (manager, mut events, _logs) = temp_logs::with_events(map(vec![unit]));

    let starting = start(&manager, "svc");
    wait_for_state(&manager, "svc", UnitState::Starting).await;
    manager.stop("svc").await.unwrap();
    let err = outcome(starting).await.unwrap_err();
    assert!(
        matches!(err, ManagerError::Aborted { .. }),
        "unexpected error: {err}"
    );

    // A probe still running would pass now, and report the unit ready.
    let _listener = closed.listen();
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, SupervisorEvent::UnitReady(_)),
            "a stopped unit turned ready"
        );
    }
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.state, UnitState::Inactive);
    assert!(!status.ready);
}

#[tokio::test]
async fn a_unit_that_is_never_ready_gives_up_however_slowly_it_fails() {
    let closed = closed_addr();
    // Each attempt outlasts the window, which alone would never fill.
    let mut unit = probed(
        sleeper("svc"),
        Probe::Tcp(closed.addr()),
        Duration::from_millis(50),
    );
    unit.restart = RestartPolicy::Always;
    unit.restart_delay = Duration::from_millis(10);
    unit.max_restarts = Some(2);
    unit.restart_window = Some(Duration::from_millis(20));
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    manager.start("svc").await.unwrap_err();
    let status = wait_for_state(&manager, "svc", UnitState::Failed).await;
    assert_eq!(status.restarts, 3, "two restarts, then giving up");
    assert_eq!(status.last_exit.unwrap().reason, ExitReason::NotReady);
}

#[tokio::test]
async fn a_unit_that_turns_ready_before_each_crash_keeps_its_window() {
    // Ready at once, then crashing; each restart leaves the window first.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let crasher = Unit::new("svc", CommandSpec::new("sh", ["-c", "sleep 0.1; exit 7"]));
    let mut unit = probed(crasher, Probe::Tcp(listener.local_addr().unwrap()), TIMEOUT);
    unit.restart = RestartPolicy::Always;
    unit.restart_delay = Duration::from_millis(60);
    unit.max_restarts = Some(1);
    unit.restart_window = Some(Duration::from_millis(30));
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    manager.start("svc").await.unwrap();
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let status = status_of(&manager, "svc").await;
            assert_ne!(
                status.state,
                UnitState::Failed,
                "gave up on a spread-out crash"
            );
            if status.restarts >= 4 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the unit stopped restarting");
}

/// A unit that ignores SIGTERM, so stopping it takes its whole stop timeout.
fn stubborn(name: &str) -> Unit {
    let mut unit = Unit::new(
        name,
        CommandSpec::new(
            "sh",
            ["-c", "trap '' TERM; while true; do sleep 0.05; done"],
        ),
    );
    unit.stop_timeout = Duration::from_secs(1);
    unit
}

#[tokio::test]
async fn the_manager_answers_while_a_unit_that_failed_its_probe_stops() {
    let closed = closed_addr();
    let unit = probed(
        stubborn("svc"),
        Probe::Tcp(closed.addr()),
        Duration::from_millis(100),
    );
    let (manager, _logs) = temp_logs::manager(map(vec![unit]));

    let starting = start(&manager, "svc");
    wait_for_state(&manager, "svc", UnitState::Stopping).await;
    let asked = std::time::Instant::now();
    assert_eq!(status_of(&manager, "svc").await.state, UnitState::Stopping);
    assert!(
        asked.elapsed() < Duration::from_millis(500),
        "the status waited {:?} for the stop",
        asked.elapsed()
    );

    // The start fails only once the unit has stopped.
    let err = outcome(starting).await.unwrap_err();
    assert!(
        matches!(err, ManagerError::NotReady { .. }),
        "unexpected error: {err}"
    );
    let status = status_of(&manager, "svc").await;
    assert_eq!(status.state, UnitState::Failed);
    assert_eq!(status.last_exit.unwrap().reason, ExitReason::NotReady);
}

#[tokio::test]
async fn shutting_down_waits_for_a_unit_that_failed_its_probe_and_does_not_restart_it() {
    let closed = closed_addr();
    let mut unit = probed(
        stubborn("svc"),
        Probe::Tcp(closed.addr()),
        Duration::from_millis(100),
    );
    unit.restart = RestartPolicy::Always;
    unit.restart_delay = Duration::from_millis(10);
    let (manager, mut events, _logs) = temp_logs::with_events(map(vec![unit]));

    let starting = start(&manager, "svc");
    wait_for_state(&manager, "svc", UnitState::Stopping).await;
    manager.shutdown().await.unwrap();
    let err = outcome(starting).await.unwrap_err();
    assert!(
        matches!(err, ManagerError::Aborted { .. }),
        "unexpected error: {err}"
    );

    // The stop finished within the shutdown, rather than after it.
    let mut exited = false;
    while let Ok(event) = events.try_recv() {
        if let SupervisorEvent::ProcessExited(exit) = event {
            assert_eq!(exit.reason, ExitReason::NotReady);
            exited = true;
        }
    }
    assert!(exited, "shutdown returned before the unit had stopped");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(status_of(&manager, "svc").await.state, UnitState::Inactive);
}
