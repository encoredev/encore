//! `encore go-test-report`: go test, with reports.
//!
//! go test writes no JUnit, so for `encore test --report-dir` the Go strategy
//! runs its tests through this command instead: it runs `go test -json`,
//! shows the output as `go test -v` would have printed it, and writes the
//! JUnit report from the events ([`super::gotest`]). With coverage, go test
//! writes its cover profile, and this converts it to lcov
//! ([`super::gocover`]), keeping the profile beside it for `go tool cover`.
//! It exits as go test did, so `encore test` reads the tests' result from it.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use anyhow::Context;

use super::{gocover, gotest};

/// What `encore go-test-report` was asked for.
#[derive(Debug, Clone)]
pub(crate) struct GoReportArgs {
    /// The service, which names the report.
    pub service: String,
    /// Where the JUnit report goes.
    pub junit: PathBuf,
    /// The cover profile the command writes, and where its lcov goes.
    pub coverage: Option<(PathBuf, PathBuf)>,
    /// The go test command, `-json` included.
    pub command: Vec<String>,
}

/// Runs the go test command and writes its reports. Failing to write them
/// is said, not fatal: the tests' result is what the caller needs most.
pub(crate) fn run(args: &GoReportArgs) -> anyhow::Result<ExitStatus> {
    let (program, rest) = args
        .command
        .split_first()
        .context("no go test command given")?;
    let mut command = Command::new(program);
    command.args(rest);
    let (status, converter) = encore_os::process::wait_foreground_reading(command, |stdout| {
        let mut converter = gotest::GoConverter::default();
        let mut events = BufReader::new(stdout);
        let mut out = std::io::stdout().lock();
        // A closed stdout must not stop the tests or the report: keep
        // reading, showing nothing.
        let mut showing = true;
        let mut line = Vec::new();
        while events.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
            let text = String::from_utf8_lossy(&line);
            let shown = converter.line(text.strip_suffix('\n').unwrap_or(&text));
            if let (Some(shown), true) = (shown, showing) {
                showing = out.write_all(shown.as_bytes()).is_ok();
            }
            line.clear();
        }
        converter
    })
    .with_context(|| format!("running {program}"))?;

    if let Err(err) = write_with(&args.junit, |out| {
        converter.report(&args.service).write(out)
    }) {
        eprintln!("encore: failed to write Go JUnit report: {err:#}");
    }
    if let Some((profile, lcov)) = &args.coverage
        && let Err(err) = write_coverage(profile, lcov)
    {
        let reason = format!("failed to convert Go test coverage: {err:#}");
        if let Err(err) = super::note_coverage_unavailable(lcov, &reason) {
            eprintln!("encore: {reason} (and failed to record status: {err})");
        }
    }
    Ok(status)
}

/// Converts go test's cover profile, when it wrote one, to lcov.
fn write_coverage(profile: &Path, lcov: &Path) -> anyhow::Result<()> {
    let profile = match std::fs::read_to_string(profile) {
        Ok(profile) => profile,
        // The tests did not get to run: there is nothing to convert.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("reading {}", profile.display())),
    };
    // The profile names files by import path; the build's modules map them
    // back to disk. Run as go test was, in the same directory and workspace.
    let output = Command::new("go")
        .args(["list", "-m", "-f", gocover::LIST_MODULES_FORMAT])
        .stderr(std::process::Stdio::inherit())
        .output()
        .context("running go list -m")?;
    anyhow::ensure!(output.status.success(), "go list -m failed");
    let modules = gocover::parse_modules(&String::from_utf8_lossy(&output.stdout));
    anyhow::ensure!(!modules.is_empty(), "go list -m returned no modules");
    write_with(lcov, |out| gocover::to_lcov(&profile, &modules, out))
}

fn write_with(
    path: &Path,
    write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()>,
) -> anyhow::Result<()> {
    let file =
        std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
    let mut out = std::io::BufWriter::new(file);
    let written = write(&mut out).and_then(|()| out.flush());
    if written.is_err() {
        // What was written before the failure is not a report.
        drop(out);
        let _ = std::fs::remove_file(path);
    }
    written.with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_report_that_fails_partway_is_not_left_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("junit.xml");
        let err = write_with(&path, |out| {
            out.write_all(b"<testsuites>")?;
            Err(std::io::Error::other("disk full"))
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("disk full"), "{err:#}");
        assert!(!path.exists());

        write_with(&path, |out| out.write_all(b"<testsuites/>")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "<testsuites/>");
    }
}
