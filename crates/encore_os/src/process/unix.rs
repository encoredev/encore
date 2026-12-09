use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicI32, Ordering};

pub(super) fn new_process_group(command: &mut Command) {
    command.process_group(0);
}

/// Sends SIGTERM to the child's process group, falling back to the child
/// itself if signaling the group fails. Does not wait for exit.
///
/// The child should have been spawned with [`new_process_group`]. Uses the
/// live child handle rather than storing a PID that could outlive the child.
///
/// [`new_process_group`]: super::new_process_group
pub fn terminate_group(child: &tokio::process::Child) -> io::Result<()> {
    let Some(pid) = child.id() else { return Ok(()) };
    signal_group(pid, libc::SIGTERM)
}

/// Sends SIGKILL to the child's process group, with the same fallback as
/// [`terminate_group`]. The caller must still wait for the child's exit.
pub fn kill_group(child: &tokio::process::Child) -> io::Result<()> {
    let Some(pid) = child.id() else { return Ok(()) };
    signal_group(pid, libc::SIGKILL)
}

pub(super) fn interrupt(child: &mut Child) -> io::Result<()> {
    // Once reaped, the PID may name another process.
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    signal_group(child.id(), libc::SIGINT)
}

/// Sends `signal` to the group `pid` leads, or to `pid` alone if it leads
/// none. `pid` must be an unreaped child's, so that neither names another's.
fn signal_group(pid: u32, signal: libc::c_int) -> io::Result<()> {
    let pid = pid as libc::pid_t;
    // kill(-1, ...) targets every process we may signal. Never let an invalid
    // group ID broaden the scope beyond this child and its descendants.
    if pid <= 1 {
        return Ok(());
    }
    // SAFETY: the child supplies the PID and has not been reaped. A negative
    // PID targets its group; the fallback targets only the child itself.
    if unsafe { libc::kill(-pid, signal) } == 0 || unsafe { libc::kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn run_foreground(mut command: Command) -> io::Error {
    command.exec()
}

/// The foreground command's pid while [`wait_foreground`] waits, else 0.
static FOREGROUND_PID: AtomicI32 = AtomicI32::new(0);

/// The signals [`wait_foreground`] handles, and whether each is forwarded to
/// the command. A handler, rather than ignoring them, because an ignored
/// signal stays ignored in the command, while a handled one is reset by exec.
const FOREGROUND_SIGNALS: [(libc::c_int, bool); 4] = [
    (libc::SIGINT, false),
    (libc::SIGQUIT, false),
    (libc::SIGTERM, true),
    (libc::SIGHUP, true),
];

extern "C" fn on_foreground_signal(signal: libc::c_int) {
    let forward = FOREGROUND_SIGNALS
        .iter()
        .any(|&(s, forward)| s == signal && forward);
    let pid = FOREGROUND_PID.load(Ordering::Relaxed);
    if forward && pid > 0 {
        // SAFETY: kill is async-signal-safe.
        unsafe { libc::kill(pid, signal) };
    }
}

pub(super) fn wait_foreground<T>(
    mut command: Command,
    attend: impl FnOnce(&mut Child) -> T,
) -> io::Result<(std::process::ExitStatus, T)> {
    let _handlers = ForegroundHandlers::install()?;
    let mut child = command.spawn()?;
    FOREGROUND_PID.store(child.id() as i32, Ordering::Relaxed);
    let attended = attend(&mut child);
    let status = child.wait();
    FOREGROUND_PID.store(0, Ordering::Relaxed);
    Ok((status?, attended))
}

/// The signal actions [`wait_foreground`] replaced, restored on drop.
struct ForegroundHandlers(Vec<(libc::c_int, libc::sigaction)>);

impl ForegroundHandlers {
    fn install() -> io::Result<Self> {
        let mut installed = Self(Vec::new());
        for (signal, _) in FOREGROUND_SIGNALS {
            // SAFETY: a zeroed sigaction is a valid value to fill in, and the
            // handler only reads an atomic and calls kill.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_foreground_signal as extern "C" fn(libc::c_int) as usize;
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                let mut previous: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, &action, &mut previous) != 0 {
                    return Err(io::Error::last_os_error());
                }
                installed.0.push((signal, previous));
            }
        }
        Ok(installed)
    }
}

impl Drop for ForegroundHandlers {
    fn drop(&mut self) {
        // Also when the wait unwinds: no signal may go to a pid that is no
        // longer the command's.
        FOREGROUND_PID.store(0, Ordering::Relaxed);
        for (signal, previous) in &self.0 {
            // SAFETY: restores the action sigaction returned for this signal.
            unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) };
        }
    }
}

pub(super) fn spawn_detached(mut command: Command) -> io::Result<Child> {
    // SAFETY: the hook calls only async-signal-safe setsid and reads errno on
    // failure. It does not allocate or acquire locks after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn()
}
