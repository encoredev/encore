//! System tests: tests that run as no service, against the whole app.
//!
//! A service's test process is the whole app in one process: nothing else
//! runs, and each test has instances of the app's resources of its own (see
//! [`test_scope`](crate::test_scope)). A system test's process is a client
//! of the app's **test session** instead: a run of the app in test mode
//! that the daemon keeps, where each service starts when something first
//! reaches it. The process is told so when it opens its orchestration
//! stream from a system test suite's directory, and then:
//!
//! - a call to a service reaches the service, through the session's proxy;
//! - a message it publishes is delivered to the subscriptions, in the
//!   services that declare them;
//! - the resources each test uses are the test's own instances, which the
//!   services do the test's work on too ([`test_data`](crate::test_data)),
//!   so a test reads what the services wrote for it;
//! - its spans are recorded, to the session's collector.
//!
//! Each test has an id, which [`TestScope`](crate::test_scope::TestScope)
//! holds: it travels with every call and message the test makes as the
//! Request Context field [`TEST_FIELD`], and from there with what those
//! cause, and is on every span of all of it as `encore.test.id`. The test's
//! own span is the root its calls are children of.

use std::collections::HashMap;
use std::time::Duration;

use crate::daemon_pb;
use crate::test_mode::SystemLink;

pub mod telemetry;

pub use crate::test_data::{host_context, set_test_context};
pub use encore_telemetry::propagation::TEST_FIELD;
pub use telemetry::Telemetry;

/// How long a request to the session may take beyond the time it was itself
/// given to answer in.
const ANSWER_SLACK: Duration = Duration::from_secs(10);

/// How long the session has to start a test's browser: long enough to
/// download one, the first time a machine's tests ask.
const BROWSER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Names the variable that says when the tests' browsers' recordings are
/// kept, for a test that does not say: `failed`, `all` or `off`.
pub const RECORD_ENV: &str = "ENCORE_TEST_RECORD";

/// How long [`SystemTest::settled`] waits when it is not told.
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The test session a system test's process runs against.
pub struct SystemTest {
    info: daemon_pb::SystemTest,
    link: SystemLink,
}

/// The session did not settle: what was still under way, a line each, when
/// the time it was given ran out, or sooner when none of it would finish.
#[derive(Debug, Clone, thiserror::Error)]
#[error("the app did not settle: still under way:\n  {}", pending.join("\n  "))]
pub struct NotSettled {
    pub pending: Vec<String>,
}

/// How a test wants its browser: see [`SystemTest::browser`].
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct BrowserOptions {
    /// When the recording is kept: `failed`, for a test that failed or
    /// whose runner does not say how it ended, `all`, or `off`. `None` is
    /// what [`RECORD_ENV`] says, or `failed`.
    pub record: Option<String>,
    /// More arguments for the browser.
    pub args: Vec<String>,
    /// The size of its window, in CSS pixels: the session's default when 0.
    pub width: u32,
    pub height: u32,
}

/// A test's browser, which the session runs: see [`SystemTest::browser`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct Browser {
    /// What a DevTools Protocol client connects to: a WebSocket address,
    /// as a browser gives for itself.
    pub ws_endpoint: String,
    /// The address a page reaches each of the app's gateways and frontends
    /// at, by name.
    pub urls: HashMap<String, String>,
    /// The file the recording is written to when the test ends, if it is
    /// kept. Empty when nothing is recorded.
    pub recording: String,
    /// Where a test says which of its statements is running, over HTTP:
    /// `POST <steps_url>/stepBegin` with `{"name", "file", "line"}` answers
    /// `{"id"}`, and `POST <steps_url>/stepEnd` with `{"id", "error"}` ends
    /// it. For a test with no hold on its tool's connection, over which the
    /// same is said as the commands `Encore.stepBegin` and `Encore.stepEnd`.
    pub steps_url: String,
}

/// Where the commands of Encore's own are taken over HTTP, for the browser
/// whose DevTools endpoint is `ws_endpoint`
/// (`ws://127.0.0.1:53211/devtools/browser/<token>`): the same listener.
fn steps_url(ws_endpoint: &str) -> String {
    match ws_endpoint
        .strip_prefix("ws://")
        .and_then(|rest| rest.split_once("/devtools/browser/"))
    {
        Some((authority, token)) => format!("http://{authority}/encore/{token}"),
        None => String::new(),
    }
}

