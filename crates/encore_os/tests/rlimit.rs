//! A test binary of its own: it lowers the process's limit on open files,
//! which would starve tests running beside it.

#![cfg(unix)]

use encore_os::rlimit::raise_open_files_limit;

fn limit() -> libc::rlimit {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) }, 0);
    lim
}

#[test]
fn raises_the_soft_limit_to_what_the_hard_one_allows() {
    let hard = limit().rlim_max;
    if hard <= 256 {
        // Nothing to raise it to.
        return;
    }
    let low = libc::rlimit {
        rlim_cur: 256,
        rlim_max: hard,
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &low) }, 0);

    let raised = raise_open_files_limit()
        .expect("raise the limit")
        .expect("a limit to raise");
    assert_eq!(raised.from, 256);
    let now = limit();
    assert_eq!(now.rlim_cur, raised.to);
    assert!(raised.to > 256);
    assert!(now.rlim_cur <= hard);
    assert_eq!(now.rlim_max, hard, "the hard limit is left alone");
    // Not infinity, which macOS refuses for a soft limit.
    assert_ne!(now.rlim_cur, libc::RLIM_INFINITY);

    // Raised as far as it goes, it is left alone.
    assert_eq!(raise_open_files_limit().expect("raise the limit"), None);
}
