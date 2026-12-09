use std::io;
use std::process::{Command, Stdio};

use encore_os::process::spawn_detached;

const CHILD_MARKER: &str = "ENCORE_OS_DETACHED_TEST_CHILD";

#[test]
fn detached_child() {
    if std::env::var_os(CHILD_MARKER).is_none() {
        return;
    }

    #[cfg(unix)]
    {
        // SAFETY: these functions only query the calling process's identifiers.
        unsafe {
            assert_eq!(libc::getsid(0) as u32, std::process::id());
            assert_eq!(libc::getpgrp() as u32, std::process::id());
        }
    }

    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetConsoleCP() -> u32;
        }
        // SAFETY: GetConsoleCP has no arguments; zero means no attached console.
        assert_eq!(unsafe { GetConsoleCP() }, 0);
    }
    assert_eq!(
        std::env::current_dir().unwrap().canonicalize().unwrap(),
        std::env::temp_dir().canonicalize().unwrap()
    );
    println!("detached child completed");
}

#[test]
fn spawns_detached_and_preserves_command_configuration() {
    // Reuse this test executable as a portable child, without requiring a shell.
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "detached_child", "--nocapture"])
        .env(CHILD_MARKER, "1")
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = spawn_detached(command).unwrap().wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("detached child completed"));
}

#[test]
fn reports_spawn_failure() {
    let missing = std::env::current_exe()
        .unwrap()
        .join("nonexistent-encore-os-executable");
    let error = spawn_detached(Command::new(missing)).unwrap_err();
    assert!(matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ));
}
