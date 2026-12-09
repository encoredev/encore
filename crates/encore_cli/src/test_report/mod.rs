//! `encore test --report-dir`: the tests' results, in files other tools read.
//!
//! The daemon's test strategies make each service's runner write its results
//! into a directory of its own under the report directory, and say which files
//! those will be (`daemon::test::strategy::TestOutputs`). Once the tests have
//! run, this module writes what spans the services: `manifest.json`, which
//! says what each service's run left behind, and with `--coverage` the merged
//! `coverage.lcov` (see [`lcov`]). A strategy that cannot say which files
//! its runner writes has them found after the run (see [`gather`]). See
//! `DESIGN.md` here.

mod gather;
pub(crate) mod go;
mod gocover;
mod gotest;
mod junit;
mod lcov;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::daemon::test::strategy::{REPORT_DIR_ENV, TestTarget};

/// What `encore test` writes at the top of the report directory.
const MANIFEST_FILE: &str = "manifest.json";
const COVERAGE_FILE: &str = "coverage.lcov";

/// What a runner asked for coverage leaves in its service's directory when it
/// cannot measure any, saying why (`python_runner.py` writes it too, by this
/// name): the manifest carries the reason, so a reader can tell "not set up"
/// from "nothing ran".
pub(crate) const COVERAGE_UNAVAILABLE_FILE: &str = "coverage-unavailable.txt";

/// The manifest's format version, raised for a change a reader must know of.
const MANIFEST_VERSION: u32 = 1;

/// What `encore test --report-dir` was asked for.
#[derive(Debug, Clone)]
pub(crate) struct ReportArgs {
    /// The report directory, absolute.
    pub dir: PathBuf,
    pub coverage: bool,
}

impl ReportArgs {
    /// `dir` made absolute against the current directory: the services' test
    /// commands run in directories of their own.
    pub fn new(dir: &Path, coverage: bool) -> anyhow::Result<Self> {
        let dir = std::path::absolute(dir)
            .with_context(|| format!("resolve the report directory {}", dir.display()))?;
        Ok(Self { dir, coverage })
    }
}

/// The file that marks a service's directory as one `encore test` made, and
/// so may clear.
const OWNED_MARKER: &str = ".encore-test-report";

/// Clears out what a previous run left for these targets, so that no stale
/// result is read as this run's: each service's own directory (which the
/// strategies want empty and in place), and the files spanning the services.
/// Anything else in the report directory is left alone.
///
/// A service's directory is cleared only when it is empty or a previous run
/// marked it as its own ([`OWNED_MARKER`]): the report directory is the
/// user's to name, and `--report-dir .` in an app whose service `users` lives
/// in `users/` must not delete the service. Every directory is checked before
/// anything is removed.
pub(crate) fn prepare(args: &ReportArgs, targets: &[TestTarget]) -> anyhow::Result<()> {
    let dirs: Vec<&Path> = targets
        .iter()
        .filter_map(|t| t.reports.as_ref())
        .map(|reports| reports.dir.as_path())
        .collect();
    for dir in &dirs {
        ensure_clearable(dir)?;
    }
    for name in [MANIFEST_FILE, COVERAGE_FILE] {
        remove_file(&args.dir.join(name))?;
    }
    for dir in dirs {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("clear {}", dir.display())),
        }
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        mark(dir).with_context(|| format!("mark {}", dir.display()))?;
    }
    Ok(())
}

/// Marks `dir` as `encore test`'s own ([`OWNED_MARKER`]).
fn mark(dir: &Path) -> std::io::Result<()> {
    std::fs::write(
        dir.join(OWNED_MARKER),
        "Test results written by `encore test --report-dir`, which clears this directory on its next run.\n",
    )
}

/// Fails unless `dir` is missing, empty, or marked as `encore test`'s own.
fn ensure_clearable(dir: &Path) -> anyhow::Result<()> {
    let mut entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
    };
    if entries.next().is_none() || dir.join(OWNED_MARKER).is_file() {
        return Ok(());
    }
    anyhow::bail!(
        "{} already exists and was not created by `encore test`, so it was not cleared; choose \
         another `--report-dir` or remove it",
        dir.display()
    )
}

