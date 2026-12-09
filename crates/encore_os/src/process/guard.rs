//! Stopping the process groups a process started, once it is gone without
//! having stopped them.
//!
//! [`spawn_supervised`](super::spawn_supervised) gives each child a process
//! group of its own and kills the group when the child is dropped. A process
//! that is killed (`SIGKILL`, the OOM killer) runs no destructors, and its
//! children's groups are sent nothing: they keep running, holding their
//! ports, until something stops them.
//!
//! Once [`install`] has been called, a process records each group it starts
//! in a directory of its own, `<root>/<pid>.<start time>`: a file named for
//! the group's leader, holding the leader's start time, removed once the
//! leader is reaped. Two things read the records:
//!
//! - The guard: a process [`install`] starts in a session of its own, running
//!   [`watch`]. Its stdin is a pipe whose only write end the installing
//!   process holds, so it reads end of file once that process has exited,
//!   however it exited, and then stops the groups recorded.
//! - [`sweep`], for when the guard did not run (it was killed as well): run
//!   when a process starts, it stops the groups recorded by processes that are
//!   no longer running.
//!
//! A pid alone can name a later process. A pid and the time its process
//! started name one process, so a group is stopped only while its leader is
//! still the process recorded, and a directory is swept only once the process
//! it is named for is gone. Stopping is `SIGTERM` to the groups, then
//! `SIGKILL` once their leaders have exited or [`GRACE`] has passed.
//!
//! Windows needs none of this: a child's Job Object is closed, killing its
//! processes, when the process holding it exits, however it exits.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How long stopped groups have to exit on `SIGTERM` before they are sent
/// `SIGKILL`.
pub const GRACE: Duration = Duration::from_secs(5);

/// How often a stop checks whether the leaders have exited.
const POLL: Duration = Duration::from_millis(50);

/// This process's records directory, once [`install`] has been called.
static RECORDS: OnceLock<PathBuf> = OnceLock::new();

/// The write end of the guard's stdin, held for as long as this process runs.
static GUARD_PIPE: OnceLock<ChildStdin> = OnceLock::new();

/// Records the process groups this process starts from now on in a directory
/// of its own in `root`, and starts the guard that stops them once this
/// process is gone: `guard`, given that directory, is a command that runs
/// [`watch`] on it. Call it once, early, before other processes are started.
///
/// The guard is started in a session of its own with its stdin a pipe; its
/// other streams are as `guard` sets them. Should starting it fail, the
/// groups are recorded all the same, for [`sweep`].
pub fn install(root: &Path, guard: impl FnOnce(&Path) -> Command) -> io::Result<()> {
    let me = Process::of(std::process::id()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "a process's start time is read on Linux and macOS only",
        )
    })?;
    let dir = root.join(me.dir_name());
    fs::create_dir_all(&dir)?;
    RECORDS.set(dir.clone()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "process groups are already recorded",
        )
    })?;

    let mut command = guard(&dir);
    command.stdin(Stdio::piped());
    let mut child = super::spawn_detached(command)?;
    let pipe = child.stdin.take().expect("the guard's stdin is piped");
    let _ = GUARD_PIPE.set(pipe);
    // Reaped should it exit, rather than left a zombie.
    std::thread::Builder::new()
        .name("process-guard".to_string())
        .spawn(move || {
            let _ = child.wait();
        })?;
    Ok(())
}

/// The record of a process group, removed when dropped.
#[derive(Debug)]
pub struct GroupRecord(PathBuf);

impl Drop for GroupRecord {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Records the process group `leader` leads, when [`install`] has been
/// called. Keep the record until the leader has been reaped (or killed):
/// dropping it removes it.
///
/// Best-effort: a group that cannot be recorded is not, and is then left to
/// run should this process die.
pub fn record(leader: u32) -> Option<GroupRecord> {
    let dir = RECORDS.get()?;
    let leader = Process::of(leader)?;
    let path = dir.join(leader.pid.to_string());
    fs::write(&path, leader.start.to_string()).ok()?;
    Some(GroupRecord(path))
}

/// The guard: waits for end of file on stdin, which comes once the process
/// that started it ([`install`]) has exited, then stops the process groups
/// recorded in `dir` and removes it.
///
/// The guard outlives that process by design, so the interrupt, hangup and
/// termination signals meant for it are ignored.
pub fn watch(dir: &Path) -> io::Result<()> {
    for signal in [libc::SIGINT, libc::SIGHUP, libc::SIGTERM] {
        // SAFETY: ignoring a signal installs no handler.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                // The pipe can't say when the process is gone; ask instead.
                while instance(dir).is_some_and(|process| process.is_running()) {
                    std::thread::sleep(Duration::from_secs(1));
                }
                break;
            }
        }
    }
    stop_recorded(dir);
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Stops the process groups recorded in `root` by processes no longer
/// running, removing their directories, and returns how many it stopped.
/// Blocks until they have exited, or for at most [`GRACE`].
pub fn sweep(root: &Path) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut stopped = 0;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !entry.file_type().is_ok_and(|t| t.is_dir())
            || instance(&dir).is_some_and(|process| process.is_running())
        {
            continue;
        }
        stopped += stop_recorded(&dir);
        let _ = fs::remove_dir_all(&dir);
    }
    stopped
}

