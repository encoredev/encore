//! A forked child prints through the writer it inherits.

#![cfg(unix)]

use std::io::Read;
use std::time::Duration;

use encore_telemetry::console::{ConsoleWriter, Encoder, Record};

#[test]
fn a_forked_child_prints_its_queued_lines() {
    let mut file = tempfile::tempfile().unwrap();
    let writer = ConsoleWriter::new(Encoder::Json).with_output(file.try_clone().unwrap());
    let record = |body: &str| Record {
        body: Some(body.into()),
        ..Default::default()
    };
    writer.emit(record("parent"));
    assert!(writer.flush(Duration::from_secs(5)));

    // SAFETY: the child only emits, flushes and exits.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
    if pid == 0 {
        writer.emit(record("child"));
        let flushed = writer.flush(Duration::from_secs(5));
        // SAFETY: exits without running the parent's destructors or atexit
        // handlers.
        unsafe { libc::_exit(if flushed { 0 } else { 1 }) };
    }
    let mut status = 0;
    // SAFETY: `pid` is this process's child.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    assert!(libc::WIFEXITED(status), "child status {status}");
    assert_eq!(
        libc::WEXITSTATUS(status),
        0,
        "the child's line was not written"
    );

    let mut out = String::new();
    std::io::Seek::rewind(&mut file).unwrap();
    file.read_to_string(&mut out).unwrap();
    let messages: Vec<serde_json::Value> = out
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap()["message"].clone())
        .collect();
    assert_eq!(messages, ["parent", "child"]);
}

/// Forks while another thread emits in a loop: a child never inherits one
/// of the writer's locks held.
#[test]
fn a_child_forked_while_another_thread_emits_can_print() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use encore_telemetry::console::Delivery;

    for delivery in [Delivery::Queued, Delivery::Direct] {
        let writer = Arc::new(
            ConsoleWriter::new(Encoder::Json)
                .with_output(Slow)
                .with_delivery(delivery),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let busy = {
            let (writer, stop) = (writer.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    writer.emit(Record {
                        body: Some("busy".into()),
                        ..Default::default()
                    });
                }
            })
        };

        // The busy thread emits without pause, so most forks land with one
        // of the writer's locks held: a few find a deadlock as surely as
        // many, in a fraction of the time on a loaded CI runner.
        for _ in 0..10 {
            // SAFETY: the child only emits, flushes and exits.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
            if pid == 0 {
                writer.emit(Record {
                    body: Some("child".into()),
                    ..Default::default()
                });
                let flushed = writer.flush(Duration::from_secs(5));
                // SAFETY: exits without running the parent's destructors or
                // atexit handlers.
                unsafe { libc::_exit(if flushed { 0 } else { 1 }) };
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut status = 0;
            loop {
                // SAFETY: `pid` is this process's child.
                let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
                if r == pid {
                    break;
                }
                if Instant::now() > deadline {
                    // SAFETY: `pid` is this process's child.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                    stop.store(true, Ordering::Relaxed);
                    panic!("{delivery:?}: the child deadlocked on its first line");
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(libc::WIFEXITED(status), "child status {status}");
            assert_eq!(libc::WEXITSTATUS(status), 0, "{delivery:?}: not flushed");
        }
        stop.store(true, Ordering::Relaxed);
        busy.join().unwrap();
    }
}

/// An output that keeps its writer busy.
struct Slow;

impl std::io::Write for Slow {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::thread::sleep(Duration::from_micros(200));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
