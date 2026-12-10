//! Sending a client command's events from a process of its own, so that the
//! command never waits for the network.
//!
//! A command keeps the events it sends and, at [`flush`](super::flush) on its
//! way out, hands them to `encore telemetry-courier`: the same binary, started
//! detached, with nothing of the terminal, which sends them and exits. The
//! command does not wait for it, or learn how it went; a courier that cannot
//! be started loses the events, said nowhere.

use std::process::{Command, Stdio};
use std::time::Duration;

use super::{Event, global};

/// The hidden command a courier runs as (see `Commands::TelemetryCourier`).
const COMMAND: &str = "telemetry-courier";

/// How long a courier may live, whatever it is waiting on: sending is bounded
/// by [`SEND_TIMEOUT`](super::SEND_TIMEOUT), but reading the file is not, and a courier stuck on it
/// must not linger.
const LIFETIME: Duration = Duration::from_secs(30);

/// Starts a courier for `events`, and returns once it has started.
pub(super) fn hand_off(events: &[Event]) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Ok(events) = serde_json::to_string(events) else {
        return;
    };
    let mut command = Command::new(exe);
    command
        .arg(COMMAND)
        .arg(events)
        // Out of the user's directory: one in an Encore v1 app would hand the
        // command to Encore v1.
        .current_dir(std::env::temp_dir())
        // Holding none of the command's output open, so that whatever reads
        // it sees it end when the command does.
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        // Out of the terminal's process group, so that a Ctrl-C at the
        // prompt after the command is not the courier's.
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    // Not waited for: the command exits, or execs, right after, and the
    // courier is the init process's to reap.
    if let Err(err) = command.spawn() {
        tracing::debug!(error = %err, "start telemetry courier");
    }
}

/// `encore telemetry-courier`: sends the events handed to it, one at a time,
/// and stops at the first that fails, as the daemon pauses sending after a
/// failure.
pub(crate) fn run(events: &str) {
    let _ = std::thread::Builder::new()
        .name("encore-telemetry-lifetime".to_owned())
        .spawn(|| {
            std::thread::sleep(LIFETIME);
            std::process::exit(0);
        });
    let Some(client) = global() else {
        return;
    };
    let Ok(events) = serde_json::from_str::<Vec<Event>>(events) else {
        return;
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    runtime.block_on(async {
        for event in &events {
            if let Err(err) = client.telemetry.deliver(event).await {
                tracing::debug!(event = %event.name, error = %err, "send telemetry");
                break;
            }
        }
    });
}
