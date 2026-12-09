//! Python package-manager detection, shared by the build/run/test strategies.
//!
//! Python has no single toolchain: which one manages a service's environment is
//! inferred from the lockfile present in its root directory, and commands are
//! run *through* that tool (`uv run`, `poetry run`, …) so they resolve the same
//! environment the developer's own tooling does. An explicit `custom` strategy
//! in `encore.service.json` remains the escape hatch for anything else.
//!
//! `uv run` also installs what the lockfile says before it runs anything. A
//! service's process is started without that ([`PythonTool::entry_command`]),
//! after a step of its own that does it ([`PythonTool::sync_command`]): the
//! install is then the service being built, not its process starting.

use std::path::Path;

/// A Python package manager, inferred from a service's lockfile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PythonTool {
    /// `uv.lock`.
    Uv,
    /// `poetry.lock`.
    Poetry,
    /// `Pipfile.lock` (or a `Pipfile` that hasn't been locked yet).
    Pipenv,
    /// `pdm.lock`.
    Pdm,
    /// No recognized lockfile: plain `python3`, with dependencies expected to
    /// be importable already (e.g. a `requirements.txt`-managed environment).
    Plain,
}

impl PythonTool {
    /// Infers the package manager from the lockfiles in `root_dir`.
    pub(crate) fn detect(root_dir: &Path) -> Self {
        let exists = |name: &str| root_dir.join(name).exists();
        if exists("uv.lock") {
            Self::Uv
        } else if exists("poetry.lock") {
            Self::Poetry
        } else if exists("Pipfile.lock") || exists("Pipfile") {
            Self::Pipenv
        } else if exists("pdm.lock") {
            Self::Pdm
        } else {
            Self::Plain
        }
    }

    /// The tool's name, for status messages.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Uv => "uv",
            Self::Poetry => "poetry",
            Self::Pipenv => "pipenv",
            Self::Pdm => "pdm",
            Self::Plain => "python3",
        }
    }

    /// The command that brings the tool's environment up to date with the
    /// service's dependencies, run to completion before
    /// [`entry_command`](Self::entry_command). Empty for a tool whose `run`
    /// installs nothing, which has nothing to do first.
    ///
    /// For uv it is what `uv run` does before it runs: installing what the
    /// lockfile says and leaving what else is in the environment
    /// (`--inexact`), saying nothing unless it fails.
    pub(crate) fn sync_command(self) -> Vec<String> {
        let cmd: &[&str] = match self {
            Self::Uv => &["uv", "sync", "--inexact", "--quiet"],
            Self::Poetry | Self::Pipenv | Self::Pdm | Self::Plain => &[],
        };
        cmd.iter().map(|s| s.to_string()).collect()
    }

    /// The command that runs the Python script at `script` (relative to the
    /// service root) inside the tool's environment, as it is: see
    /// [`sync_command`](Self::sync_command).
    pub(crate) fn script_command(self, script: &str) -> Vec<String> {
        let cmd: &[&str] = match self {
            Self::Uv => &["uv", "run", "--no-sync", script],
            Self::Poetry => &["poetry", "run", "python", script],
            Self::Pipenv => &["pipenv", "run", "python", script],
            Self::Pdm => &["pdm", "run", "python", script],
            Self::Plain => &["python3", script],
        };
        cmd.iter().map(|s| s.to_string()).collect()
    }

    /// The command that runs `entry` inside the tool's environment, as it is
    /// (see [`sync_command`](Self::sync_command)): a script relative to the
    /// service root, or `-m module` to run a module.
    pub(crate) fn entry_command(self, entry: &str) -> Vec<String> {
        let module = entry
            .strip_prefix("-m")
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .map(str::trim);
        let Some(module) = module else {
            return self.script_command(entry);
        };
        let python: &[&str] = match self {
            Self::Uv => &["uv", "run", "--no-sync", "python"],
            Self::Poetry => &["poetry", "run", "python"],
            Self::Pipenv => &["pipenv", "run", "python"],
            Self::Pdm => &["pdm", "run", "python"],
            Self::Plain => &["python3"],
        };
        python
            .iter()
            .copied()
            .chain(["-m", module])
            .map(str::to_string)
            .collect()
    }

    /// The command that runs `pytest` inside the tool's environment.
    pub(crate) fn pytest_command(self) -> Vec<String> {
        let cmd: &[&str] = match self {
            Self::Uv => &["uv", "run", "python"],
            Self::Poetry => &["poetry", "run", "python"],
            Self::Pipenv => &["pipenv", "run", "python"],
            Self::Pdm => &["pdm", "run", "python"],
            Self::Plain => &["python3"],
        };
        cmd.iter()
            .copied()
            .chain(["-c", include_str!("test/python_runner.py")])
            .map(str::to_string)
            .collect()
    }
}

