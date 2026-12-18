//! The validation tools: run a one-off system test written for the
//! occasion, and read what it did (see [`crate::daemon::validate`]).
//!
//! `validate` and `validation_get` answer with the run's report, which
//! the validation view shows (see [`apps`](super::apps)): each test, its
//! outcome and time, what the app did for it, and its browser's recording
//! played back. The view reads the recordings through
//! `validation_recording`, a tool for it alone: a recording is megabytes
//! of page events, nothing a model reads.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use encore_parser::ir::{ServiceLang, SuiteData};
use serde_json::{Map, Value, json};

use super::{MAX_TEXT, Tools, number, text};
use crate::daemon::validate::{self, Report, Spec};

/// How long `validate` waits for the run by default, and at most.
const DEFAULT_WAIT: Duration = Duration::from_secs(180);
const MAX_WAIT: Duration = Duration::from_secs(300);

/// The most of a recording's page events one `validation_recording`
/// answer holds, in bytes of JSON.
const EVENTS_BUDGET: usize = 2 * 1024 * 1024;

impl Tools {
    pub(super) async fn validate(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let app_root = PathBuf::from(self.app_root()?);
        let code = text(args, "code").ok_or("`code` is required: the test file")?;
        let lang = match text(args, "lang").as_deref() {
            None => None,
            Some("go") => Some(ServiceLang::Go),
            Some("typescript") => Some(ServiceLang::TypeScript),
            Some("python") => Some(ServiceLang::Python),
            Some("rust") => Some(ServiceLang::Rust),
            Some(other) => {
                return Err(format!(
                    "unknown `lang` {other:?}: one of go, typescript, python, rust"
                ));
            }
        };
        let data = match text(args, "data").as_deref() {
            None | Some("per-test") => SuiteData::PerTest,
            Some("shared") => SuiteData::Shared,
            Some(other) => return Err(format!("unknown `data` {other:?}: per-test or shared")),
        };
        let spec = Spec {
            lang,
            code,
            data,
            runner: text(args, "runner"),
        };
        let run = self
            .daemon
            .validations
            .start(&self.daemon.workspaces, &self.daemon.jobs, &app_root, spec)
            .await?;
        let wait = number(args, "wait_seconds").map_or(DEFAULT_WAIT, Duration::from_secs);
        Ok(answer(run.wait(wait.min(MAX_WAIT)).await))
    }

    pub(super) async fn validation_get(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let app_root = PathBuf::from(self.app_root()?);
        let id = text(args, "id").ok_or("`id` is required: the run's id, e.g. \"v3k9x2ab\"")?;
        let validations = &self.daemon.validations;
        if super::flag(args, "cancel").unwrap_or(false) && !validations.cancel(&app_root, &id) {
            return Err(format!("run {id:?} is not under way"));
        }
        let wait = number(args, "wait_seconds").map_or(Duration::ZERO, Duration::from_secs);
        match validations.get(&app_root, &id) {
            Some(Ok(run)) => Ok(answer(run.wait(wait.min(MAX_WAIT)).await)),
            Some(Err(mut report)) => {
                // After a restart a saved report can still say "running".
                // There is no live run to wait on. Give the view a terminal
                // report without guessing an end time or changing the file.
                if !report.state.is_done() {
                    report.problems = format!(
                        "This daemon is not tracking validation run {id:?}. Its last saved state was {}. \
                         The final outcome is unknown.",
                        json!(report.state)
                    );
                    report.state = validate::State::Error;
                }
                Ok(answer(report))
            }
            None => Err(format!("the app has no validation run {id:?}")),
        }
    }

    /// The view's reads of a test's recording: what it has (no `page` nor
    /// `screenshot`), a page's events from `offset`, or a screenshot.
    pub(super) async fn validation_recording(
        &self,
        args: &Map<String, Value>,
    ) -> Result<Value, String> {
        let app_root = PathBuf::from(self.app_root()?);
        let id = text(args, "id").ok_or("`id` is required")?;
        let test_id = text(args, "test_id").ok_or("`test_id` is required")?;
        let path = validate::recording_data(&app_root, &id, &test_id)
            .ok_or_else(|| format!("run {id:?} has no recording of test {test_id:?}"))?;
        let data = tokio::task::spawn_blocking(move || recording(&path))
            .await
            .map_err(|e| format!("read the recording: {e}"))??;

        if let Some(index) = number(args, "screenshot") {
            let shot = data["screenshots"]
                .get(index as usize)
                .ok_or_else(|| format!("the recording has no screenshot {index}"))?;
            return Ok(json!({ "url": shot["url"], "png": shot["png"] }));
        }
        if let Some(index) = number(args, "page") {
            let page = data["pages"]
                .get(index as usize)
                .ok_or_else(|| format!("the recording has no page {index}"))?;
            let events = page["events"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let offset = number(args, "offset").unwrap_or(0) as usize;
            let (taken, next) = part(events, offset, EVENTS_BUDGET);
            return Ok(json!({
                "page": index,
                "offset": offset,
                "events": taken,
                "next": next,
                "total": events.len(),
            }));
        }
        let pages: Vec<Value> = data["pages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|page| {
                json!({
                    "url": page["url"],
                    "events": page["events"].as_array().map_or(0, |e| e.len()),
                })
            })
            .collect();
        let screenshots: Vec<Value> = data["screenshots"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|shot| json!({ "url": shot["url"] }))
            .collect();
        Ok(json!({
            "meta": data["meta"],
            "rows": data["rows"],
            "truncated": data["truncated"],
            "pages": pages,
            "screenshots": screenshots,
        }))
    }
}

