//! A cron job's `run_in` option, in every language: whether the job is
//! scheduled locally, and in the metadata as declared.

use encore_parser::ir::{CronRunIn, Diagnostic, Resource};
use encore_parser::{FileInput, parse_app};

/// The `run_in` of each cron job `file` declares in the `reports` service, by
/// job name, with the diagnostics.
fn run_in(lang: &str, file: FileInput) -> (Vec<(String, CronRunIn)>, Vec<Diagnostic>) {
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "reports/encore.service.json",
            format!(r#"{{ "name": "reports", "lang": "{lang}" }}"#),
        ),
        file,
    ]);
    let jobs = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::CronJob(job) => Some((job.name.clone(), job.run_in)),
            _ => None,
        })
        .collect();
    (jobs, diagnostics)
}

fn local(local: Option<bool>) -> CronRunIn {
    CronRunIn { local }
}

/// What each language's three jobs — one that says nothing, one that runs
/// locally and one that says it does not — parse to.
fn three_jobs() -> Vec<(String, CronRunIn)> {
    vec![
        ("unsaid".to_string(), local(None)),
        ("local".to_string(), local(Some(true))),
        ("remote".to_string(), local(Some(false))),
    ]
}

#[test]
fn typescript() {
    let src = r#"import { CronJob } from "@encore.dev/sdk/cron";

export const unsaid = new CronJob("unsaid", { path: "/a", every: "1h" });
export const local = new CronJob("local", { path: "/b", every: "1h", runIn: { local: true } });
export const remote = new CronJob("remote", { path: "/c", every: "1h", runIn: { local: false } });
"#;
    let (jobs, diagnostics) = run_in("typescript", FileInput::typescript("reports/jobs.ts", src));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(jobs, three_jobs());
}

#[test]
fn go() {
    let src = r#"package reports

import "sdk.encore.dev/v2/cron"

var Unsaid = cron.NewJob("unsaid", cron.JobConfig{Path: "/a", Every: cron.Hour})
var Local = cron.NewJob("local", cron.JobConfig{Path: "/b", Every: cron.Hour, RunIn: cron.RunIn{Local: true}})
var Remote = cron.NewJob("remote", cron.JobConfig{Path: "/c", Every: cron.Hour, RunIn: cron.RunIn{Local: false}})
"#;
    let (jobs, diagnostics) = run_in("go", FileInput::go("reports/jobs.go", src));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(jobs, three_jobs());
}

#[test]
fn python() {
    let src = r#"from encore import cron

UNSAID = cron.Job("unsaid", path="/a", every="1h")
LOCAL = cron.Job("local", path="/b", every="1h", run_in={"local": True})
REMOTE = cron.Job("remote", path="/c", every="1h", run_in={"local": False})
"#;
    let (jobs, diagnostics) = run_in("python", FileInput::python("reports/jobs.py", src));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(jobs, three_jobs());
}

#[test]
fn rust() {
    let src = r#"use encore::cron::{Job, Schedule};

static UNSAID: Job = Job::new("unsaid", "/a", Schedule::Every("1h"));
static LOCAL: Job = Job::new("local", "/b", Schedule::Every("1h")).run_in_local(true);
static REMOTE: Job = Job::new("remote", "/c", Schedule::Every("1h")).run_in_local(false);
"#;
    let (jobs, diagnostics) = run_in("rust", FileInput::rust("reports/src/main.rs", src));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(jobs, three_jobs());
}

/// A `run_in` Encore cannot read from the source is an error, and no job.
#[test]
fn what_cannot_be_read_is_rejected() {
    let cases: Vec<(&str, FileInput, &str)> = vec![
        (
            "typescript",
            FileInput::typescript(
                "reports/jobs.ts",
                r#"import { CronJob } from "@encore.dev/sdk/cron";
export const j = new CronJob("j", { path: "/a", every: "1h", runIn: { local: "yes" } });
"#,
            ),
            "expected boolean literal",
        ),
        (
            "go",
            FileInput::go(
                "reports/jobs.go",
                r#"package reports

import "sdk.encore.dev/v2/cron"

var where = cron.RunIn{Local: true}
var J = cron.NewJob("j", cron.JobConfig{Path: "/a", Every: cron.Hour, RunIn: where})
"#,
            ),
            "must be a literal",
        ),
        (
            "go",
            FileInput::go(
                "reports/jobs.go",
                r#"package reports

import "sdk.encore.dev/v2/cron"

const on = true
var J = cron.NewJob("j", cron.JobConfig{Path: "/a", Every: cron.Hour, RunIn: cron.RunIn{Local: on}})
"#,
            ),
            "`RunIn.Local` must be `true` or `false`",
        ),
        (
            "python",
            FileInput::python(
                "reports/jobs.py",
                "from encore import cron\nJ = cron.Job(\"j\", path=\"/a\", every=\"1h\", run_in={\"local\": 1})\n",
            ),
            "must be `True` or `False`",
        ),
        (
            "python",
            FileInput::python(
                "reports/jobs.py",
                "from encore import cron\nJ = cron.Job(\"j\", path=\"/a\", every=\"1h\", run_in={\"production\": True})\n",
            ),
            "has no \"production\"",
        ),
        (
            "python",
            FileInput::python(
                "reports/jobs.py",
                "from encore import cron\nWHERE = {}\nJ = cron.Job(\"j\", path=\"/a\", every=\"1h\", run_in=WHERE)\n",
            ),
            "must be a dict literal",
        ),
        (
            "python",
            FileInput::python(
                "reports/jobs.py",
                "from encore import cron\nJ = cron.Job(\"j\", path=\"/a\", every=\"1h\", run_in=dict(local=True))\n",
            ),
            "must be a dict literal",
        ),
        (
            "rust",
            FileInput::rust(
                "reports/src/main.rs",
                r#"use encore::cron::{Job, Schedule};
static J: Job = Job::new("j", "/a", Schedule::Every("1h")).run_in_local(LOCAL);
"#,
            ),
            "`run_in_local` takes `true` or `false`",
        ),
        (
            "rust",
            FileInput::rust(
                "reports/src/main.rs",
                r#"use encore::cron::{Job, Schedule};
static J: Job = Job::new("j", "/a", Schedule::Every("1h")).run_in_local(true).run_in_local(false);
"#,
            ),
            "`run_in_local` is set more than once",
        ),
    ];
    for (lang, file, message) in cases {
        let (jobs, diagnostics) = run_in(lang, file);
        assert!(jobs.is_empty(), "{lang} {message}: {jobs:?}");
        assert_eq!(diagnostics.len(), 1, "{lang} {message}: {diagnostics:#?}");
        assert!(
            diagnostics[0].message.contains(message),
            "{lang}: {}",
            diagnostics[0].message
        );
    }
}

#[test]
fn go_reads_unkeyed_run_in() {
    let src = r#"package reports
import "sdk.encore.dev/v2/cron"
var Job = cron.NewJob("job", cron.JobConfig{Path: "/a", Every: cron.Hour, RunIn: cron.RunIn{true}})
"#;
    let (jobs, diagnostics) = run_in("go", FileInput::go("reports/jobs.go", src));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(jobs, [("job".to_string(), local(Some(true)))]);
}
