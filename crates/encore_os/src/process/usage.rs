//! A running process's CPU time and memory, read from the operating system.

use std::io;
use std::time::Duration;

/// What a process has used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// CPU time in user mode.
    pub user: Duration,
    /// CPU time in the kernel on the process's behalf.
    pub system: Duration,
    /// Resident set size, in bytes.
    pub rss: u64,
}

/// What the process `pid` has used so far. Its children are not counted.
pub fn usage(pid: u32) -> io::Result<Usage> {
    imp::usage(pid)
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io;
    use std::time::Duration;

    use super::Usage;

    /// From `/proc/<pid>/stat`.
    pub fn usage(pid: u32) -> io::Result<Usage> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        parse_stat(&stat, clock_ticks()?, page_size()?)
    }

    fn clock_ticks() -> io::Result<u64> {
        // SAFETY: `sysconf` reads no memory.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        u64::try_from(ticks)
            .ok()
            .filter(|t| *t > 0)
            .ok_or_else(io::Error::last_os_error)
    }

    fn page_size() -> io::Result<u64> {
        // SAFETY: `sysconf` reads no memory.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        u64::try_from(size)
            .ok()
            .filter(|s| *s > 0)
            .ok_or_else(io::Error::last_os_error)
    }

    /// `stat`'s `utime` and `stime` (fields 14 and 15, in `ticks` per
    /// second) and `rss` (field 24, in pages of `page_size` bytes). The
    /// command name (field 2) is parenthesized and may hold anything, so
    /// fields are counted from the last `)`.
    pub(super) fn parse_stat(stat: &str, ticks: u64, page_size: u64) -> io::Result<Usage> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "unexpected /proc stat");
        let rest = &stat[stat.rfind(')').ok_or_else(invalid)? + 1..];
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // `fields[0]` is field 3.
        let field = |n: usize| -> io::Result<u64> {
            fields
                .get(n - 3)
                .and_then(|f| f.parse().ok())
                .ok_or_else(invalid)
        };
        let ticks_to = |t: u64| Duration::from_nanos(t.saturating_mul(1_000_000_000) / ticks);
        Ok(Usage {
            user: ticks_to(field(14)?),
            system: ticks_to(field(15)?),
            rss: field(24)?.saturating_mul(page_size),
        })
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::io;
    use std::time::Duration;

    use super::Usage;

    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }

    /// From `proc_pidinfo`'s task info, whose CPU times are in Mach
    /// absolute time units.
    pub fn usage(pid: u32) -> io::Result<Usage> {
        let pid = libc::c_int::try_from(pid)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "pid out of range"))?;
        let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: `info` is a writable buffer of `size` bytes.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if read != size {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `proc_pidinfo` filled all `size` bytes.
        let info = unsafe { info.assume_init() };
        let mut timebase = Timebase { numer: 0, denom: 0 };
        // SAFETY: `timebase` is a writable `mach_timebase_info_data_t`.
        if unsafe { mach_timebase_info(&mut timebase) } != 0 || timebase.denom == 0 {
            return Err(io::Error::other("mach_timebase_info failed"));
        }
        let nanos = |t: u64| {
            let n = u128::from(t) * u128::from(timebase.numer) / u128::from(timebase.denom);
            Duration::from_nanos(u64::try_from(n).unwrap_or(u64::MAX))
        };
        Ok(Usage {
            user: nanos(info.pti_total_user),
            system: nanos(info.pti_total_system),
            rss: info.pti_resident_size,
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use std::io;

    use super::Usage;

    pub fn usage(_pid: u32) -> io::Result<Usage> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "process usage is read on Linux and macOS only",
        ))
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn this_process_has_used_cpu_and_memory() {
        let mut spin = 0u64;
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(50) {
            spin = spin.wrapping_add(1);
        }
        std::hint::black_box(spin);
        let usage = usage(std::process::id()).unwrap();
        assert!(usage.user + usage.system > Duration::ZERO, "{usage:?}");
        assert!(usage.rss > 1024 * 1024, "{usage:?}");
    }

    #[test]
    fn no_such_process_is_an_error() {
        assert!(usage(u32::MAX >> 1).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_stat_line_is_read_past_its_command_name() {
        let stat = "42 (a) b (c)) S 1 42 42 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 1 0 \
                    1000 123456789 300 18446744073709551615";
        let usage = imp::parse_stat(stat, 100, 4096).unwrap();
        assert_eq!(usage.user, Duration::from_millis(2500));
        assert_eq!(usage.system, Duration::from_millis(500));
        assert_eq!(usage.rss, 300 * 4096);
    }
}
