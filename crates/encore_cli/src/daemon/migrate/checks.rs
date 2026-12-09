//! Checks: what the daemon runs to say whether a service still does what it
//! did. An agent asks for one; it never reports one.
//!
//! A check has three parts. **Starts**: the service answers a request
//! within [`START_TIMEOUT`] — the session itself waits for a service forever
//! and never restarts one that exits, so the check keeps its own clock.
//! **Smoke requests**: the service's list, through the service proxy, each
//! answering the status it should. **Tests**: the service's `test` command,
//! as a test job. A baseline passes when the service starts and its smoke
//! requests answer; a later check passes when it does as well as the
//! baseline did, tests included if the baseline's passed.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use super::record::{CheckInfo, CheckWhy, Service, Smoke, SmokeResult, Started, TestsResult};
use crate::daemon::DaemonService;
use crate::daemon::jobs::TestSpec;
use crate::daemon::pb::{self, CallRequest};

/// How long a service has to answer its first request, building included.
const START_TIMEOUT: u32 = 120;

/// How long a smoke request has.
const REQUEST_TIMEOUT: u32 = 30;

/// How long the tests have.
const TESTS_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// What a check is of, and against.
pub struct Run<'a> {
    pub daemon: &'a DaemonService,
    pub app_root: &'a Path,
    pub service: &'a Service,
    pub why: CheckWhy,
    /// The environment the service starts in, if it is the first one.
    pub environ: Vec<String>,
    /// The service's baseline, for a check that is not one.
    pub baseline: Option<&'a CheckInfo>,
    pub id: String,
}

/// A request a check sends, and what came back.
enum Answered {
    Status(u16, u64, Vec<pb::RunProblem>),
    Failed(String),
}

impl Run<'_> {
    pub async fn run(self) -> CheckInfo {
        let name = self.service.info.name.clone();
        // The first request starts the service, and says whether it did. A
        // service with no smoke requests is asked for "/": any answer will
        // do.
        let requests: Vec<Smoke> = match self.service.smoke.is_empty() {
            false => self.service.smoke.clone(),
            true => vec![Smoke {
                method: "GET".into(),
                path: "/".into(),
                body: None,
                status: 0,
            }],
        };

        let mut starts = Started::default();
        let mut smoke = SmokeResult {
            total: self.service.smoke.len() as u32,
            ..Default::default()
        };
        for (i, request) in requests.iter().enumerate() {
            let timeout = if i == 0 {
                START_TIMEOUT
            } else {
                REQUEST_TIMEOUT
            };
            let answered = self.call(request, timeout).await;
            if i == 0 {
                starts = match &answered {
                    Answered::Status(_, ms, problems) => match own_problem(&name, problems) {
                        Some(problem) => Started {
                            ok: false,
                            ms: *ms,
                            detail: problem,
                        },
                        None => Started {
                            ok: true,
                            ms: *ms,
                            detail: String::new(),
                        },
                    },
                    Answered::Failed(why) => Started {
                        ok: false,
                        ms: 0,
                        detail: why.clone(),
                    },
                };
                if !starts.ok {
                    smoke.failures.push("the service did not start".into());
                    break;
                }
            }
            if request.status == 0 {
                continue;
            }
            match answered {
                Answered::Status(status, _, _) if status == request.status => smoke.passed += 1,
                Answered::Status(status, _, _) => smoke.failures.push(format!(
                    "{} {}: {status}, expected {}",
                    request.method, request.path, request.status
                )),
                Answered::Failed(why) => smoke
                    .failures
                    .push(format!("{} {}: {why}", request.method, request.path)),
            }
        }

        let tests = match starts.ok {
            true => Some(self.tests().await),
            false => None,
        };

        let smoke_ok = smoke.passed == smoke.total;
        let passed = match &self.why {
            CheckWhy::Baseline => starts.ok && smoke_ok,
            _ => {
                let tests_ok = match self.baseline.and_then(|b| b.tests.as_ref()) {
                    // The baseline's failing tests are the expected ones.
                    Some(base) if base.ok => tests.as_ref().is_some_and(|t| t.ok),
                    _ => true,
                };
                starts.ok && smoke_ok && tests_ok
            }
        };
        CheckInfo {
            id: self.id,
            service: name,
            why: self.why,
            starts,
            smoke,
            tests,
            passed,
        }
    }

    async fn call(&self, request: &Smoke, timeout: u32) -> Answered {
        let mut headers = HashMap::new();
        let body = match &request.body {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::String(text)) => text.clone().into_bytes(),
            Some(body) => {
                headers.insert("content-type".to_string(), "application/json".to_string());
                body.to_string().into_bytes()
            }
        };
        let answer = crate::daemon::workspace::call::call(
            &self.daemon.workspaces,
            CallRequest {
                app_root: self.app_root.to_string_lossy().into_owned(),
                method: request.method.clone(),
                path: request.path.clone(),
                service: self.service.info.name.clone(),
                gateway: String::new(),
                headers,
                body,
                rebuild: true,
                environ: self.environ.clone(),
                timeout_seconds: timeout,
                client: "encore migrate".to_string(),
            },
        )
        .await;
        match answer {
            Ok(response) => Answered::Status(
                response.status as u16,
                response.duration_ms,
                response.problems,
            ),
            Err(status) => Answered::Failed(status.message().to_string()),
        }
    }

    async fn tests(&self) -> TestsResult {
        let spec = TestSpec {
            services: self.service.info.name.clone(),
            args: Vec::new(),
            environ: self.environ.clone(),
            env: Vec::new(),
        };
        let job = match self.daemon.jobs.start_test(self.app_root, spec).await {
            Ok(job) => job,
            Err(status) => {
                return TestsResult {
                    ok: false,
                    exit_code: None,
                    job: format!("(not started: {})", status.message()),
                };
            }
        };
        let done = self
            .daemon
            .jobs
            .wait(&job.id, TESTS_TIMEOUT)
            .await
            .unwrap_or(job);
        if done.state == "running" {
            self.daemon.jobs.cancel(&done.id);
        }
        TestsResult {
            ok: done.state == "passed",
            exit_code: done.exit_code,
            job: done.id,
        }
    }
}