/// The events from `offset` on that fit in `budget` bytes of JSON (one at
/// least), and where the next part starts if they are not the last.
fn part(events: &[Value], offset: usize, budget: usize) -> (Vec<Value>, Option<usize>) {
    let mut taken = Vec::new();
    let mut size = 0;
    for event in events.iter().skip(offset) {
        let len = event.to_string().len();
        if !taken.is_empty() && size + len > budget {
            break;
        }
        size += len;
        taken.push(event.clone());
    }
    let next = offset + taken.len();
    (taken, (next < events.len()).then_some(next))
}

/// The recording at `path`, parsed: kept for the next read, which is most
/// often the next part of the same one.
fn recording(path: &Path) -> Result<Arc<Value>, String> {
    /// The recording read last, by its path.
    type Last = Mutex<Option<(PathBuf, Arc<Value>)>>;
    static LAST: OnceLock<Last> = OnceLock::new();
    let last = LAST.get_or_init(Default::default);
    if let Some((cached, data)) = &*last.lock().expect("recording cache poisoned")
        && cached == path
    {
        return Ok(data.clone());
    }
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let data: Arc<Value> = Arc::new(
        serde_json::from_slice(&bytes).map_err(|e| format!("read {}: {e}", path.display()))?,
    );
    *last.lock().expect("recording cache poisoned") = Some((path.to_path_buf(), data.clone()));
    Ok(data)
}

/// A run's report as the tools answer with it: the runner's output cut to
/// its end, and what to do next while it runs.
fn answer(report: Report) -> Value {
    let mut value = serde_json::to_value(&report).unwrap_or_default();
    value["output"] = json!(super::clip_tail(&report.output, MAX_TEXT / 2));
    if !report.state.is_done() {
        value["next"] = json!(format!(
            "still running; call `validation_get` with id {:?} and `wait_seconds` to wait for completion",
            report.id
        ));
    }
    value
}

