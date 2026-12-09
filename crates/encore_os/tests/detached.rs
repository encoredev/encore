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
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "inherits_windowless_console"])
            .env("ENCORE_OS_DETACHED_PARENT", std::process::id().to_string())
            .status()
            .unwrap();
        assert!(status.success());
    }
    assert_eq!(
        std::env::current_dir().unwrap().canonicalize().unwrap(),
        std::env::temp_dir().canonicalize().unwrap()
    );
    println!("detached child completed");
}

#[cfg(windows)]
#[test]
fn inherits_windowless_console() {
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};

    let Ok(parent) = std::env::var("ENCORE_OS_DETACHED_PARENT") else {
        return;
    };
    #[link(name = "user32")]
    unsafe extern "system" {
        fn IsWindowVisible(window: windows_sys::Win32::Foundation::HWND) -> i32;
    }
    let mut processes = [0; 8];
    // SAFETY: the buffer holds the specified number of process IDs.
    let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) };
    assert!(count as usize <= processes.len());
    assert!(processes[..count as usize].contains(&parent.parse().unwrap()));
    // SAFETY: both calls only query the current console window, if any.
    assert_eq!(unsafe { IsWindowVisible(GetConsoleWindow()) }, 0);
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
