//! The process's own resource limits.

use std::io;

/// A limit on open files, before and after it was raised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Raised {
    pub from: u64,
    pub to: u64,
}

/// Raises this process's soft limit on open files (`RLIMIT_NOFILE`) as far
/// as its hard limit allows, as Go programs do at startup
/// (<https://go.dev/issue/46279>).
///
/// The soft limit is low for the sake of programs that use `select`, whose
/// `fd_set` cannot hold a descriptor past 1024: on macOS, launchd starts
/// every process with 256. A process that uses kqueue or epoll, as tokio
/// does, has no reason to keep it, and a daemon that serves many
/// connections runs out of descriptors under it. On macOS, where the hard
/// limit is unlimited and a soft limit of infinity is refused, it is raised
/// to `kern.maxfilesperproc` instead.
///
/// The child processes it starts inherit the raised limit. Go gives the
/// processes it starts the original limit back, for old programs that use
/// `select`; the daemon's children (services, Postgres, browsers, test
/// commands) don't, and it starts them in too many places to restore it in
/// each.
///
/// `None` when the soft limit is already as high as it goes; a limit that
/// cannot be raised is an error, after which the process runs as it would
/// have.
#[cfg(unix)]
pub fn raise_open_files_limit() -> io::Result<Option<Raised>> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes the limit into lim, which outlives the call.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let from = lim.rlim_cur;
    let to = highest_soft_limit(lim.rlim_max);
    if to <= from {
        return Ok(None);
    }
    lim.rlim_cur = to;
    // SAFETY: setrlimit reads lim, which outlives the call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // rlim_t is u64 where Encore runs; the casts are for where it isn't.
    #[allow(clippy::unnecessary_cast)]
    Ok(Some(Raised {
        from: from as u64,
        to: to as u64,
    }))
}

/// There is no such limit to raise.
#[cfg(not(unix))]
pub fn raise_open_files_limit() -> io::Result<Option<Raised>> {
    Ok(None)
}

/// The highest soft limit a hard limit of hard allows: on macOS no more than
/// `kern.maxfilesperproc`, how many files a process may have open.
#[cfg(target_os = "macos")]
fn highest_soft_limit(hard: libc::rlim_t) -> libc::rlim_t {
    max_files_per_proc().map_or(hard, |max| hard.min(max))
}

/// The highest soft limit a hard limit of hard allows: hard itself.
#[cfg(all(unix, not(target_os = "macos")))]
fn highest_soft_limit(hard: libc::rlim_t) -> libc::rlim_t {
    hard
}

#[cfg(target_os = "macos")]
fn max_files_per_proc() -> Option<libc::rlim_t> {
    let mut n: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated, and n and size are the buffer and
    // its size, which outlive the call.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&mut n as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && n > 0).then_some(n as libc::rlim_t)
}
