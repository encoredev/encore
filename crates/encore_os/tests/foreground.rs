use std::io::{Read, Write};
use std::process::{Command, Stdio};

use encore_os::process::{run_foreground, wait_foreground, wait_foreground_reading};

const ROLE: &str = "ENCORE_OS_FOREGROUND_TEST_ROLE";
const EXIT_CODE: &str = "ENCORE_OS_FOREGROUND_TEST_EXIT_CODE";

#[test]
fn foreground_child() {
    let Some(role) = std::env::var_os(ROLE) else {
        return;
    };
    if role == "wrapper" {
        let mut command = child_command();
        command.env(ROLE, "child").current_dir(std::env::temp_dir());
        panic!("foreground handoff failed: {}", run_foreground(command));
    }

    assert_eq!(role, "child");
    #[cfg(unix)]
    if std::env::var(EXIT_CODE).unwrap() == "signal" {
        // SAFETY: restore the default handler and signal only this child.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::raise(libc::SIGINT);
        }
        panic!("SIGINT should terminate the child");
    }

    assert_eq!(
        std::env::current_dir().unwrap().canonicalize().unwrap(),
        std::env::temp_dir().canonicalize().unwrap()
    );
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).unwrap();
    assert_eq!(input, "foreground stdin");
    println!("foreground stdout");
    eprintln!("foreground stderr");
    std::process::exit(std::env::var(EXIT_CODE).unwrap().parse().unwrap());
}

fn child_command() -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "foreground_child", "--nocapture"]);
    command
}

#[test]
fn preserves_standard_streams_and_exit_codes() {
    // Exercise both success and failure through a separate wrapper process,
    // since a successful handoff never returns to its caller.
    #[cfg(not(windows))]
    let codes = [0, 37];
    #[cfg(windows)]
    let codes = [0, 37, 0xC000013Au32 as i32]; // Windows Ctrl-C exit status.
    for code in codes {
        let mut child = child_command()
            .env(ROLE, "wrapper")
            .env(EXIT_CODE, code.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"foreground stdin")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("foreground stdout"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("foreground stderr"));
    }
}

#[cfg(unix)]
#[test]
fn preserves_signal_termination() {
    use std::os::unix::process::ExitStatusExt;
    let output = child_command()
        .env(ROLE, "wrapper")
        .env(EXIT_CODE, "signal")
        .output()
        .unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGINT), "{output:?}");
}

#[test]
fn reports_missing_executable() {
    let missing = std::env::current_exe()
        .unwrap()
        .with_file_name("nonexistent-encore-os-foreground-executable");
    assert_eq!(
        run_foreground(Command::new(missing)).kind(),
        std::io::ErrorKind::NotFound
    );
}

const WAIT_ROLE: &str = "ENCORE_OS_WAIT_FOREGROUND_TEST_ROLE";

#[test]
fn wait_foreground_child() {
    let Some(role) = std::env::var_os(WAIT_ROLE) else {
        return;
    };
    if role == "exit" {
        std::process::exit(37);
    }
    if role == "say" {
        println!("said to the reader");
        std::process::exit(7);
    }
    if role == "linger" {
        println!("pid {}", std::process::id());
        std::thread::sleep(std::time::Duration::from_secs(30));
        panic!("the command outlived its reader");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if role == "waiter" {
            let mut command = wait_child_command();
            command.env(WAIT_ROLE, "waited");
            let status = wait_foreground(command).unwrap();
            // Still here: say what became of the command.
            std::process::exit(match status.signal() {
                Some(signal) => 100 + signal,
                None => status.code().unwrap(),
            });
        }
        assert_eq!(role, "waited");
        // SAFETY: queries this process's SIGINT action and signals the parent.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGINT, std::ptr::null(), &mut action);
            assert_eq!(
                action.sa_sigaction,
                libc::SIG_DFL,
                "SIGINT is not the command's own"
            );
            // An interrupt the parent must survive, then a termination it must
            // forward.
            libc::kill(libc::getppid(), libc::SIGINT);
            std::thread::sleep(std::time::Duration::from_millis(200));
            libc::kill(libc::getppid(), libc::SIGTERM);
        }
        std::thread::sleep(std::time::Duration::from_secs(10));
        panic!("SIGTERM was not forwarded");
    }
}

fn wait_child_command() -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "wait_foreground_child", "--nocapture"]);
    command
}

#[test]
fn wait_foreground_returns_the_exit_status() {
    let mut command = wait_child_command();
    command.env(WAIT_ROLE, "exit");
    assert_eq!(wait_foreground(command).unwrap().code(), Some(37));
}

#[test]
fn wait_foreground_reading_pipes_the_output_to_the_reader() {
    use std::io::Read;
    let mut command = wait_child_command();
    command.env(WAIT_ROLE, "say");
    let (status, output) = wait_foreground_reading(command, |mut stdout| {
        let mut output = String::new();
        stdout.read_to_string(&mut output).map(|_| output)
    })
    .unwrap();
    assert_eq!(status.code(), Some(7));
    assert!(output.unwrap().lines().any(|l| l == "said to the reader"));
}

#[cfg(unix)]
#[test]
fn wait_foreground_reading_stops_the_command_when_the_reader_panics() {
    use std::io::BufRead;
    use std::sync::atomic::{AtomicI32, Ordering};
    let pid = AtomicI32::new(0);
    let mut command = wait_child_command();
    command.env(WAIT_ROLE, "linger");
    let started = std::time::Instant::now();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        wait_foreground_reading(command, |stdout| {
            let line = std::io::BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .find_map(|line| line.strip_prefix("pid ").map(str::to_string))
                .expect("the command says its pid");
            pid.store(line.parse().unwrap(), Ordering::Relaxed);
            panic!("the reader failed");
        })
    }));
    assert!(panicked.is_err());
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let pid = pid.load(Ordering::Relaxed);
    assert!(pid > 0);
    // SAFETY: signal 0 only checks that the process exists.
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(!alive, "the command {pid} still runs");
}

#[cfg(unix)]
#[test]
fn wait_foreground_leaves_interrupts_to_the_command_and_forwards_termination() {
    let output = wait_child_command()
        .env(WAIT_ROLE, "waiter")
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(100 + libc::SIGTERM),
        "{output:?}"
    );
}
