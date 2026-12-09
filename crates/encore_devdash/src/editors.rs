//! Detecting and launching the developer's external editor.
//!
//! A pragmatic port of the v1 daemon's `pkg/editors`: rather than the v1
//! package's exhaustive per-OS bundle/registry scanning, this detects the common
//! GUI editors that ship a CLI launcher on `PATH` (the launcher returns
//! immediately, signalling the already-running app), and launches one at a
//! file/line/column. Editor display names match the v1 daemon's `EditorName`s so
//! the dashboard's "open in editor" picker is compatible.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// How an editor's CLI launcher takes a file and an optional line/column.
#[derive(Clone, Copy)]
enum Launch {
    /// VS Code family: `-g <file>[:line[:col]]`.
    VscodeGoto,
    /// A single `<file>[:line[:col]]` positional argument (Zed, Sublime Text).
    PathSuffix,
    /// JetBrains family: `--line <line> <file>` (column not supported via CLI).
    JetBrainsLine,
}

/// A known editor: its dashboard display name, the launcher executables to look
/// for on `PATH` (first found wins), and how it takes a file + line/column.
struct Spec {
    name: &'static str,
    commands: &'static [&'static str],
    launch: Launch,
}

/// The editors we detect and can launch. Ordered roughly by popularity; names
/// match the v1 daemon's `EditorName`s where they overlap.
const EDITORS: &[Spec] = &[
    Spec {
        name: "VSCode",
        commands: &["code"],
        launch: Launch::VscodeGoto,
    },
    Spec {
        name: "VSCode (Insiders)",
        commands: &["code-insiders"],
        launch: Launch::VscodeGoto,
    },
    Spec {
        name: "VSCodium",
        commands: &["codium"],
        launch: Launch::VscodeGoto,
    },
    Spec {
        name: "Cursor",
        commands: &["cursor"],
        launch: Launch::VscodeGoto,
    },
    Spec {
        name: "Windsurf",
        commands: &["windsurf"],
        launch: Launch::VscodeGoto,
    },
    Spec {
        name: "Zed",
        commands: &["zed"],
        launch: Launch::PathSuffix,
    },
    Spec {
        name: "Sublime Text",
        commands: &["subl"],
        launch: Launch::PathSuffix,
    },
    Spec {
        name: "GoLand",
        commands: &["goland"],
        launch: Launch::JetBrainsLine,
    },
    Spec {
        name: "IntelliJ",
        commands: &["idea"],
        launch: Launch::JetBrainsLine,
    },
    Spec {
        name: "PyCharm",
        commands: &["pycharm"],
        launch: Launch::JetBrainsLine,
    },
    Spec {
        name: "WebStorm",
        commands: &["webstorm"],
        launch: Launch::JetBrainsLine,
    },
    Spec {
        name: "RubyMine",
        commands: &["rubymine"],
        launch: Launch::JetBrainsLine,
    },
    Spec {
        name: "CLion",
        commands: &["clion"],
        launch: Launch::JetBrainsLine,
    },
    Spec {
        name: "PhpStorm",
        commands: &["phpstorm"],
        launch: Launch::JetBrainsLine,
    },
    Spec {
        name: "Rider",
        commands: &["rider"],
        launch: Launch::JetBrainsLine,
    },
];

/// The display names of editors detected on this machine (a launcher resolvable
/// on `PATH`), in the table's order.
pub fn list() -> Vec<String> {
    EDITORS
        .iter()
        .filter(|spec| resolve(spec).is_some())
        .map(|spec| spec.name.to_string())
        .collect()
}

/// Opens `file` (an absolute path) in the editor with the given display name,
/// positioning the cursor at `line`/`col` when supported (1-based; 0 means
/// unspecified). It returns once the launcher has started, without waiting for
/// it to exit.
pub fn open(editor: &str, file: &Path, line: u32, col: u32) -> anyhow::Result<()> {
    let spec = EDITORS
        .iter()
        .find(|s| s.name == editor)
        .ok_or_else(|| anyhow::anyhow!("unknown editor {editor:?}"))?;
    let exe = resolve(spec).ok_or_else(|| anyhow::anyhow!("editor {editor:?} is not installed"))?;

    let mut command = std::process::Command::new(&exe);
    command.args(build_args(spec.launch, file, line, col));
    launch(command).map_err(|e| anyhow::anyhow!("launch {editor}: {e}"))?;
    Ok(())
}

