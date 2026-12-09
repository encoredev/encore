use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::time::Duration;

use encore_os::process::{interrupt, new_process_group};

const ROLE: &str = "ENCORE_OS_INTERRUPT_TEST_ROLE";

/// Waits for a shutdown signal as a server does, saying when it is ready
/// and when the signal came.
#[test]
fn interrupt_child() {
    if std::env::var_os(ROLE).is_none() {
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let shutdown = encore_os::signal::listen_shutdown_signal().unwrap();
        println!("ready");
        tokio::time::timeout(Duration::from_secs(20), shutdown)
            .await
            .expect("no interrupt came");
        println!("interrupted");
    });
}

fn child_command() -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "interrupt_child", "--nocapture"])
        .env(ROLE, "child")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    command
}

/// Starts `command`, interrupts it once it is ready, and checks that it
/// handled the interrupt and exited.
fn interrupts(mut command: Command) {
    let mut child = command.spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while line.trim() != "ready" {
        line.clear();
        assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "exited unready");
    }
    interrupt(&mut child).unwrap();
    // The child gives up after 20 s, so this ends.
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let status = child.wait().unwrap();
    assert!(status.success(), "{status}: {rest}");
    assert!(rest.lines().any(|l| l == "interrupted"), "{rest}");
    // Exited: interrupting it again does nothing.
    interrupt(&mut child).unwrap();
}

#[test]
fn interrupts_a_child_in_its_own_group() {
    let mut command = child_command();
    new_process_group(&mut command);
    interrupts(command);
}

/// Without a group of its own, Unix interrupts the child alone, never the
/// caller's group.
#[cfg(unix)]
#[test]
fn interrupts_a_child_in_the_callers_group() {
    interrupts(child_command());
}
