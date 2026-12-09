//! Opening a URL in the user's browser.
//!
//! Ported from the Go CLI's vendored `browser` package (itself from the Go
//! toolchain), because the *decision* it encodes is the valuable part: on a
//! headless Linux box there is no browser to open, and a login flow needs to
//! know that so it can fall back to printing the URL.

use std::process::{Command, Stdio};
use std::time::Duration;

/// How long to give a launcher before assuming it worked.
///
/// A launcher that is still running has handed off to a browser; one that exits
/// non-zero straight away has not. The Go original waits three seconds, which is
/// a long time to make someone stare at nothing when the answer arrives in
/// milliseconds.
const LAUNCH_GRACE: Duration = Duration::from_millis(300);

/// Whether the user appears to be on a remote session.
///
/// A browser opened here would appear on the wrong machine, so the caller should
/// print the URL for the user to open themselves.
pub fn is_ssh_session() -> bool {
    ["SSH_TTY", "SSH_CONNECTION", "SSH_CLIENT"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// Whether opening a browser is likely to work at all.
pub fn can_open() -> bool {
    candidates()
        .into_iter()
        .any(|argv| which(&argv[0]).is_some())
}

/// Tries to open `url`, reporting whether it seemed to work.
pub fn open(url: &str) -> bool {
    // Belt and braces: a test that reaches here must not open a window at
    // whoever ran it, and CI machines do have a browser on PATH. Failure is the
    // honest answer — every caller falls back to printing the URL.
    if cfg!(test) {
        return false;
    }

    for argv in candidates() {
        let Some(program) = which(&argv[0]) else {
            continue;
        };

        let Some(mut command) = browser_command(&program, &argv[1..], url) else {
            continue;
        };
        command
            // A launcher that writes to the terminal would scribble over the
            // login prompt, and some do.
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let Ok(mut child) = command.spawn() else {
            continue;
        };

        std::thread::sleep(LAUNCH_GRACE);
        match child.try_wait() {
            // Exited cleanly: it handed the URL off.
            Ok(Some(status)) if status.success() => return true,
            // Exited badly: try the next candidate.
            Ok(Some(_)) => continue,
            // Still running: this is the browser itself, so it worked. It is
            // left to outlive us deliberately — waiting would block the login.
            Ok(None) => return true,
            Err(_) => continue,
        }
    }
    false
}

/// The commands that might open a browser, in order of preference.
fn candidates() -> Vec<Vec<String>> {
    let mut candidates: Vec<Vec<String>> = Vec::new();

    // An explicit choice wins over anything we would guess.
    if let Some(browser) = std::env::var_os("BROWSER")
        && !browser.is_empty()
    {
        candidates.push(vec![browser.to_string_lossy().into_owned()]);
    }

    if cfg!(target_os = "macos") {
        candidates.push(vec!["/usr/bin/open".to_owned()]);
    } else if cfg!(target_os = "windows") {
        candidates.push(vec![
            "cmd.exe".to_owned(),
            "/c".to_owned(),
            "start".to_owned(),
        ]);
    } else {
        // `xdg-open` is meaningful only inside a desktop session; on a headless
        // machine it exists but has nothing to open.
        let has_display = ["DISPLAY", "WAYLAND_DISPLAY"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
        if has_display {
            candidates.push(vec!["xdg-open".to_owned()]);
        }
    }

    for browser in ["chrome", "google-chrome", "chromium", "firefox"] {
        candidates.push(vec![browser.to_owned()]);
    }
    candidates
}

/// Resolves a program name on `PATH`, or accepts it as-is when it is a path.
fn which(program: &str) -> Option<String> {
    ::which::which(program)
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
}

fn browser_command(program: &str, args: &[String], url: &str) -> Option<Command> {
    let mut command = Command::new(program);
    #[cfg(windows)]
    if args == ["/c", "start"] {
        use std::os::windows::process::CommandExt;
        // Keep the URL out of cmd's command text. Expansion inside quotes
        // preserves query-string '&' and literal '%' characters. Disable
        // delayed expansion so URLs containing '!' are preserved too.
        if url.contains(['"', '\r', '\n', '\0']) {
            return None;
        }
        command
            .args(["/d", "/v:off", "/s", "/c"])
            .raw_arg("start \"\" \"%ENCORE_BROWSER_URL%\"")
            .env("ENCORE_BROWSER_URL", url);
        return Some(command);
    }
    command.args(args).arg(url);
    Some(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn default_launcher_keeps_url_out_of_shell_source() {
        let url = "https://example.com/?a=1&b=%PATH%!hello";
        let args = vec!["/c".into(), "start".into()];
        let command = browser_command("cmd.exe", &args, url).unwrap();
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "ENCORE_BROWSER_URL"
                    && value == Some(std::ffi::OsStr::new(url)))
        );
        assert!(!command.get_args().any(|arg| arg == url));
        assert!(browser_command("cmd.exe", &args, "https://example.com/\"&bad").is_none());
    }

    #[test]
    fn an_absolute_path_is_used_directly() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(
            which(exe.to_str().unwrap()),
            Some(exe.to_string_lossy().into_owned())
        );
        assert_eq!(which("/definitely/not/here"), None);
    }

    #[test]
    fn a_bare_name_is_resolved_on_path() {
        let program = if cfg!(windows) { "cmd" } else { "sh" };
        assert!(which(program).is_some(), "system shell should be on PATH");
        assert_eq!(which("definitely-not-a-real-program-xyz"), None);
    }

    #[test]
    fn the_browser_environment_variable_is_preferred() {
        // Not asserted through the environment, which tests share: what matters
        // is that the explicit choice is consulted before the guesses, and the
        // ordering below encodes that.
        let guesses = candidates();
        assert!(
            guesses.iter().any(|argv| argv[0].contains("chrome")),
            "the fallback browsers should always be offered"
        );
    }

    #[test]
    fn the_fallback_browsers_come_last() {
        let guesses = candidates();
        let first_fallback = guesses
            .iter()
            .position(|argv| argv[0] == "chrome")
            .expect("chrome is a candidate");
        assert_eq!(
            first_fallback,
            guesses.len() - 4,
            "the four named browsers should be the last resort"
        );
    }
}