/// The problem that says the service did not start, if there is one.
fn own_problem(service: &str, problems: &[pb::RunProblem]) -> Option<String> {
    let problem = problems.iter().find(|p| p.unit == service)?;
    let detail = problem.detail.trim();
    let tail: Vec<&str> = detail.lines().rev().take(20).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    Some(match tail.is_empty() {
        true => problem.summary.clone(),
        false => format!("{}\n{}", problem.summary, tail.join("\n")),
    })
}

/// A check, in a sentence or two, for an agent.
pub fn describe(check: &CheckInfo) -> String {
    let mut out = format!(
        "check {} of {} ({}): {}\n",
        check.id,
        check.service,
        match &check.why {
            CheckWhy::Baseline => "baseline".to_string(),
            CheckWhy::Change(id) => format!("after change {id}"),
            CheckWhy::Verify => "verify".to_string(),
            CheckWhy::Phase(_) => "in checkout after phase merge".to_string(),
        },
        if check.passed { "PASSED" } else { "FAILED" }
    );
    match check.starts.ok {
        true => out.push_str(&format!("- starts: ok ({} ms)\n", check.starts.ms)),
        false => out.push_str(&format!("- starts: no\n{}\n", check.starts.detail)),
    }
    out.push_str(&format!(
        "- smoke requests: {} of {} as expected\n",
        check.smoke.passed, check.smoke.total
    ));
    for failure in &check.smoke.failures {
        out.push_str(&format!("  - {failure}\n"));
    }
    match &check.tests {
        Some(t) => out.push_str(&format!(
            "- tests: {} (job {}; read its output with the `encore` server's `job` tool)\n",
            if t.ok { "passed" } else { "failed" },
            t.job
        )),
        None => out.push_str("- tests: not run\n"),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_of_another_unit_is_not_this_ones() {
        let problems = vec![pb::RunProblem {
            unit: "email".into(),
            summary: "crashed".into(),
            ..Default::default()
        }];
        assert_eq!(own_problem("orders", &problems), None);
        let mine = vec![pb::RunProblem {
            unit: "orders".into(),
            summary: "exited with code 1".into(),
            detail: "Error: SMTP_HOST is not set\n".into(),
            ..Default::default()
        }];
        let said = own_problem("orders", &mine).unwrap();
        assert!(said.starts_with("exited with code 1"));
        assert!(said.contains("SMTP_HOST"));
    }
}