fn remove_file(path: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

/// `manifest.json`: what each service's run left in the report directory.
/// Paths in it are relative to the report directory, `/`-separated.
#[derive(Debug, serde::Serialize)]
struct Manifest {
    version: u32,
    /// The merged coverage of every service, when coverage was measured and
    /// any service's runner reported some.
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<String>,
    services: Vec<ServiceResult>,
}

#[derive(Debug, serde::Serialize)]
struct ServiceResult {
    name: String,
    /// The language of its test strategy: go, rust, python, typescript,
    /// script or custom.
    language: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner: Option<String>,
    /// Where its tests ran, absolute.
    root_dir: PathBuf,
    /// Its test command's exit code; 0 when the tests passed.
    exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    junit: Option<String>,
    /// The service's own coverage, as its runner wrote it.
    #[serde(skip_serializing_if = "Option::is_none")]
    lcov: Option<String>,
    /// Why the service has no coverage, when coverage was asked for and it
    /// has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage_unavailable: Option<String>,
}

/// Writes the manifest and the merged coverage for a run whose test commands
/// exited with `exit_codes` (by service), and says on stderr what was written.
/// A service the strategies cannot report on yet is named, rather than left
/// out silently.
///
/// Coverage that cannot be read or written costs only the coverage: the
/// manifest is still written, saying so. The error returned is the manifest's
/// own, and the caller warns of it rather than failing the run: the tests'
/// result is their commands' exit codes, whatever became of the reports.
pub(crate) fn finish(
    args: &ReportArgs,
    targets: &[TestTarget],
    exit_codes: &BTreeMap<String, i32>,
) -> anyhow::Result<()> {
    let mut coverage = lcov::Coverage::default();
    let mut services = Vec::new();
    for target in targets {
        let outputs = target.reports.as_ref().map(|r| &r.outputs);
        if let Some(reports) = &target.reports {
            // A runner may clear the directory it writes to (Vitest clears its
            // coverage directory), and the next run clears only a marked one.
            if reports.dir.is_dir() && !reports.dir.join(OWNED_MARKER).exists() {
                let _ = mark(&reports.dir);
            }
        }
        let existing = |path: Option<&PathBuf>| path.filter(|p| p.is_file()).cloned();
        let (junit, lcov) = match target.reports.as_ref().filter(|r| r.outputs.search) {
            Some(r) => (
                r.outputs
                    .junit
                    .as_deref()
                    .and_then(|dest| gather::junit_report(&r.dir, dest, &target.service)),
                r.outputs
                    .lcov
                    .as_deref()
                    .and_then(|dest| gather::lcov_report(&r.dir, dest, &target.root_dir)),
            ),
            None => (
                existing(outputs.and_then(|o| o.junit.as_ref())),
                existing(outputs.and_then(|o| o.lcov.as_ref())),
            ),
        };
        // A runner that says its coverage failed may have left part of a
        // report behind: what it says wins.
        let noted = noted_coverage_unavailable(target);
        let lcov = lcov.filter(|_| noted.is_none());
        match outputs {
            Some(o) if !o.runner.is_empty() => {
                if junit.is_none() && o.search {
                    eprintln!(
                        "==> {}: {} did not write a JUnit report to ${REPORT_DIR_ENV}",
                        target.service, o.runner
                    );
                } else if junit.is_none() && o.junit.is_some() {
                    eprintln!(
                        "==> {}: {} did not write a test report",
                        target.service, o.runner
                    );
                }
            }
            _ => eprintln!(
                "==> {}: no test report (reporting is not supported for {} services yet)",
                target.service, target.language
            ),
        }
        let mut unreadable = None;
        let lcov = lcov.filter(|path| match std::fs::read(path) {
            Ok(data) => {
                // A byte that is not UTF-8 mangles the record it is in, not
                // the service's coverage.
                coverage.add(&String::from_utf8_lossy(&data), &target.root_dir);
                true
            }
            Err(err) => {
                unreadable = Some(format!("reading {} failed: {err}", path.display()));
                false
            }
        });
        let coverage_unavailable = (args.coverage && lcov.is_none()).then(|| {
            let reason = unreadable
                .or(noted)
                .unwrap_or_else(|| coverage_unavailable(target));
            eprintln!("==> {}: no coverage: {reason}", target.service);
            reason
        });
        services.push(ServiceResult {
            name: target.service.clone(),
            language: target.language.clone(),
            runner: outputs.map(|o| o.runner.clone()).filter(|r| !r.is_empty()),
            root_dir: target.root_dir.clone(),
            exit_code: exit_codes.get(&target.service).copied().unwrap_or(1),
            junit: junit.map(|p| relative(&args.dir, &p)),
            lcov: lcov.map(|p| relative(&args.dir, &p)),
            coverage_unavailable,
        });
    }

    let mut manifest = Manifest {
        version: MANIFEST_VERSION,
        coverage: None,
        services,
    };
    if args.coverage {
        if coverage.is_empty() {
            eprintln!("==> coverage: no coverage data was recorded");
        } else {
            let path = args.dir.join(COVERAGE_FILE);
            let mut out = Vec::new();
            coverage.write(&mut out).expect("writing to memory");
            match std::fs::write(&path, out) {
                Ok(()) => {
                    manifest.coverage = Some(COVERAGE_FILE.to_string());
                    let totals = coverage.totals();
                    eprintln!(
                        "==> coverage: {:.1}% of {} lines in {} files",
                        totals.percent(),
                        totals.lines,
                        totals.files
                    );
                }
                Err(err) => eprintln!("==> coverage: writing {} failed: {err}", path.display()),
            }
        }
    }

    std::fs::create_dir_all(&args.dir).with_context(|| format!("create {}", args.dir.display()))?;
    let path = args.dir.join(MANIFEST_FILE);
    let mut json = serde_json::to_vec_pretty(&manifest).expect("the manifest serializes");
    json.push(b'\n');
    std::fs::write(&path, json).with_context(|| format!("write {}", path.display()))?;
    eprintln!("==> test reports written to {}", args.dir.display());
    Ok(())
}

/// Why `target`'s runner says it has no coverage
/// ([`COVERAGE_UNAVAILABLE_FILE`]), when it says.
fn noted_coverage_unavailable(target: &TestTarget) -> Option<String> {
    let reports = target.reports.as_ref()?;
    std::fs::read_to_string(reports.dir.join(COVERAGE_UNAVAILABLE_FILE))
        .ok()
        .map(|reason| reason.trim().to_string())
        .filter(|reason| !reason.is_empty())
}

/// Why `target` has no coverage when its runner did not say: that it wrote
/// none, or that its strategy cannot measure coverage at all.
fn coverage_unavailable(target: &TestTarget) -> String {
    match target.reports.as_ref().filter(|r| r.outputs.lcov.is_some()) {
        Some(reports) if reports.outputs.search => format!(
            "{} did not write lcov coverage to ${REPORT_DIR_ENV}",
            reports.outputs.runner
        ),
        Some(reports) => format!("{} did not write coverage", reports.outputs.runner),
        None => format!(
            "coverage is not supported for {} services yet",
            target.language
        ),
    }
}

/// Records why a runner asked for coverage at `lcov` could not write it, for
/// [`coverage_unavailable`] to read.
pub(crate) fn note_coverage_unavailable(lcov: &Path, reason: &str) -> std::io::Result<()> {
    let dir = lcov.parent().unwrap_or(Path::new("."));
    std::fs::write(dir.join(COVERAGE_UNAVAILABLE_FILE), format!("{reason}\n"))
}

/// `path` relative to `dir`, `/`-separated; a path outside it stays as it is.
fn relative(dir: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(dir).unwrap_or(path);
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::test::strategy::{TargetReports, TestOutputs};

    fn target(dir: &Path, service: &str, language: &str, outputs: TestOutputs) -> TestTarget {
        TestTarget {
            service: service.to_string(),
            suite: false,
            root_dir: dir.join("src").join(service),
            command: vec!["true".to_string()],
            env: BTreeMap::new(),
            language: language.to_string(),
            reports: Some(TargetReports {
                dir: dir.join("reports").join(service),
                outputs,
            }),
            hooks: Default::default(),
            failed: None,
            recursive: None,
        }
    }

    fn read_manifest(args: &ReportArgs) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(args.dir.join(MANIFEST_FILE)).unwrap()).unwrap()
    }

    #[test]
    fn writes_the_manifest_and_merged_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let args = ReportArgs {
            dir: dir.join("reports"),
            coverage: true,
        };
        let svc = |name: &str| dir.join("reports").join(name);
        let targets = [
            target(
                dir,
                "users",
                "python",
                TestOutputs {
                    runner: "pytest".to_string(),
                    junit: Some(svc("users").join("junit.xml")),
                    lcov: Some(svc("users").join("coverage.lcov")),
                    ..Default::default()
                },
            ),
            // Its runner crashed before writing anything.
            target(
                dir,
                "billing",
                "python",
                TestOutputs {
                    runner: "pytest".to_string(),
                    junit: Some(svc("billing").join("junit.xml")),
                    lcov: Some(svc("billing").join("coverage.lcov")),
                    ..Default::default()
                },
            ),
            // A strategy that cannot report.
            target(dir, "web", "rust", TestOutputs::default()),
        ];

        // A previous run's results, which must not be taken for this one's.
        prepare(&args, &targets).unwrap();
        std::fs::write(svc("billing").join("junit.xml"), "stale").unwrap();
        std::fs::write(args.dir.join(COVERAGE_FILE), "stale").unwrap();
        prepare(&args, &targets).unwrap();
        assert!(svc("users").is_dir());
        assert!(!svc("billing").join("junit.xml").exists());
        assert!(!args.dir.join(COVERAGE_FILE).exists());

        std::fs::write(svc("users").join("junit.xml"), "<testsuites/>").unwrap();
        std::fs::write(
            svc("users").join("coverage.lcov"),
            "SF:app.py\nDA:1,1\nDA:2,0\nend_of_record\n",
        )
        .unwrap();
        let codes = BTreeMap::from([
            ("users".to_string(), 0),
            ("billing".to_string(), 2),
            ("web".to_string(), 0),
        ]);
        finish(&args, &targets, &codes).unwrap();

        let root = |name: &str| dir.join("src").join(name);
        assert_eq!(
            read_manifest(&args),
            serde_json::json!({
                "version": 1,
                "coverage": "coverage.lcov",
                "services": [
                    {"name": "users", "language": "python", "runner": "pytest", "root_dir": root("users"), "exit_code": 0, "junit": "users/junit.xml", "lcov": "users/coverage.lcov"},
                    {"name": "billing", "language": "python", "runner": "pytest", "root_dir": root("billing"), "exit_code": 2, "coverage_unavailable": "pytest did not write coverage"},
                    {"name": "web", "language": "rust", "root_dir": root("web"), "exit_code": 0, "coverage_unavailable": "coverage is not supported for rust services yet"},
                ],
            })
        );
        let merged = std::fs::read_to_string(args.dir.join(COVERAGE_FILE)).unwrap();
        assert_eq!(
            merged,
            format!(
                "SF:{}\nDA:1,1\nDA:2,0\nLF:2\nLH:1\nend_of_record\n",
                root("users").join("app.py").display()
            )
        );
    }

    #[test]
    fn clears_only_directories_it_made() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // `--report-dir .` at the app root: the service's report directory is
        // its source directory.
        let args = ReportArgs {
            dir: dir.join("reports"),
            coverage: false,
        };
        let targets = [
            target(dir, "marked", "rust", TestOutputs::default()),
            target(dir, "users", "rust", TestOutputs::default()),
        ];
        let stale = args.dir.join("marked").join("junit.xml");
        prepare(&args, &targets[..1]).unwrap();
        std::fs::write(&stale, "a previous run's").unwrap();
        let sources = args.dir.join("users");
        std::fs::create_dir_all(&sources).unwrap();
        std::fs::write(sources.join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(args.dir.join(MANIFEST_FILE), "previous").unwrap();

        let err = prepare(&args, &targets).unwrap_err().to_string();
        assert!(err.contains("not created by `encore test`"), "{err}");
        assert!(sources.join("main.rs").exists());
        // Nothing was removed, not even what it may clear.
        assert!(stale.exists());
        assert!(args.dir.join(MANIFEST_FILE).exists());

        std::fs::remove_file(sources.join("main.rs")).unwrap();
        prepare(&args, &targets).unwrap();
        assert!(!stale.exists());
        assert!(sources.join(OWNED_MARKER).is_file());
    }

    #[test]
    fn a_runner_that_says_its_coverage_failed_is_believed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let args = |coverage| ReportArgs {
            dir: dir.join("reports"),
            coverage,
        };
        let lcov = args(true).dir.join("users").join("coverage.lcov");
        let targets = [target(
            dir,
            "users",
            "python",
            TestOutputs {
                runner: "pytest".to_string(),
                junit: None,
                lcov: Some(lcov.clone()),
                ..Default::default()
            },
        )];
        prepare(&args(true), &targets).unwrap();
        // It failed partway through writing the report.
        std::fs::write(&lcov, "SF:app.py\nDA:1,1\n").unwrap();
        note_coverage_unavailable(&lcov, "coverage.py wrote no coverage: disk full").unwrap();
        let codes = BTreeMap::from([("users".to_string(), 0)]);

        finish(&args(true), &targets, &codes).unwrap();
        let manifest = read_manifest(&args(true));
        let service = &manifest["services"][0];
        assert!(service.get("lcov").is_none());
        assert_eq!(
            service["coverage_unavailable"],
            "coverage.py wrote no coverage: disk full"
        );
        // No service has coverage, so there is none to merge.
        assert!(manifest.get("coverage").is_none());
        assert!(!args(true).dir.join(COVERAGE_FILE).exists());

        // Without coverage asked for, a missing one is no news.
        finish(&args(false), &targets, &codes).unwrap();
        assert!(
            read_manifest(&args(false))["services"][0]
                .get("coverage_unavailable")
                .is_none()
        );
    }

    /// A Python service reporting coverage at `<service>/coverage.lcov`.
    fn python(dir: &Path, args: &ReportArgs, service: &str) -> TestTarget {
        target(
            dir,
            service,
            "python",
            TestOutputs {
                runner: "pytest".to_string(),
                junit: None,
                lcov: Some(args.dir.join(service).join("coverage.lcov")),
                ..Default::default()
            },
        )
    }

    #[test]
    fn a_path_that_is_not_utf8_is_mangled_in_its_own_record_only() {
        let tmp = tempfile::tempdir().unwrap();
        let args = ReportArgs {
            dir: tmp.path().join("reports"),
            coverage: true,
        };
        let targets = [python(tmp.path(), &args, "users")];
        prepare(&args, &targets).unwrap();
        std::fs::write(
            args.dir.join("users").join("coverage.lcov"),
            b"SF:caf\xe9.py\nDA:1,1\nend_of_record\nSF:app.py\nDA:1,1\nDA:2,0\nend_of_record\n",
        )
        .unwrap();

        finish(&args, &targets, &BTreeMap::from([("users".to_string(), 0)])).unwrap();
        let merged = std::fs::read_to_string(args.dir.join(COVERAGE_FILE)).unwrap();
        assert!(merged.contains("caf\u{fffd}.py\nDA:1,1\n"), "{merged}");
        assert!(merged.contains("app.py\nDA:1,1\nDA:2,0\n"), "{merged}");
        assert_eq!(
            read_manifest(&args)["services"][0]["lcov"],
            "users/coverage.lcov"
        );
    }

    #[cfg(unix)]
    #[test]
    fn coverage_it_cannot_read_costs_only_its_service() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let args = ReportArgs {
            dir: tmp.path().join("reports"),
            coverage: true,
        };
        let targets = [
            python(tmp.path(), &args, "users"),
            python(tmp.path(), &args, "billing"),
        ];
        prepare(&args, &targets).unwrap();
        let lcov = |service: &str| args.dir.join(service).join("coverage.lcov");
        std::fs::write(lcov("users"), "SF:app.py\nDA:1,1\nend_of_record\n").unwrap();
        std::fs::write(lcov("billing"), "SF:x.py\nDA:1,1\nend_of_record\n").unwrap();
        std::fs::set_permissions(lcov("billing"), std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(lcov("billing")).is_ok() {
            eprintln!("skipped: running as root, which reads any file");
            return;
        }

        let codes = BTreeMap::from([("users".to_string(), 0), ("billing".to_string(), 0)]);
        finish(&args, &targets, &codes).unwrap();
        let manifest = read_manifest(&args);
        assert_eq!(manifest["coverage"], "coverage.lcov");
        assert_eq!(manifest["services"][0]["lcov"], "users/coverage.lcov");
        let billing = &manifest["services"][1];
        assert!(billing.get("lcov").is_none());
        let reason = billing["coverage_unavailable"].as_str().unwrap();
        assert!(reason.starts_with("reading "), "{reason}");
    }

    #[test]
    fn reports_it_cannot_write_cost_only_themselves() {
        let tmp = tempfile::tempdir().unwrap();
        let args = ReportArgs {
            dir: tmp.path().join("reports"),
            coverage: true,
        };
        let targets = [python(tmp.path(), &args, "users")];
        prepare(&args, &targets).unwrap();
        std::fs::write(
            args.dir.join("users").join("coverage.lcov"),
            "SF:app.py\nDA:1,1\nend_of_record\n",
        )
        .unwrap();
        let codes = BTreeMap::from([("users".to_string(), 0)]);

        // The merged coverage cannot be written: the manifest still is.
        std::fs::create_dir(args.dir.join(COVERAGE_FILE)).unwrap();
        finish(&args, &targets, &codes).unwrap();
        let manifest = read_manifest(&args);
        assert!(manifest.get("coverage").is_none());
        assert_eq!(manifest["services"][0]["lcov"], "users/coverage.lcov");

        // Only the manifest's own failure is an error, for the caller to warn of.
        std::fs::remove_file(args.dir.join(MANIFEST_FILE)).unwrap();
        std::fs::create_dir(args.dir.join(MANIFEST_FILE)).unwrap();
        assert!(finish(&args, &targets, &codes).is_err());
    }

    #[test]
    fn finds_what_a_test_script_wrote() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let args = ReportArgs {
            dir: dir.join("reports"),
            coverage: true,
        };
        let svc = |name: &str| args.dir.join(name);
        let script = |name: &str| {
            target(
                dir,
                name,
                "typescript",
                TestOutputs {
                    runner: "vitest".to_string(),
                    junit: Some(svc(name).join("junit.xml")),
                    lcov: Some(svc(name).join("coverage.lcov")),
                    search: true,
                },
            )
        };
        // `admin`'s configuration writes nothing.
        let targets = [script("web"), script("admin")];
        prepare(&args, &targets).unwrap();
        // As configured from Encore v1's docs: JUnit beside the coverage
        // directory, which Vitest clears, and the marker with it.
        std::fs::write(svc("web").join("junit.xml"), r#"<testsuite name="a"/>"#).unwrap();
        std::fs::remove_file(svc("web").join(OWNED_MARKER)).unwrap();
        std::fs::create_dir(svc("web").join("coverage")).unwrap();
        std::fs::write(
            svc("web").join("coverage").join("lcov.info"),
            "SF:a.ts\nDA:1,1\nend_of_record\n",
        )
        .unwrap();
        // A second reporter's suites, merged with the first's into junit.xml.
        std::fs::write(svc("web").join("e2e.xml"), r#"<testsuite name="b"/>"#).unwrap();

        finish(
            &args,
            &targets,
            &BTreeMap::from([("web".to_string(), 1), ("admin".to_string(), 0)]),
        )
        .unwrap();
        let manifest = read_manifest(&args);
        let root = |name: &str| dir.join("src").join(name);
        assert_eq!(
            manifest["services"],
            serde_json::json!([
                {"name": "web", "language": "typescript", "runner": "vitest", "root_dir": root("web"), "exit_code": 1, "junit": "web/junit.xml", "lcov": "web/coverage/lcov.info"},
                {"name": "admin", "language": "typescript", "runner": "vitest", "root_dir": root("admin"), "exit_code": 0, "coverage_unavailable": "vitest did not write lcov coverage to $ENCORE_TEST_REPORT_DIR"},
            ])
        );
        assert_eq!(manifest["coverage"], "coverage.lcov");
        // The next run may clear it again.
        assert!(svc("web").join(OWNED_MARKER).is_file());
        prepare(&args, &targets).unwrap();
    }
}
