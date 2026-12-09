//! Opening files and folders through the desktop of the machine the daemon
//! runs on.
//!
//! For the dev dashboard's "open" and "reveal in file manager" actions on a
//! bucket's objects, which the local object store keeps as files. Ported from
//! the Go daemon's `pkg/desktop`, which backed the same actions there.

use std::path::Path;
use std::process::{Command, Stdio};

/// Why a path could not be handed to the desktop.
#[derive(Debug, thiserror::Error)]
pub enum DesktopError {
    /// This machine has no desktop session to open anything in: an SSH
    /// session, or a Linux machine with no display.
    #[error("no desktop environment is available on this machine to open files")]
    NoDesktop,
    /// The path is not one any platform could act on.
    #[error("path must be absolute, got {0:?}")]
    NotAbsolute(String),
    /// The path is not there (any more): opening one silently does nothing on
    /// some platforms, and an unrelated window on others.
    #[error("{path}: {source}")]
    Missing {
        path: String,
        #[source]
        source: std::io::Error,
    },
    /// The opener could not be started.
    #[error("failed to launch {program}: {source}")]
    Launch {
        program: &'static str,
        #[source]
        source: std::io::Error,
    },
}

/// Whether [`open`] and [`reveal`] can do anything on this machine.
pub fn supported() -> bool {
    if cfg!(target_os = "macos") {
        // `open` needs a logged-in window session to hand the file to, and an
        // SSH session has none.
        !crate::browser::is_ssh_session()
    } else if cfg!(target_os = "windows") {
        true
    } else {
        let has_display = ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
        has_display && which::which("xdg-open").is_ok()
    }
}

/// Launches `path` with the program the operating system has registered for
/// it. The program is detached from the daemon, so it outlives it.
pub fn open(path: &Path) -> Result<(), DesktopError> {
    check(path)?;
    if cfg!(target_os = "macos") {
        // "--" keeps a path starting with "-" from being read as a flag.
        launch("open", |cmd| {
            cmd.arg("--").arg(path);
        })
    } else if cfg!(target_os = "windows") {
        // Explorer hands a file to its registered program, and opens a folder.
        launch("explorer.exe", |cmd| {
            cmd.arg(path);
        })
    } else {
        launch("xdg-open", |cmd| {
            cmd.arg(path);
        })
    }
}

/// Opens the file manager on the directory holding `path`, with `path`
/// selected where the platform can: macOS and Windows can; on Linux it opens
/// the folder itself, or the one holding a file. Accepts files and folders.
pub fn reveal(path: &Path) -> Result<(), DesktopError> {
    check(path)?;
    if cfg!(target_os = "macos") {
        launch("open", |cmd| {
            cmd.arg("-R").arg("--").arg(path);
        })
    } else if cfg!(target_os = "windows") {
        launch("explorer.exe", |cmd| {
            select(cmd, path);
        })
    } else {
        let dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        launch("xdg-open", |cmd| {
            cmd.arg(dir);
        })
    }
}

/// `explorer /select,<path>`: Explorer reads the switch and the path as one
/// argument, so it is passed raw, quoted, rather than escaped as two.
#[cfg(windows)]
fn select(cmd: &mut Command, path: &Path) {
    use std::os::windows::process::CommandExt;
    cmd.raw_arg(format!("/select,\"{}\"", path.display()));
}

#[cfg(not(windows))]
fn select(cmd: &mut Command, path: &Path) {
    cmd.arg(path);
}

/// Rejects a request this machine can't carry out.
fn check(path: &Path) -> Result<(), DesktopError> {
    if !supported() {
        return Err(DesktopError::NoDesktop);
    }
    check_path(path)
}

/// Rejects a path no platform could act on.
fn check_path(path: &Path) -> Result<(), DesktopError> {
    if !path.is_absolute() {
        return Err(DesktopError::NotAbsolute(path.display().to_string()));
    }
    std::fs::metadata(path).map_err(|source| DesktopError::Missing {
        path: path.display().to_string(),
        source,
    })?;
    Ok(())
}

/// Starts `program` and returns once it is launched, in a process group of its
/// own, so that what it opens isn't stopped along with the daemon.
fn launch(program: &'static str, args: impl FnOnce(&mut Command)) -> Result<(), DesktopError> {
    // A test that reaches here must not open windows at whoever runs it.
    if cfg!(test) {
        return Ok(());
    }
    let mut cmd = Command::new(program);
    args(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd
        .spawn()
        .map_err(|source| DesktopError::Launch { program, source })?;
    // Reaped off-thread, so that it doesn't linger as a zombie.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_no_platform_could_act_on_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            check_path(Path::new("photos/photo.png")),
            Err(DesktopError::NotAbsolute(_))
        ));
        assert!(matches!(
            check_path(&dir.path().join("gone.png")),
            Err(DesktopError::Missing { .. })
        ));

        let existing = dir.path().join("photo.png");
        std::fs::write(&existing, "x").unwrap();
        assert!(check_path(&existing).is_ok());
        // A folder is as good a target as a file.
        assert!(check_path(dir.path()).is_ok());
    }
}