impl BrowserOptions {
    /// The options written as JSON, each by its field's name, any left out:
    /// what a binding hands over where it has no types of its own for them.
    /// Empty is none.
    pub fn from_json(json: &str) -> anyhow::Result<BrowserOptions> {
        if json.trim().is_empty() {
            return Ok(BrowserOptions::default());
        }
        serde_json::from_str(json).map_err(|err| {
            anyhow::anyhow!("a browser's options are not what they should be: {err}")
        })
    }
}

impl Browser {
    /// The browser as JSON, each field by its name: what a binding hands
    /// back where it has no types of its own for it.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// What the session answered a request for a test's telemetry with: see
/// [`SystemTest::recorded`].
pub(crate) struct Recorded {
    pub spans: Vec<u8>,
    pub logs: Vec<u8>,
    pub strays: Vec<u8>,
    pub recording: String,
}

/// How a test ended, as its test runner says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Outcome {
    /// The runner does not say.
    #[default]
    Unknown,
    Passed,
    Failed,
    Skipped,
}

impl SystemTest {
    pub(crate) fn new(info: daemon_pb::SystemTest, link: SystemLink) -> Self {
        Self { info, link }
    }

    /// The suite the process's tests are of.
    pub fn suite(&self) -> &str {
        &self.info.suite
    }

    /// The test session's id, as `encore run list` lists it.
    pub fn session(&self) -> &str {
        &self.info.session
    }

    /// The session's service proxy (`http://127.0.0.1:4000`): `/<service>/…`
    /// there reaches the service.
    pub fn proxy_url(&self) -> &str {
        &self.info.proxy_url
    }

    /// The URL of the gateway `name` in the session, or of the app's default
    /// gateway for `None`. `None` if the app has no such gateway.
    pub fn gateway_url(&self, name: Option<&str>) -> Option<&str> {
        let name = match name {
            Some(name) => name,
            None if self.info.default_gateway.is_empty() => return None,
            None => &self.info.default_gateway,
        };
        self.info.gateway_urls.get(name).map(String::as_str)
    }

    /// The session's gateways, by name.
    pub fn gateway_urls(&self) -> &HashMap<String, String> {
        &self.info.gateway_urls
    }

    /// The URL a browser reaches the frontend `name` at in the session.
    pub fn frontend_url(&self, name: &str) -> Option<&str> {
        self.info.frontend_urls.get(name).map(String::as_str)
    }

    /// The URL of the gateway or frontend `name` in the session: what a
    /// test's own HTTP client reaches it at.
    pub fn url(&self, name: &str) -> Option<&str> {
        self.gateway_url(Some(name))
            .or_else(|| self.frontend_url(name))
    }

    /// Waits until nothing the test `test_id` set in motion is still
    /// running or queued in the session: no request in flight through its
    /// proxy or a gateway, and no message waiting, being handled or due a
    /// retry on a subscription, that carries the test's id. What carries
    /// another test's id, or none, is not waited for, unless the suite's
    /// tests share the session's data: everything in the session is then.
    /// Blocks for at most `timeout` ([`SETTLE_TIMEOUT`] for `None`); a
    /// [`NotSettled`] says what was still under way then.
    ///
    /// What a service does that is neither — a task that goes on after its
    /// request was answered — is not waited for.
    pub fn settled(&self, test_id: &str, timeout: Option<Duration>) -> anyhow::Result<()> {
        let timeout = timeout.unwrap_or(SETTLE_TIMEOUT);
        let answer = self.link.ask(
            daemon_pb::system_request::Req::Settled(daemon_pb::SettledRequest {
                test_id: test_id.to_string(),
                timeout_ms: timeout.as_millis().max(1) as u64,
            }),
            timeout + ANSWER_SLACK,
        )?;
        match answer {
            daemon_pb::system_response::Resp::Settled(settled) if settled.settled => Ok(()),
            daemon_pb::system_response::Resp::Settled(settled) => Err(NotSettled {
                pending: settled.pending,
            }
            .into()),
            other => anyhow::bail!("the test session answered something else: {other:?}"),
        }
    }