/// Starts `command` and waits for it on a thread of its own, returning that
/// thread. The launcher exits soon after signalling the editor, but on Unix it
/// stays a zombie until it is waited on: without the wait, every editor opened
/// would leave one behind for as long as the daemon runs.
fn launch(mut command: std::process::Command) -> std::io::Result<std::thread::JoinHandle<()>> {
    let mut child = command.spawn()?;
    std::thread::Builder::new()
        .name("editor-launcher".into())
        .spawn(move || {
            let _ = child.wait();
        })
}

/// The first of an editor's candidate launchers found on `PATH`.
fn resolve(spec: &Spec) -> Option<PathBuf> {
    spec.commands.iter().find_map(|cmd| find_on_path(cmd))
}

/// Looks up `cmd` on `PATH`, returning the first executable found. On Windows it
/// also tries the common executable extensions.
fn find_on_path(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exts: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat"]
    } else {
        &[""]
    };
    std::env::split_paths(&path).find_map(|dir| {
        exts.iter().find_map(|ext| {
            let candidate = dir.join(format!("{cmd}{ext}"));
            candidate.is_file().then_some(candidate)
        })
    })
}

/// Builds the launcher arguments for a file + optional line/column.
fn build_args(launch: Launch, file: &Path, line: u32, col: u32) -> Vec<OsString> {
    let file = file.to_string_lossy();
    match launch {
        Launch::VscodeGoto => {
            // `code -g <file>[:line[:col]]`
            let target = location_suffix(&file, line, col);
            vec!["-g".into(), target.into()]
        }
        Launch::PathSuffix => vec![location_suffix(&file, line, col).into()],
        Launch::JetBrainsLine if line > 0 => {
            vec![
                "--line".into(),
                line.to_string().into(),
                file.to_string().into(),
            ]
        }
        Launch::JetBrainsLine => vec![file.to_string().into()],
    }
}

/// Renders `<file>`, `<file>:<line>`, or `<file>:<line>:<col>` depending on which
/// of `line`/`col` are specified (non-zero).
fn location_suffix(file: &str, line: u32, col: u32) -> String {
    match (line, col) {
        (0, _) => file.to_string(),
        (line, 0) => format!("{file}:{line}"),
        (line, col) => format!("{file}:{line}:{col}"),
    }
}

/// Returns `file` as a relative path if it is local to the app root — relative
/// and not escaping via `..` (mirrors Go's `filepath.IsLocal`). Returns `None`
/// for absolute paths or ones that climb above the root.
pub fn local_path(file: &str) -> Option<PathBuf> {
    let path = Path::new(file);
    let mut depth: i32 = 0;
    for component in path.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            // RootDir / Prefix → absolute, not local.
            _ => return None,
        }
    }
    Some(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn location_suffix_includes_only_specified_parts() {
        assert_eq!(location_suffix("a.go", 0, 0), "a.go");
        assert_eq!(location_suffix("a.go", 12, 0), "a.go:12");
        assert_eq!(location_suffix("a.go", 12, 3), "a.go:12:3");
    }

    #[test]
    fn vscode_args_use_goto_flag() {
        let args = build_args(Launch::VscodeGoto, Path::new("/app/a.go"), 5, 2);
        assert_eq!(
            args,
            vec![OsString::from("-g"), OsString::from("/app/a.go:5:2")]
        );
    }

    #[test]
    fn jetbrains_args_use_line_flag_when_set() {
        assert_eq!(
            build_args(Launch::JetBrainsLine, Path::new("/app/a.go"), 5, 2),
            vec![
                OsString::from("--line"),
                OsString::from("5"),
                OsString::from("/app/a.go")
            ]
        );
        assert_eq!(
            build_args(Launch::JetBrainsLine, Path::new("/app/a.go"), 0, 0),
            vec![OsString::from("/app/a.go")]
        );
    }

    #[test]
    fn open_rejects_unknown_editor() {
        assert!(open("NoSuchEditor", Path::new("/app/a.go"), 1, 1).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn launch_waits_for_the_launcher() {
        let waiter = launch(std::process::Command::new("true")).expect("launch true");
        // The thread ends only once the launcher has been waited on, which is
        // what removes it from the process table.
        waiter.join().expect("waiter thread");
    }

    #[test]
    fn launch_reports_a_launcher_that_cannot_start() {
        let missing = std::process::Command::new("/nonexistent/editor-launcher");
        assert!(launch(missing).is_err());
    }
}
