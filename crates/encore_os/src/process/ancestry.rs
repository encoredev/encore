const MAX_ANCESTRY: usize = 32;

/// `pid`, then its parent, and so on, up to the first process (`1`) or the
/// first whose parent is unknown. On Windows this returns only `pid`: a
/// Windows creator can choose the reported parent, so it cannot vouch for
/// descendants in callers that use ancestry for authorization.
pub fn ancestry(pid: u32) -> impl Iterator<Item = u32> {
    std::iter::successors(Some(pid), |&p| if p <= 1 { None } else { parent_of(p) })
        .take(MAX_ANCESTRY)
}

#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parent_in_stat(&stat)
}

/// The parent in a `/proc/<pid>/stat` line: `pid (comm) state ppid ...`. The
/// command may hold spaces and parentheses, so the fields are read from after
/// its last `)`.
#[cfg(any(target_os = "linux", test))]
fn parent_in_stat(stat: &str) -> Option<u32> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_ascii_whitespace();
    let _state = fields.next()?;
    fields.next()?.parse().ok()
}

#[cfg(target_os = "macos")]
fn parent_of(pid: u32) -> Option<u32> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a `proc_bsdinfo`'s worth of writable memory, as
    // `size` tells the kernel, which writes no more than that.
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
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
    Some(info.pbi_ppid)
}

// Windows parent PIDs can be selected by the process creator and must not
// establish ancestry for authorization. Unknown platforms return only pid.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn parent_of(_pid: u32) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_windows_parent_cannot_authorize_descendants() {
        let pid = std::process::id();
        assert_eq!(ancestry(pid).collect::<Vec<_>>(), vec![pid]);
    }

    #[test]
    fn the_parent_is_read_past_a_command_with_spaces_and_parentheses() {
        assert_eq!(parent_in_stat("42 (sh) S 7 42 42 0 -1"), Some(7));
        assert_eq!(
            parent_in_stat("42 (my (odd) prog) R 1234 42 42 0 -1"),
            Some(1234)
        );
        assert_eq!(parent_in_stat("42 (sh"), None);
    }

    /// The test runs as a descendant of the process that started it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_process_descends_from_its_parent() {
        let me = std::process::id();
        let parent = std::os::unix::process::parent_id();
        let lineage: Vec<u32> = ancestry(me).collect();
        assert_eq!(lineage[0], me);
        assert_eq!(lineage.get(1), Some(&parent), "{lineage:?}");
    }
}