    /// What the session recorded for the test `test_id`, as it answers: the
    /// spans, an encoded OTLP `ExportTraceServiceRequest`, the lines, an
    /// encoded `ExportLogsServiceRequest`, and the spans of the calls that
    /// carried no test while it ran, and where the recording of the test's
    /// browser will be, if it has one. See [`Telemetry::decode`] and
    /// [`Telemetry::with_strays`].
    pub(crate) fn recorded(&self, test_id: &str) -> anyhow::Result<Recorded> {
        let answer = self.link.ask(
            daemon_pb::system_request::Req::Telemetry(daemon_pb::TestTelemetryRequest {
                test_id: test_id.to_string(),
            }),
            ANSWER_SLACK,
        )?;
        match answer {
            daemon_pb::system_response::Resp::Telemetry(recorded) => Ok(Recorded {
                spans: recorded.spans,
                logs: recorded.logs,
                strays: recorded.strays,
                recording: recorded.recording,
            }),
            other => anyhow::bail!("the test session answered something else: {other:?}"),
        }
    }

    /// The browser of the test `test_id`: a headless Chromium the session
    /// runs for it, which the test's own tool — Puppeteer, Playwright,
    /// chromedp — connects to. The session starts it at the first ask, and
    /// answers the same one after that. It ends with the test.
    ///
    /// The browser reaches the app at the addresses `encore run` has it at,
    /// which a frontend is written against: the session sends its requests
    /// there to itself, each with `headers` added, which make a request the
    /// test's (see [`Carried::headers`](crate::test_scope::Carried::headers)).
    /// What its pages do is recorded, and what the test has it do, each
    /// under the test's span.
    ///
    /// Blocks until the browser has started, which the first time on a
    /// machine is once it is downloaded.
    pub(crate) fn browser(
        &self,
        test_id: &str,
        headers: Vec<(String, String)>,
        options: &BrowserOptions,
    ) -> anyhow::Result<Browser> {
        let record = options
            .record
            .clone()
            .or_else(|| std::env::var(RECORD_ENV).ok())
            .unwrap_or_default();
        let answer = self.link.ask(
            daemon_pb::system_request::Req::Browser(daemon_pb::BrowserRequest {
                test_id: test_id.to_string(),
                headers: headers.into_iter().collect(),
                record,
                args: options.args.clone(),
                width: options.width,
                height: options.height,
            }),
            BROWSER_TIMEOUT,
        )?;
        match answer {
            daemon_pb::system_response::Resp::Browser(browser) => Ok(Browser {
                steps_url: steps_url(&browser.ws_endpoint),
                ws_endpoint: browser.ws_endpoint,
                urls: browser.urls,
                recording: browser.recording,
            }),
            other => anyhow::bail!("the test session answered something else: {other:?}"),
        }
    }

    /// Has the data of the test `test_id` start from the fixture `fixture`,
    /// in every process of the session: what a service does for the test is
    /// done on data that started from it too. Blocks until the session has
    /// taken it, and fails if the test's data is in use already.
    pub(crate) fn use_fixture(&self, test_id: &str, fixture: &str) -> anyhow::Result<()> {
        let answer = self.link.ask(
            daemon_pb::system_request::Req::Fixture(daemon_pb::TestFixture {
                test_id: test_id.to_string(),
                fixture: fixture.to_string(),
            }),
            ANSWER_SLACK,
        )?;
        match answer {
            daemon_pb::system_response::Resp::Fixture(_) => Ok(()),
            other => anyhow::bail!("the test session answered something else: {other:?}"),
        }
    }

    /// Tells the session a test began.
    pub(crate) fn began(&self, test_id: &str, name: &str, trace_id: &str) {
        self.link.tell(daemon_pb::system_request::Req::TestBegin(
            daemon_pb::TestBegin {
                test_id: test_id.to_string(),
                name: name.to_string(),
                trace_id: trace_id.to_string(),
            },
        ));
    }

    /// Tells the session a test ended.
    pub(crate) fn ended(&self, test_id: &str, outcome: Outcome) {
        use daemon_pb::test_end::Outcome as Pb;
        let outcome = match outcome {
            Outcome::Unknown => Pb::Unspecified,
            Outcome::Passed => Pb::Passed,
            Outcome::Failed => Pb::Failed,
            Outcome::Skipped => Pb::Skipped,
        };
        self.link.tell(daemon_pb::system_request::Req::TestEnd(
            daemon_pb::TestEnd {
                test_id: test_id.to_string(),
                outcome: outcome as i32,
            },
        ));
    }
}

impl std::fmt::Debug for SystemTest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemTest")
            .field("suite", &self.info.suite)
            .field("session", &self.info.session)
            .finish_non_exhaustive()
    }
}
