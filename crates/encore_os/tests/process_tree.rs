//! Exercise real descendants without depending on a shell or language runtime.
use encore_os::process::{SupervisedChild, spawn_supervised};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

fn fixture_command(role: &str, root: &Path) -> Command {
    let mut cmd = Command::from(fixture_std_command(role, root));
    cmd.kill_on_drop(true);
    cmd
}

fn fixture_std_command(role: &str, root: &Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "process_fixture", "--ignored", "--nocapture"])
        .env("ENCORE_PROCESS_FIXTURE_ROLE", role)
        .env("ENCORE_PROCESS_FIXTURE_ROOT", root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    cmd
}

async fn ready(root: &Path) -> u16 {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Ok(port) = std::fs::read_to_string(root.join("port"))
                && let Ok(port) = port.parse()
            {
                return port;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("descendant did not start")
}

async fn port_closed(port: u16) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            // The descendant owns a listener, so rebinding proves the resource
            // was released, rather than just observing the wrapper's exit.
            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("descendant kept its listening port");
}

async fn wait(child: &mut SupervisedChild) {
    tokio::time::timeout(Duration::from_secs(15), child.wait())
        .await
        .expect("process tree did not stop")
        .unwrap();
}

#[tokio::test]
async fn kill_stops_descendants_and_spares_other_trees() {
    let a_dir = tempfile::tempdir().unwrap();
    let b_dir = tempfile::tempdir().unwrap();
    let mut a = spawn_supervised(fixture_command("wrapper", a_dir.path())).unwrap();
    let mut b = spawn_supervised(fixture_command("wrapper", b_dir.path())).unwrap();
    let a_port = ready(a_dir.path()).await;
    let b_port = ready(b_dir.path()).await;
    a.kill_tree().unwrap();
    wait(&mut a).await;
    port_closed(a_port).await;
    assert!(std::net::TcpListener::bind(("127.0.0.1", b_port)).is_err());
    b.kill_tree().unwrap();
    wait(&mut b).await;
    port_closed(b_port).await;
}

#[cfg(windows)]
#[tokio::test]
async fn stopped_service_can_restart_on_the_same_port() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = spawn_supervised(fixture_command("wrapper", dir.path())).unwrap();
    let port = ready(dir.path()).await;
    set_ctrl_break_helper();
    child.terminate_tree().await.unwrap();
    wait(&mut child).await;
    std::fs::remove_file(dir.path().join("port")).unwrap();
    let mut command = fixture_command("wrapper", dir.path());
    command.env("ENCORE_PROCESS_FIXTURE_PORT", port.to_string());
    let mut replacement = spawn_supervised(command).unwrap();
    assert_eq!(ready(dir.path()).await, port);
    replacement.kill_tree().unwrap();
    wait(&mut replacement).await;
    port_closed(port).await;
}

/// Has this test process send Ctrl-Break through its own `ctrl-break` fixture,
/// as the daemon does through `encore ctrl-break`.
#[cfg(windows)]
fn set_ctrl_break_helper() {
    let _ = encore_os::process::set_ctrl_break_helper(|group, consoles| {
        let consoles: Vec<_> = consoles.iter().map(u32::to_string).collect();
        let mut helper = fixture_std_command("ctrl-break", Path::new(""));
        helper
            .env("ENCORE_PROCESS_FIXTURE_GROUP", group.to_string())
            .env("ENCORE_PROCESS_FIXTURE_CONSOLES", consoles.join(","));
        helper
    });
}

/// Waits for the file `name` in `root`.
async fn created(root: &Path, name: &str) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while !root.join(name).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{name} was not created"));
}

/// Starts the fixture `role`, which stops gracefully when asked as it
/// expects, asks it to stop as procmgr does, and checks that it did, of its
/// own accord, and so did each process it started (in a directory of `root`).
async fn stops_gracefully(root: &Path, role: &str) {
    let mut child = spawn_supervised(fixture_command(role, root)).unwrap();
    created(root, "ready").await;
    child.terminate_tree().await.unwrap();
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait_tree())
        .await
        .expect("the tree did not stop when asked")
        .unwrap();
    assert!(status.success(), "the child exited with {status}");
    assert!(
        root.join("stopped").exists(),
        "the child did not stop on its own"
    );
    for dir in std::fs::read_dir(root).unwrap() {
        let dir = dir.unwrap().path();
        if dir.join("ready").exists() {
            assert!(
                dir.join("stopped").exists(),
                "{} did not stop on its own",
                dir.display()
            );
        }
    }
}