/// Detects a conventional service entrypoint in `root_dir`: `main.py`, then
/// `app.py`. `None` when neither exists (the run strategy then falls back to
/// the serve-stub).
pub(crate) fn detect_entrypoint(root_dir: &Path) -> Option<String> {
    ["main.py", "app.py"]
        .into_iter()
        .find(|c| root_dir.join(c).exists())
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn detects_tool_from_lockfile() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(PythonTool::detect(dir), PythonTool::Plain);

        fs::write(dir.join("pdm.lock"), "").unwrap();
        assert_eq!(PythonTool::detect(dir), PythonTool::Pdm);
        fs::write(dir.join("Pipfile"), "").unwrap();
        assert_eq!(PythonTool::detect(dir), PythonTool::Pipenv);
        fs::write(dir.join("poetry.lock"), "").unwrap();
        assert_eq!(PythonTool::detect(dir), PythonTool::Poetry);
        // uv wins over everything else.
        fs::write(dir.join("uv.lock"), "").unwrap();
        assert_eq!(PythonTool::detect(dir), PythonTool::Uv);
    }

    #[test]
    fn builds_commands() {
        assert_eq!(
            PythonTool::Uv.script_command("main.py"),
            vec!["uv", "run", "--no-sync", "main.py"]
        );
        assert_eq!(
            PythonTool::Uv.entry_command("-m app.server"),
            vec!["uv", "run", "--no-sync", "python", "-m", "app.server"]
        );
        // uv installs first, in a step of its own; the others' `run` never
        // installed anything.
        assert_eq!(
            PythonTool::Uv.sync_command(),
            vec!["uv", "sync", "--inexact", "--quiet"]
        );
        assert!(PythonTool::Poetry.sync_command().is_empty());
        assert!(PythonTool::Plain.sync_command().is_empty());
        assert_eq!(
            PythonTool::Poetry.script_command("main.py"),
            vec!["poetry", "run", "python", "main.py"]
        );
        assert_eq!(
            PythonTool::Plain.pytest_command(),
            vec!["python3", "-c", include_str!("test/python_runner.py")]
        );
    }

    #[test]
    fn missing_pytest_only_passes_an_empty_default_suite() {
        let dir = tempfile::tempdir().unwrap();
        let reports = dir.path().join("reports");
        fs::create_dir(&reports).unwrap();
        let run = |args: &[&str]| {
            let command = PythonTool::Plain.pytest_command();
            std::process::Command::new(&command[0])
                .args(["-E", "-S"])
                .args(&command[1..])
                .args(args)
                .current_dir(dir.path())
                .env("ENCORE_TEST_REPORT_DIR", &reports)
                .env_remove("PYTEST_ADDOPTS")
                .env_remove("PYTEST_PLUGINS")
                .output()
                .unwrap()
        };
        let junit = format!("--junitxml={}", reports.join("junit.xml").display());
        let args = [junit.as_str(), "-o", "junit_suite_name=service"];
        assert!(run(&args).status.success());
        assert!(!run(&["validation.py"]).status.success());
        fs::create_dir(dir.path().join("tests")).unwrap();
        fs::write(dir.path().join("tests/test_service.py"), "").unwrap();
        let result = run(&args);
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("add pytest"));
        fs::remove_file(dir.path().join("tests/test_service.py")).unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.pytest.ini_options]\npython_files = ['spec_*.py']\n",
        )
        .unwrap();
        assert!(!run(&args).status.success());
    }

    #[test]
    fn pytest_wrapper_preserves_other_exit_codes_and_arguments() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("pytest.py"),
            "class ExitCode:\n    NO_TESTS_COLLECTED = 5\ndef main(args):\n    return int(args[0])\n").unwrap();
        for code in 0..=6 {
            let command = PythonTool::Plain.pytest_command();
            let status = std::process::Command::new(&command[0])
                .arg("-S") // Isolate the fixture from installed pytest/plugins.
                .args(&command[1..])
                .arg(code.to_string())
                .current_dir(dir.path())
                .env_remove("ENCORE_TEST_REPORT_DIR")
                .env_remove("ENCORE_TEST_COVERAGE")
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(if code == 5 { 0 } else { code }));
        }
    }

    #[test]
    fn pytest_wrapper_loads_encore_s_plugin_where_the_sdk_is() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("pytest.py"),
            "import json\nclass ExitCode:\n    NO_TESTS_COLLECTED = 5\n\
             def main(args):\n    open('args.json', 'w').write(json.dumps(args))\n    return 0\n",
        )
        .unwrap();
        let args = |dir: &std::path::Path| {
            let command = PythonTool::Plain.pytest_command();
            let status = std::process::Command::new(&command[0])
                .arg("-S")
                .args(&command[1..])
                .arg("-q")
                .current_dir(dir)
                .env_remove("ENCORE_TEST_REPORT_DIR")
                .env_remove("ENCORE_TEST_COVERAGE")
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(0));
            fs::read_to_string(dir.join("args.json")).unwrap()
        };
        // No SDK: pytest gets what it was given, and nothing it can't load.
        assert_eq!(args(dir.path()), r#"["-q"]"#);
        // With it: the plugin, ahead of what it was given.
        fs::create_dir_all(dir.path().join("encore/testing")).unwrap();
        fs::write(dir.path().join("encore/__init__.py"), "").unwrap();
        fs::write(dir.path().join("encore/testing/pytest_plugin.py"), "").unwrap();
        assert_eq!(
            args(dir.path()),
            r#"["-p", "encore.testing.pytest_plugin", "-q"]"#
        );
    }

    #[test]
    fn pytest_wrapper_writes_coverage_where_reporting_says() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("pytest.py"),
            "class ExitCode:\n    NO_TESTS_COLLECTED = 5\ndef main(args):\n    return int(args[0])\n",
        )
        .unwrap();
        // Records the options it is given, and fails to report as
        // FAKE_COVERAGE_FAIL says, after writing part of the report.
        let fake_coverage = r#"import json, os