/// How a test is written, in each language: the tool's description says.
const HOW: &str = "\
The file is a complete test file in the language's own idiom, in a directory of its own \
beside the app; leave out what a runner needs around it, which is written for it. Its tests \
reach services with the SDK's service client, and anything else the app declares with \
`named`. A test has data of its own (`data`: \"shared\" for the services' own). After an \
action whose effects are asynchronous, wait for the app to settle before asserting.
- Go (`validation_test.go`, a module of its own named `validation`): \
`ctx := encoretest.Begin(t)` (sdk.encore.dev/v2/encoretest), \
`clients.NewServiceClient(\"orders\").Post(ctx, \"/orders\", \"application/json\", body)` \
(sdk.encore.dev/v2/clients), `system.Settled(ctx)` (sdk.encore.dev/v2/encoretest/system). \
Generated typed clients: `validation/encore_gen/clients/<service><entry>`. \
Browser: `encorechromedp.New(ctx)` (sdk.encore.dev/v2/encoretest/system/chromedp), \
`encorechromedp.Do(b, chromedp.Navigate(encorechromedp.URL(b, \"web\")), ...)`.
- TypeScript (`validation.test.ts`, requires @encore.dev/sdk installed at the app root or hoisted in its workspace; run with the app's vitest, else `runner`): \
`import {test, expect} from \"vitest\"`, `import {serviceClient} from \"@encore.dev/sdk/clients\"`, \
`serviceClient(\"orders\").fetch(\"/orders\", {method: \"POST\", body})`, \
`import {system} from \"@encore.dev/sdk/testing\"`, `await system.settled()`. \
Generated clients: `./encore_gen/clients/<service>`, gateway clients \
`./encore_gen/gateway/<gateway>`. Browser: `import {connect, url} from \
\"@encore.dev/sdk/testing/puppeteer\"` with `puppeteer-core` (or `.../playwright` with \
`playwright-core`'s `chromium`): `const b = await connect(puppeteer)`, \
`page.goto(await url(\"web\"))`.
- Python (`test_validation.py`, pytest in the app's environment; sync tests unless it has \
pytest-asyncio): `from encore.clients import httpx as clients`, \
`clients.sync_service_client(\"orders\").post(\"/orders\", json=...)`, \
`from encore.testing import system`, `system.sync_settled()`. Browser with \
pytest-playwright: `pytestmark = pytest.mark.encore(frontend=\"web\")` and a `page` \
argument, `page.goto(\"/\")`.
- Rust (`src/lib.rs` of a crate with the app's dependencies): `#![cfg(test)]`, \
`#[encore::test] async fn ...() -> Result<(), Box<dyn std::error::Error>>`, \
`static ORDERS: encore::clients::ServiceClient = encore::clients::ServiceClient::new(\"orders\");`, \
`ORDERS.post(\"/orders\").json(&body).send().await?`, \
`encore::testing::system::settled().await?`. Browser: \
`encore::testing::chromiumoxide::connect().await?` (its feature is turned on when the \
file names it).";

/// The validation tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let view = super::apps::tool_meta(super::apps::VALIDATION);
    vec![
        json!({
            "name": "validate",
            "description": format!("Run a temporary, one-off system test against the full app \
                in its test session without modifying project files. Services start on demand \
                with test secrets and isolated databases, and the test file is discarded after \
                the run. Returns each test's result, duration, trace ID (inspectable with \
                `traces_get` using `test_session: true`), browser recordings, and the tail of \
                the runner output (or compile/parse errors if the test fails to build). Hosts \
                supporting MCP Apps display results alongside browser playback. Runs exceeding \
                `wait_seconds` continue in the background and can be polled with \
                `validation_get`.\n\n{HOW}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "The test file's contents." },
                    "lang": { "type": "string", "enum": ["go", "typescript", "python", "rust"], "description": "The test file's language. Left out: the app's, if its services have one." },
                    "data": { "type": "string", "enum": ["per-test", "shared"], "description": "Whose data the tests run on: each test's own (the default), or the data the services share, for testing what the app does for no request." },
                    "runner": { "type": "string", "enum": ["vitest", "bun", "node"], "description": "A TypeScript test's runner. Left out: vitest if the app has it, else bun for an app on Bun, else node." },
                    "wait_seconds": { "type": "integer", "description": "How long to wait for the run to finish. Defaults to 180, at most 300." }
                },
                "required": ["code"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "openWorldHint": false },
            "_meta": view,
        }),
        json!({
            "name": "validation_get",
            "description": "A validation run's report, as `validate` answers with it: where it \
                stands, each test's outcome, its browser recordings, the runner's output. \
                Runs are kept for three days. Give `wait_seconds` to wait for one under way, \
                `cancel` to stop it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The run's id, as `validate` answered, e.g. \"v3k9x2ab\"." },
                    "wait_seconds": { "type": "integer", "description": "Wait up to this long for it to finish. Defaults to not waiting." },
                    "cancel": { "type": "boolean", "description": "Stop it." }
                },
                "required": ["id"]
            },
            "annotations": { "readOnlyHint": false, "idempotentHint": true, "openWorldHint": false },
            "_meta": view,
        }),
        json!({
            "name": "validation_recording",
            "description": "A validation run's browser recording, for the view that plays it \
                back: its timeline and pages; a page's events, a part at a time; or a \
                screenshot.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "test_id": { "type": "string" },
                    "page": { "type": "integer", "description": "Read this page's events." },
                    "offset": { "type": "integer", "description": "From this event on." },
                    "screenshot": { "type": "integer", "description": "Read this screenshot." }
                },
                "required": ["id", "test_id"]
            },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
            // For the view: a recording is nothing a model reads.
            "_meta": { "ui": { "resourceUri": super::apps::VALIDATION, "visibility": ["app"] } },
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_s_events_are_read_a_part_at_a_time() {
        let event = |n: usize| json!({ "type": 3, "data": "x".repeat(n) });
        let events = vec![event(100), event(100), event(500), event(10)];
        let size = |e: &Value| e.to_string().len();
        let budget = size(&events[0]) * 2;
        let (first, next) = part(&events, 0, budget);
        assert_eq!((first.len(), next), (2, Some(2)));
        // One too big for the budget is a part of its own.
        let (second, next) = part(&events, 2, budget);
        assert_eq!((second.len(), next), (1, Some(3)));
        let (last, next) = part(&events, 3, budget);
        assert_eq!((last.len(), next), (1, None));
        assert_eq!(part(&events, 9, budget), (vec![], None));
    }

    #[test]
    fn a_recording_read_again_is_not_parsed_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recording.json");
        std::fs::write(&path, r#"{"pages":[{"url":"u","events":[{},{}]}]}"#).unwrap();
        let parsed = recording(&path).unwrap();
        assert_eq!(parsed["pages"][0]["events"].as_array().unwrap().len(), 2);
        assert!(Arc::ptr_eq(&parsed, &recording(&path).unwrap()));
    }
}