/// A child that shares this process's console (as when the daemon runs in a
/// terminal) is asked to stop, and does, rather than being killed: with
/// SIGTERM on Unix, through its stop event on Windows, which
/// `listen_shutdown_signal` listens for.
#[tokio::test]
async fn terminate_lets_a_child_stop_gracefully() {
    #[cfg(windows)]
    set_ctrl_break_helper();
    let dir = tempfile::tempdir().unwrap();
    stops_gracefully(dir.path(), "graceful").await;
}

/// A child that listens for Ctrl-Break and not its stop event is sent
/// Ctrl-Break.
#[cfg(windows)]
#[tokio::test]
async fn terminate_sends_ctrl_break_to_a_child_not_listening_for_its_stop_event() {
    set_ctrl_break_helper();
    let dir = tempfile::tempdir().unwrap();
    stops_gracefully(dir.path(), "ctrl-break-only").await;
}

/// A child that listens for its stop event is asked through it, and is not
/// sent Ctrl-Break too, which would end it at once: it has no handler for it.
#[cfg(windows)]
#[tokio::test]
async fn terminate_asks_a_child_listening_for_its_stop_event_through_it_alone() {
    set_ctrl_break_helper();
    let dir = tempfile::tempdir().unwrap();
    stops_gracefully(dir.path(), "stop-event-only").await;
}

/// The stop event stays set once the request is made, but a host that
/// listens again once its shutdown has begun, for a second signal (as the Rust
/// gateway does to stop draining), is not woken by the first request.
#[cfg(windows)]
#[tokio::test]
async fn a_stop_request_is_not_taken_as_a_second_one() {
    set_ctrl_break_helper();
    let dir = tempfile::tempdir().unwrap();
    stops_gracefully(dir.path(), "second-listen").await;
}

/// A tree asked through its stop event: a process in it that doesn't listen
/// is sent Ctrl-Break once those that took the event are gone, and never
/// before, which would end them.
///
/// - `supervisor`: a child that doesn't listen, and waits for Ctrl-Break,
///   whose worker listens and doesn't take Ctrl-Break (as Bun).
/// - `listener-leaving-a-child`: a child that listens and doesn't take
///   Ctrl-Break, which exits leaving a child that takes only Ctrl-Break: it
///   is sent the group's Ctrl-Break, which outlives its leader.
#[cfg(windows)]
#[tokio::test]
async fn a_tree_asked_through_its_stop_event_breaks_the_rest_once_it_is_gone() {
    set_ctrl_break_helper();
    for role in ["supervisor", "listener-leaving-a-child"] {
        let dir = tempfile::tempdir().unwrap();
        stops_gracefully(dir.path(), role).await;
    }
}