FAIL = os.environ.get("FAKE_COVERAGE_FAIL", "")
class NoDataError(Exception):
    pass
class Coverage:
    def __init__(self, data_file=None):
        self.options = {}
    def get_option(self, name):
        return self.options.get(name)
    def set_option(self, name, value):
        self.options[name] = value
        with open("options.json", "w") as f:
            json.dump(self.options, f)
    def start(self):
        pass
    def stop(self):
        pass
    def lcov_report(self, outfile):
        with open(outfile, "w", newline="") as f:
            f.write("SF:a.py\n" if FAIL else "SF:a.py\nend_of_record\n")
        if FAIL == "nodata":
            raise NoDataError("No data to report.")
        if FAIL:
            raise RuntimeError(FAIL)
"#;
        let reports = dir.path().join("reports");
        // Run in the directory's real path, as the daemon runs a service's
        // tests: the source measured is Python's working directory as given,
        // which on Windows keeps a temporary directory's short `RUNNER~1`
        // spelling.
        let cwd = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let run = |coverage: bool, fail: &str, pytest_code: i32| {
            let _ = fs::remove_dir_all(&reports);
            fs::create_dir(&reports).unwrap();
            let command = PythonTool::Plain.pytest_command();
            let mut cmd = std::process::Command::new(&command[0]);
            cmd.arg("-S")
                .args(&command[1..])
                .arg(pytest_code.to_string())
                .current_dir(&cwd)
                .env("ENCORE_TEST_REPORT_DIR", &reports)
                .env("FAKE_COVERAGE_FAIL", fail)
                .env_remove("ENCORE_TEST_COVERAGE");
            if coverage {
                cmd.env("ENCORE_TEST_COVERAGE", "1");
            }
            cmd.status().unwrap().code()
        };
        let note = || fs::read_to_string(reports.join("coverage-unavailable.txt")).ok();
        fs::write(dir.path().join("coverage.py"), fake_coverage).unwrap();

        // Coverage not asked for: none, and no word of it.
        assert_eq!(run(false, "", 0), Some(0));
        assert_eq!(fs::read_dir(&reports).unwrap().count(), 0);

        assert_eq!(run(true, "", 0), Some(0));
        assert_eq!(
            fs::read_to_string(reports.join("coverage.lcov")).unwrap(),
            "SF:a.py\nend_of_record\n"
        );
        // Without configuration of its own, the service is measured, but not
        // its tests or an environment inside it.
        let options: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.path().join("options.json")).unwrap()).unwrap();
        assert_eq!(options["run:source"], serde_json::json!([cwd]));
        let omit = options["run:omit"].as_array().unwrap();
        assert!(omit.contains(&"*/tests/*".into()) && omit.contains(&"*/.venv/*".into()));

        // A failure costs the coverage, partial report and all, not pytest's
        // result.
        assert_eq!(run(true, "disk full", 3), Some(3));
        assert!(!reports.join("coverage.lcov").exists());
        assert!(note().unwrap().contains("wrote no coverage: disk full"));
        // Nothing measured ran: no report, and nothing to explain.
        assert_eq!(run(true, "nodata", 0), Some(0));
        assert!(!reports.join("coverage.lcov").exists());
        assert_eq!(note(), None);

        fs::remove_file(dir.path().join("coverage.py")).unwrap();
        assert_eq!(run(true, "", 0), Some(0));
        assert!(!reports.join("coverage.lcov").exists());
        assert!(note().unwrap().contains("coverage.py is not installed"));
    }

    #[test]
    fn detects_entrypoint() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(detect_entrypoint(dir), None);
        fs::write(dir.join("app.py"), "").unwrap();
        assert_eq!(detect_entrypoint(dir), Some("app.py".to_string()));
        // main.py takes precedence.
        fs::write(dir.join("main.py"), "").unwrap();
        assert_eq!(detect_entrypoint(dir), Some("main.py".to_string()));
    }
}
