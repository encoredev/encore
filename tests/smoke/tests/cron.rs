//! `encore cron trigger`: a cron job, run as the platform runs it when it is
//! due, in every language. The `cron` apps' jobs (tests/conformance/cron)
//! are not declared to run locally, so nothing runs them on schedule: each
//! app runs under `encore run`, and its jobs are triggered by hand.

use encore_smoke_tests::smoketest;
use encore_smoke_tests::util::{App, TestCommand, answers};

smoketest!(go, "conformance/cron/go", |app, cmd| triggered(app, cmd));
smoketest!(ts, "conformance/cron/ts", |app, cmd| triggered(app, cmd));
smoketest!(py, "conformance/cron/py", |app, cmd| triggered(app, cmd));
smoketest!(rs, "conformance/cron/rs", |app, cmd| triggered(app, cmd));

/// Triggers `record-run` twice, each run with an id of its own, and expects
/// the app to have recorded both, as manual runs; then expects triggering
/// `failing`, whose endpoint fails, to fail.
fn triggered(app: App, mut cmd: TestCommand) {
    let mut run = cmd.args(["run", "--json", "--port", "0"]).spawn();
    let runs = format!("{}/runs", run.gateway());
    answers(&runs, r#"{"runs":[]}"#);

    let trigger = |job: &str, execution: &str| {
        let mut cmd = app.command();
        cmd.args(["cron", "trigger", job, "--execution-id", execution]);
        cmd
    };
    trigger("record-run", "run-1").stdout();
    trigger("record-run", "run-2").stdout();
    answers(
        &runs,
        r#"{"runs":[{"execution":"run-1","trigger":"manual"},{"execution":"run-2","trigger":"manual"}]}"#,
    );

    trigger("failing", "run-3").failure();

    let (status, _) = run.interrupt();
    assert!(status.success(), "encore run exited with {status}");
}