/// A child of a process with no console has one of its own, which Windows
/// sends Ctrl-Break on through the helper.
#[cfg(windows)]
#[tokio::test]
async fn terminate_lets_a_child_of_a_process_without_a_console_stop_gracefully() {
    for role in [
        "ctrl-break-only",
        "stop-event-only",
        "supervisor",
        "listener-leaving-a-child",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut owner = fixture_std_command("detached-owner", dir.path());
        owner
            .env("ENCORE_PROCESS_FIXTURE_CHILD", role)
            .stderr(std::fs::File::create(dir.path().join("owner.err")).unwrap());
        use std::os::windows::process::CommandExt;
        owner.creation_flags(windows_sys::Win32::System::Threading::DETACHED_PROCESS);
        let mut owner = owner.spawn().unwrap();
        let status = tokio::task::spawn_blocking(move || owner.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(
            status.success(),
            "the owner of {role} exited with {status}:\n{}",
            std::fs::read_to_string(dir.path().join("owner.err")).unwrap_or_default()
        );
        assert!(dir.path().join("stopped").exists(), "{role}");
    }
}

/// Without a stop event in its environment, a process has none to listen
/// for.
#[test]
fn no_stop_request_is_listened_for_without_a_stop_event() {
    if std::env::var_os(encore_os::signal::STOP_EVENT_ENV).is_some() {
        return;
    }
    assert!(!encore_os::signal::wait_stop_request().unwrap());
}

/// A wrapper that Ctrl-Break ends at once, as it does `uv run`, while what
/// it started handles it and takes 2 s to finish: the tree is let finish, and
/// not killed once the wrapper is gone.
#[cfg(windows)]
#[tokio::test]
async fn a_stopped_tree_finishes_after_its_wrapper_exits() {
    set_ctrl_break_helper();
    let dir = tempfile::tempdir().unwrap();
    let mut child = spawn_supervised(fixture_command("abrupt-wrapper", dir.path())).unwrap();
    created(dir.path(), "ready").await;
    child.terminate_tree().await.unwrap();
    let status = tokio::time::timeout(Duration::from_secs(15), child.wait_tree())
        .await
        .expect("the tree did not stop when asked")
        .unwrap();
    // The wrapper's: ended by Ctrl-Break (STATUS_CONTROL_C_EXIT).
    assert_eq!(status.code().map(|c| c as u32), Some(0xC000_013A));
    assert!(
        dir.path().join("stopped").exists(),
        "what the wrapper started was killed before it finished"
    );
}

#[tokio::test]
async fn dropping_supervision_stops_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let child = spawn_supervised(fixture_command("wrapper", dir.path())).unwrap();
    let port = ready(dir.path()).await;
    drop(child);
    port_closed(port).await;
}

#[cfg(windows)]
#[tokio::test]
async fn wrapper_exit_cleans_up_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = spawn_supervised(fixture_command("exiting-wrapper", dir.path())).unwrap();
    let port = ready(dir.path()).await;
    wait(&mut child).await;
    port_closed(port).await;
}

#[cfg(windows)]
#[tokio::test]
async fn supervisor_death_closes_its_job() {
    let dir = tempfile::tempdir().unwrap();
    // Kill the job owner without running Rust destructors, as in a daemon
    // crash. The OS must close its job handle and terminate its descendants.
    let mut owner = fixture_command("owner", dir.path()).spawn().unwrap();
    let port = ready(dir.path()).await;
    owner.kill().await.unwrap();
    port_closed(port).await;
}

/// Where an owner fixture records its process groups.
#[cfg(unix)]
fn records(root: &Path) -> std::path::PathBuf {
    root.join("records")
}