/// The process a records directory is named for.
fn instance(dir: &Path) -> Option<Process> {
    let (pid, start) = dir.file_name()?.to_str()?.split_once('.')?;
    Some(Process {
        pid: pid.parse().ok()?,
        start: start.parse().ok()?,
    })
}

/// Stops the groups recorded in `dir` whose leaders are still the processes
/// recorded, and returns how many those were.
fn stop_recorded(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let leaders: Vec<Process> = entries
        .flatten()
        .filter_map(|entry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let start = fs::read_to_string(entry.path()).ok()?.trim().parse().ok()?;
            Some(Process { pid, start })
        })
        .filter(|leader| leader.pid > 1 && Process::of(leader.pid).is_some_and(|p| p == *leader))
        .collect();
    stop(&leaders);
    leaders.len()
}

/// `SIGTERM` to the groups `leaders` lead, then `SIGKILL` once the leaders
/// have exited or [`GRACE`] has passed. A group whose leader exits first has
/// had its `SIGTERM`; what is left of it is killed with the rest.
fn stop(leaders: &[Process]) {
    if leaders.is_empty() {
        return;
    }
    for leader in leaders {
        signal_group(leader.pid, libc::SIGTERM);
    }
    let deadline = Instant::now() + GRACE;
    while Instant::now() < deadline && leaders.iter().any(Process::is_running) {
        std::thread::sleep(POLL);
    }
    for leader in leaders {
        signal_group(leader.pid, libc::SIGKILL);
    }
}

fn signal_group(pgid: u32, signal: libc::c_int) {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return;
    };
    // kill(-1, ...) targets every process we may signal.
    if pgid > 1 {
        // SAFETY: kill reads no memory. The group's leader was checked to be
        // the process recorded, so its group is the one that was started.
        unsafe { libc::kill(-pgid, signal) };
    }
}

/// One process: a pid, and when the process with it started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Process {
    pid: u32,
    /// In the platform's unit: clock ticks since boot on Linux, microseconds
    /// since the epoch on macOS.
    start: u64,
}

impl Process {
    /// The process with `pid` now, exited or not, if there is one.
    fn of(pid: u32) -> Option<Process> {
        imp::stat(pid).map(|(start, _)| Process { pid, start })
    }

    /// Whether this process is still running: not exited, and its pid not
    /// taken by another since.
    fn is_running(&self) -> bool {
        imp::stat(self.pid).is_some_and(|(start, exited)| start == self.start && !exited)
    }

    fn dir_name(&self) -> String {
        format!("{}.{}", self.pid, self.start)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    /// When `pid` started, and whether it has exited (a zombie, not yet
    /// reaped), from `/proc/<pid>/stat`.
    pub(super) fn stat(pid: u32) -> Option<(u64, bool)> {
        parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// `stat`'s state (field 3) and start time (field 22). The command name
    /// (field 2) is parenthesized and may hold anything, so fields are
    /// counted from the last `)`.
    pub(super) fn parse_stat(stat: &str) -> Option<(u64, bool)> {
        let (_, rest) = stat.rsplit_once(')')?;
        let fields: Vec<&str> = rest.split_ascii_whitespace().collect();
        let exited = matches!(*fields.first()?, "Z" | "X");
        Some((fields.get(22 - 3)?.parse().ok()?, exited))
    }
}

#[cfg(target_os = "macos")]
mod imp {
    /// `proc_bsdinfo`'s status of a zombie (`SZOMB` in `sys/proc.h`).
    const SZOMB: u32 = 5;

    /// When `pid` started, and whether it has exited (a zombie, not yet
    /// reaped), from `proc_pidinfo`.
    pub(super) fn stat(pid: u32) -> Option<(u64, bool)> {
        let pid = libc::c_int::try_from(pid).ok()?;
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is a `proc_bsdinfo`'s worth of writable memory, as
        // `size` tells the kernel, which writes no more than that.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        // SAFETY: the kernel wrote all of it.
        let info = unsafe { info.assume_init() };
        let start = info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec);
        Some((start, info.pbi_status == SZOMB))
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    pub(super) fn stat(_pid: u32) -> Option<(u64, bool)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn this_process_is_running_and_a_later_one_with_its_pid_would_not_be() {
        let me = Process::of(std::process::id()).unwrap();
        assert!(me.is_running());
        let other = Process {
            start: me.start + 1,
            ..me
        };
        assert!(!other.is_running());
    }

    #[test]
    fn a_records_directory_is_named_for_its_process() {
        let process = Process { pid: 42, start: 7 };
        let dir = Path::new("/records").join(process.dir_name());
        assert_eq!(instance(&dir), Some(process));
        assert_eq!(instance(Path::new("/records/stray")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stat_line_is_read_past_its_command_name() {
        let stat = "42 (a) b (c)) S 1 42 42 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 1 0 \
                    1000 123456789 300 18446744073709551615";
        assert_eq!(imp::parse_stat(stat), Some((1000, false)));
        let zombie = "42 (sh) Z 1 42 42 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 1 0 \
                      1000 0 0 18446744073709551615";
        assert_eq!(imp::parse_stat(zombie), Some((1000, true)));
    }
}