#[cfg(unix)]
async fn records_removed(root: &Path) {
    tokio::time::timeout(Duration::from_secs(15), async {
        while std::fs::read_dir(records(root)).unwrap().next().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the records were not removed");
}

#[cfg(unix)]
#[tokio::test]
async fn supervisor_death_stops_descendants_through_its_guard() {
    let dir = tempfile::tempdir().unwrap();
    // Kill the supervisor without running Rust destructors, as the OOM killer
    // kills a daemon. Its guard must stop the wrapper and what it started.
    let mut owner = fixture_command("guarded-owner", dir.path())
        .spawn()
        .unwrap();
    let port = ready(dir.path()).await;
    owner.kill().await.unwrap();
    port_closed(port).await;
    records_removed(dir.path()).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_sweep_stops_only_what_dead_supervisors_recorded() {
    use encore_os::process::guard;

    let dir = tempfile::tempdir().unwrap();
    // A supervisor whose guard is gone as well.
    let mut owner = fixture_command("unguarded-owner", dir.path())
        .spawn()
        .unwrap();
    let port = ready(dir.path()).await;
    let sweep = |root: std::path::PathBuf| tokio::task::spawn_blocking(move || guard::sweep(&root));

    assert_eq!(sweep(records(dir.path())).await.unwrap(), 0);
    assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_err());

    owner.kill().await.unwrap();
    assert_eq!(sweep(records(dir.path())).await.unwrap(), 1);
    port_closed(port).await;
    records_removed(dir.path()).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_sweep_spares_a_process_that_took_a_recorded_pid() {
    use std::os::unix::process::CommandExt;

    let dir = tempfile::tempdir().unwrap();
    let mut other = std::process::Command::new("sleep");
    other.arg("30").process_group(0);
    let mut other = other.spawn().unwrap();
    // A dead supervisor's record of a group led by a process with the pid
    // the other has now, which started at another time.
    let dead = records(dir.path()).join("999999999.1");
    std::fs::create_dir_all(&dead).unwrap();
    std::fs::write(dead.join(other.id().to_string()), "1").unwrap();

    assert_eq!(encore_os::process::guard::sweep(&records(dir.path())), 0);
    assert!(other.try_wait().unwrap().is_none());
    assert!(!dead.exists());
    other.kill().unwrap();
    other.wait().unwrap();
}

#[tokio::test]
#[ignore = "subprocess fixture; invoked by process-tree tests"]
async fn process_fixture() {
    let Ok(role) = std::env::var("ENCORE_PROCESS_FIXTURE_ROLE") else {
        return;
    };
    let root = std::path::PathBuf::from(std::env::var_os("ENCORE_PROCESS_FIXTURE_ROOT").unwrap());
    match role.as_str() {
        "leaf" => {
            let port = std::env::var("ENCORE_PROCESS_FIXTURE_PORT")
                .ok()
                .map(|value| value.parse::<u16>().unwrap())
                .unwrap_or(0);
            let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
            std::fs::write(
                root.join("port"),
                listener.local_addr().unwrap().port().to_string(),
            )
            .unwrap();
            // Bound the fixture's lifetime even if a test assertion fails.
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(listener);
        }
        "wrapper" | "exiting-wrapper" => {
            let mut command = fixture_command("leaf", &root);
            command.kill_on_drop(false);
            let mut leaf = command.spawn().unwrap();
            ready(&root).await;
            if role == "wrapper" {
                leaf.wait().await.unwrap();
            }
        }
        "owner" => {
            let mut child = spawn_supervised(fixture_command("wrapper", &root)).unwrap();
            child.wait().await.unwrap();
        }
        // Stops when asked, as a service does, saying it did.
        "graceful" => {
            let shutdown = encore_os::signal::listen_shutdown_signal().unwrap();
            std::fs::write(root.join("ready"), "").unwrap();
            tokio::time::timeout(Duration::from_secs(60), shutdown)
                .await
                .expect("not asked to stop");
            std::fs::write(root.join("stopped"), "").unwrap();
        }
        // As `uv run`: no handler for Ctrl-Break, which ends it at once.
        #[cfg(windows)]
        "abrupt-wrapper" => {
            let mut command = fixture_command("slow-to-stop", &root);
            command.kill_on_drop(false);
            let mut child = command.spawn().unwrap();
            child.wait().await.unwrap();
        }
        // Takes 2 s to finish once sent Ctrl-Break.
        #[cfg(windows)]
        "slow-to-stop" => {
            let mut ctrl_break = tokio::signal::windows::ctrl_break().unwrap();
            std::fs::write(root.join("ready"), "").unwrap();
            tokio::time::timeout(Duration::from_secs(60), ctrl_break.recv())
                .await
                .expect("not asked to stop");
            tokio::time::sleep(Duration::from_secs(2)).await;
            std::fs::write(root.join("stopped"), "").unwrap();
        }
        // As a service that takes only Ctrl-Break as its stop (Python, Go).
        #[cfg(windows)]
        "ctrl-break-only" => {
            let mut ctrl_break = tokio::signal::windows::ctrl_break().unwrap();
            std::fs::write(root.join("ready"), "").unwrap();
            tokio::time::timeout(Duration::from_secs(60), ctrl_break.recv())
                .await
                .expect("not asked to stop");
            std::fs::write(root.join("stopped"), "").unwrap();
        }
        // As a service that takes only its stop event: Ctrl-Break ends it.
        #[cfg(windows)]
        "stop-event-only" => {
            let requested = encore_os::signal::listen_stop_request()
                .unwrap()
                .expect("started with a stop event");
            std::fs::write(root.join("ready"), "").unwrap();
            tokio::time::timeout(Duration::from_secs(60), requested)
                .await
                .expect("not asked to stop");
            std::fs::write(root.join("stopped"), "").unwrap();
        }
        // Listens again once asked, as a host watching for a second signal,
        // and stops only if the first request doesn't satisfy it.
        #[cfg(windows)]
        "second-listen" => {
            let shutdown = encore_os::signal::listen_shutdown_signal().unwrap();
            std::fs::write(root.join("ready"), "").unwrap();
            tokio::time::timeout(Duration::from_secs(60), shutdown)
                .await
                .expect("not asked to stop");
            let second = encore_os::signal::listen_shutdown_signal().unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(500), second)
                    .await
                    .is_err(),
                "the first stop request was taken as a second one"
            );
            assert!(encore_os::signal::listen_stop_request().unwrap().is_none());
            assert!(!encore_os::signal::wait_stop_request().unwrap());
            std::fs::write(root.join("stopped"), "").unwrap();
        }
        // Waits for Ctrl-Break, and has a worker that listens for the stop
        // event and is ended by Ctrl-Break: a supervisor of workers.
        #[cfg(windows)]
        "supervisor" => {
            let worker = root.join("worker");
            std::fs::create_dir(&worker).unwrap();
            let mut command = fixture_command("stop-event-only", &worker);
            command.kill_on_drop(false);
            let mut worker_process = command.spawn().unwrap();
            created(&worker, "ready").await;
            let mut ctrl_break = tokio::signal::windows::ctrl_break().unwrap();
            std::fs::write(root.join("ready"), "").unwrap();
            tokio::time::timeout(Duration::from_secs(60), ctrl_break.recv())
                .await
                .expect("not asked to stop");
            let status = worker_process.wait().await.unwrap();
            assert!(status.success(), "the worker exited with {status}");
            std::fs::write(root.join("stopped"), "").unwrap();
        }
        // Listens for the stop event, and is ended by Ctrl-Break; leaves,
        // still running, a child that takes Ctrl-Break only.
        #[cfg(windows)]
        "listener-leaving-a-child" => {
            let child = root.join("child");
            std::fs::create_dir(&child).unwrap();
            let mut command = fixture_command("ctrl-break-only", &child);
            command.kill_on_drop(false);
            let _child = command.spawn().unwrap();
            created(&child, "ready").await;
            let requested = encore_os::signal::listen_stop_request()
                .unwrap()
                .expect("started with a stop event");
            std::fs::write(root.join("ready"), "").unwrap();
            tokio::time::timeout(Duration::from_secs(60), requested)
                .await
                .expect("not asked to stop");
            // Long enough for a Ctrl-Break sent with the event to end it.
            tokio::time::sleep(Duration::from_millis(500)).await;
            std::fs::write(root.join("stopped"), "").unwrap();
        }
        // Exercise the helper path for a parent launched without a console.
        #[cfg(windows)]
        "detached-owner" => {
            set_ctrl_break_helper();
            let child = std::env::var("ENCORE_PROCESS_FIXTURE_CHILD").unwrap();
            stops_gracefully(&root, &child).await;
        }
        #[cfg(windows)]
        "ctrl-break" => {
            let group = std::env::var("ENCORE_PROCESS_FIXTURE_GROUP").unwrap();
            let consoles: Vec<u32> = std::env::var("ENCORE_PROCESS_FIXTURE_CONSOLES")
                .unwrap()
                .split(',')
                .map(|pid| pid.parse().unwrap())
                .collect();
            encore_os::process::send_ctrl_break(group.parse().unwrap(), &consoles).unwrap();
        }
        #[cfg(unix)]
        "guarded-owner" | "unguarded-owner" => {
            encore_os::process::guard::install(&records(&root), |dir| {
                if role == "guarded-owner" {
                    let mut guard = fixture_std_command("guard", &root);
                    guard.env("ENCORE_PROCESS_FIXTURE_GUARD", dir);
                    guard
                } else {
                    std::process::Command::new("true")
                }
            })
            .unwrap();
            let mut child = spawn_supervised(fixture_command("wrapper", &root)).unwrap();
            child.wait().await.unwrap();
        }
        #[cfg(unix)]
        "guard" => {
            let dir = std::env::var_os("ENCORE_PROCESS_FIXTURE_GUARD").unwrap();
            encore_os::process::guard::watch(Path::new(&dir)).unwrap();
        }
        _ => panic!("unknown fixture role"),
    }
}
