//! Tests, for `@encore.dev/sdk/testing`: the core's test scopes
//! (`encore_sdk_core::test_scope`), one per test, each with its own instances
//! of the app's databases, buckets and Redis databases, what it published,
//! and the values it gave secrets and configs. Which test a call belongs to
//! is the SDK's to work out; this hands it the scope's handles.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use encore_sdk_core::system_test::{
    BrowserOptions, Outcome, SystemTest as CoreSystemTest, TEST_FIELD,
};
use encore_sdk_core::test_scope::{
    Carried, FixtureBuild, MAX_DELIVERIES, Published, TestScope as CoreScope,
};
use napi::bindgen_prelude::Buffer;
use napi::{Error, Status};
use napi_derive::napi;

use crate::clickhouse::ClickHouseDatabase;
use crate::objects::Bucket;
use crate::postgres::SQLDatabase;
use crate::redis::RedisDatabase;

/// The tests of a runtime in test mode.
#[napi]
pub struct TestScopes {
    runtime: Arc<encore_sdk_core::Runtime>,
}

impl TestScopes {
    pub(crate) fn new(runtime: Arc<encore_sdk_core::Runtime>) -> Self {
        Self { runtime }
    }
}

/// The core's scopes: the runtime has them, as only one in test mode is made
/// into a `TestScopes`.
fn scopes(runtime: &encore_sdk_core::Runtime) -> &encore_sdk_core::test_scope::TestScopes {
    runtime
        .test_scopes()
        .expect("a TestScopes is only made for a runtime in test mode")
}

#[napi]
impl TestScopes {
    /// Begins a test: a scope with no resources yet, each provisioned when the
    /// test first asks for it. `name` is for diagnostics only.
    #[napi]
    pub fn begin(&self, name: Option<String>) -> TestScope {
        let scope = scopes(&self.runtime).begin(name.as_deref());
        TestScope::new(self.runtime.clone(), scope)
    }

    /// The most messages one `deliver` hands a subscription: more is a handler
    /// that publishes to its own topic for ever.
    #[napi(getter)]
    pub fn max_deliveries(&self) -> u32 {
        MAX_DELIVERIES as u32
    }

    /// The test session the process's tests run against, when they are
    /// system tests: null for the tests of a service.
    #[napi]
    pub fn system(&self) -> Option<SystemTest> {
        scopes(&self.runtime).system().map(|system| SystemTest {
            system: system.clone(),
        })
    }

    /// Asks for the fixture `name`, which starts from the fixture `parent` if
    /// there is one. Resolves to null once it is built — by this process or
    /// another, which it waits for — or to a scope to build it in: run the
    /// fixture's setup with its resources, then `saveFixture`, or
    /// `failFixture` if the setup fails.
    #[napi]
    pub async fn acquire_fixture(
        &self,
        name: String,
        parent: Option<String>,
    ) -> napi::Result<Option<TestScope>> {
        let runtime = self.runtime.clone();
        let acquired =
            blocking(move || scopes(&runtime).acquire_fixture(&name, parent.as_deref())).await?;
        Ok(match acquired {
            FixtureBuild::Ready => None,
            FixtureBuild::Build(scope) => Some(TestScope::new(self.runtime.clone(), scope)),
        })
    }

    /// Gives up building the fixture `name`, with the reason to show whoever
    /// is waiting for it.
    #[napi]
    pub fn fail_fixture(&self, name: String, message: String) {
        scopes(&self.runtime).fail_fixture(&name, &message);
    }
}

/// The test session a system test's process runs against.
#[napi]
pub struct SystemTest {
    system: Arc<CoreSystemTest>,
}

#[napi]
impl SystemTest {
    /// The suite the process's tests are of.
    #[napi(getter)]
    pub fn suite(&self) -> String {
        self.system.suite().to_string()
    }

    /// The test session's id, as `encore run list` lists it.
    #[napi(getter)]
    pub fn session(&self) -> String {
        self.system.session().to_string()
    }

    /// The session's service proxy: `/<service>/…` there reaches the service.
    #[napi(getter)]
    pub fn proxy_url(&self) -> String {
        self.system.proxy_url().to_string()
    }

    /// The URL of the gateway or frontend `name` in the session, or null if
    /// the app has neither.
    #[napi]
    pub fn url(&self, name: String) -> Option<String> {
        self.system.url(&name).map(str::to_string)
    }

    /// The names of the session's gateways, sorted.
    #[napi]
    pub fn gateways(&self) -> Vec<String> {
        let mut names: Vec<String> = self.system.gateway_urls().keys().cloned().collect();
        names.sort_unstable();
        names
    }
}

/// What a system test's calls and messages carry of the test, for those
/// whose context does not already hold it.
#[napi(object)]
pub struct TestCarried {
    /// The name of the Request Context field that holds the test's id.
    pub field_name: String,
    /// The field's value, in a field's wire form.
    pub field: String,
    /// The headers a call made for the test carries, by lowercase name: the
    /// field, and the test's span as `traceparent` and `tracestate`.
    pub headers: HashMap<String, String>,
    /// The test's span as a `traceparent`, where the process records spans.
    pub traceparent: Option<String>,
    /// The `tracestate` that goes with it.
    pub tracestate: Option<String>,
}

impl From<Carried<'_>> for TestCarried {
    fn from(carried: Carried<'_>) -> Self {
        Self {
            field_name: TEST_FIELD.to_string(),
            field: carried.field.to_string(),
            headers: carried.headers().into_iter().collect(),
            traceparent: carried.traceparent(),
            tracestate: carried.tracestate(),
        }
    }
}

/// One test's infrastructure and overrides, until it ends.
#[napi]
pub struct TestScope {
    runtime: Arc<encore_sdk_core::Runtime>,
    /// `None` once the test has ended.
    scope: Mutex<Option<Arc<CoreScope>>>,
}

impl TestScope {
    fn new(runtime: Arc<encore_sdk_core::Runtime>, scope: Arc<CoreScope>) -> Self {
        Self {
            runtime,
            scope: Mutex::new(Some(scope)),
        }
    }

    fn scope(&self) -> napi::Result<Arc<CoreScope>> {
        self.scope
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                Error::new(
                    Status::GenericFailure,
                    "test has already ended and its resources have been released",
                )
            })
    }
}

/// A message a test published.
#[napi(object)]
pub struct TestPublished {
    pub id: String,
    pub data: Buffer,
    pub attributes: HashMap<String, String>,
    pub ordering_key: Option<String>,
    /// When it was published, in milliseconds since the Unix epoch.
    pub publish_time: f64,
}

impl From<Published> for TestPublished {
    fn from(msg: Published) -> Self {
        let publish_time = msg
            .publish_time
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        Self {
            id: msg.id,
            data: msg.payload.into(),
            attributes: msg.attributes,
            ordering_key: msg.ordering_key,
            publish_time,
        }
    }
}

/// A message to hand a subscription's handler, and which delivery of it this
/// is: 1 the first time.
#[napi(object)]
pub struct TestDelivery {
    pub message: TestPublished,
    pub attempt: u32,
}

#[napi]
impl TestScope {
    /// The scope's id: what its resources are provisioned under.
    #[napi(getter)]
    pub fn id(&self) -> napi::Result<String> {
        Ok(self.scope()?.id().to_string())
    }

    /// What the test's calls and messages carry of it, when it is a system
    /// test: null for a service's test.
    #[napi]
    pub fn carried(&self) -> napi::Result<Option<TestCarried>> {
        Ok(self.scope()?.carry().map(TestCarried::from))
    }

    /// Resolves once nothing the tests set in motion is still running or
    /// queued in the test session, waiting for at most `timeoutMs`, or the
    /// core's 30 seconds. Rejects, saying what was still under way, if it did
    /// not settle in time, and for a test that is no system test.
    #[napi]
    pub async fn settled(&self, timeout_ms: Option<f64>) -> napi::Result<()> {
        let scope = self.scope()?;
        let timeout = timeout(timeout_ms);
        blocking(move || scope.settled(timeout)).await
    }

    /// What the test session recorded for the test so far, as the JSON of
    /// the core's model (`Telemetry::to_json`): once the session has settled
    /// with `settle`, waiting as `settled` does. Rejects for a test that is no
    /// system test.
    #[napi]
    pub async fn telemetry(&self, settle: bool, timeout_ms: Option<f64>) -> napi::Result<String> {
        let scope = self.scope()?;
        let timeout = timeout(timeout_ms);
        blocking(move || Ok(scope.telemetry(settle, timeout)?.to_json())).await
    }

    /// The test's browser, which the test session runs for it, as JSON
    /// (`wsEndpoint`, `urls`, `recording`, `stepsUrl`): started at the first ask, the
    /// same one after that. `record` says when what it records is kept
    /// (`"failed"`, `"all"` or `"off"`), `args` are more arguments for it,
    /// and `width` and `height` its window's size. Rejects for a test that
    /// is no system test.
    #[napi]
    pub async fn browser(
        &self,
        record: Option<String>,
        args: Option<Vec<String>>,
        width: Option<u32>,
        height: Option<u32>,
    ) -> napi::Result<String> {
        let scope = self.scope()?;
        let options = BrowserOptions {
            record,
            args: args.unwrap_or_default(),
            width: width.unwrap_or_default(),
            height: height.unwrap_or_default(),
        };
        blocking(move || {
            let browser = scope.browser(&options)?;
            Ok(serde_json::json!({
                "wsEndpoint": browser.ws_endpoint,
                "urls": browser.urls,
                "recording": browser.recording,
                "stepsUrl": browser.steps_url,
            })
            .to_string())
        })
        .await
    }

    /// Says how the test ended, for the session to record when the test
    /// ends: `"passed"`, `"failed"` or `"skipped"`. Nothing for a test that is
    /// no system test.
    #[napi(ts_args_type = "outcome: 'passed' | 'failed' | 'skipped'")]
    pub fn set_outcome(&self, outcome: String) -> napi::Result<()> {
        self.scope()?.set_outcome(match outcome.as_str() {
            "passed" => Outcome::Passed,
            "failed" => Outcome::Failed,
            "skipped" => Outcome::Skipped,
            _ => Outcome::Unknown,
        });
        Ok(())
    }

    /// Ends the test: its resources are released, unless they are a
    /// fixture's. Its handles fail from then on.
    #[napi]
    pub fn end(&self) {
        let scope = self.scope.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(scope) = scope {
            // Releasing sends to the daemon, from the runtime's threads.
            let _guard = self.runtime.tokio_handle().enter();
            drop(scope);
        }
    }

    /// Makes the test's resources start from the fixture `name`, which must be
    /// built, or from their initial state for null. Fails once the test has
    /// used a resource, unless it is what they started from.
    #[napi]
    pub fn use_fixture(&self, name: Option<String>) -> napi::Result<()> {
        self.scope()?
            .use_fixture(name.as_deref())
            .map_err(infra_err)
    }

    /// Saves what the fixture's setup left in this scope's resources as the
    /// fixture `name`, ending the scope. Resolves once the daemon has saved
    /// them.
    #[napi]
    pub async fn save_fixture(&self, name: String) -> napi::Result<()> {
        let scope = self.scope()?;
        let runtime = self.runtime.clone();
        blocking(move || scopes(&runtime).save_fixture(&name, &scope)).await?;
        self.end();
        Ok(())
    }

    /// The test's instance of the database `name`, provisioned when first
    /// asked for.
    #[napi]
    pub fn sql_database(&self, name: String) -> napi::Result<SQLDatabase> {
        let scope = self.scope()?;
        let name = name.into();
        let _guard = self.runtime.tokio_handle().enter();
        let pool = scope.database(&name).map_err(infra_err)?;
        let db = self
            .runtime
            .postgres()
            .try_database_instance(&name, scope.id())
            .map_err(infra_err)?;
        Ok(SQLDatabase::with_pool(db, (*pool).clone()))
    }

    /// The test's instance of the ClickHouse database `name`, provisioned
    /// (and migrated) when first asked for.
    #[napi]
    pub fn clickhouse_database(&self, name: String) -> napi::Result<ClickHouseDatabase> {
        let scope = self.scope()?;
        let _guard = self.runtime.tokio_handle().enter();
        let db = scope.clickhouse(&name.into()).map_err(infra_err)?;
        Ok(ClickHouseDatabase::new(db))
    }

    /// The test's instance of the bucket `name`, provisioned when first asked
    /// for.
    #[napi]
    pub fn bucket(&self, name: String) -> napi::Result<Bucket> {
        let scope = self.scope()?;
        let _guard = self.runtime.tokio_handle().enter();
        let bucket = scope.bucket(&name.into()).map_err(infra_err)?;
        Ok(Bucket::new(bucket, self.runtime.tokio_handle().clone()))
    }

    /// The test's instance of the Redis database `name`, provisioned when
    /// first asked for.
    #[napi]
    pub fn redis_database(&self, name: String) -> napi::Result<RedisDatabase> {
        let scope = self.scope()?;
        let _guard = self.runtime.tokio_handle().enter();
        let client = scope.redis(&name.into()).map_err(infra_err)?;
        Ok(RedisDatabase::with_client(client))
    }

    /// Records a message the test published to the topic `topic`, returning
    /// its id. It is not sent: the test reads it back, or delivers it. Of the
    /// Request Context attributes it keeps those of fields declared with
    /// `pubsub`, as the runtime does when it publishes.
    #[napi]
    pub fn record_published(
        &self,
        topic: String,
        data: Buffer,
        mut attributes: HashMap<String, String>,
        ordering_key: Option<String>,
    ) -> napi::Result<String> {
        self.runtime
            .reqctx_fields()
            .retain_published(&mut attributes);
        Ok(self
            .scope()?
            .record_published(&topic, data.to_vec(), attributes, ordering_key))
    }

    /// What the test has published to the topic `topic`, in order.
    #[napi]
    pub fn published(&self, topic: String) -> napi::Result<Vec<TestPublished>> {
        Ok(self
            .scope()?
            .published(&topic)
            .into_iter()
            .map(TestPublished::from)
            .collect())
    }

    /// The next message the test published to `topic` that `subscription`
    /// has not handled and its filter matches, or null. Settle it with
    /// `settleDelivery` before asking for the next.
    #[napi]
    pub fn next_delivery(
        &self,
        topic: String,
        subscription: String,
    ) -> napi::Result<Option<TestDelivery>> {
        Ok(self
            .scope()?
            .next_delivery(&topic, &subscription)
            .map(|delivery| TestDelivery {
                message: delivery.message.into(),
                attempt: delivery.attempt,
            }))
    }

    /// Settles the message `nextDelivery` last handed `subscription`: past it
    /// if `handled`, or handed over again next time, as its next attempt.
    #[napi]
    pub fn settle_delivery(
        &self,
        topic: String,
        subscription: String,
        handled: bool,
    ) -> napi::Result<()> {
        self.scope()?
            .settle_delivery(&topic, &subscription, handled);
        Ok(())
    }

    /// Gives the secret `name` a value for this test.
    #[napi]
    pub fn set_secret(&self, name: String, value: Buffer) -> napi::Result<()> {
        self.scope()?.set_secret(&name, value.to_vec());
        Ok(())
    }

    /// The value the test has given the secret `name`, if it has.
    #[napi]
    pub fn secret(&self, name: String) -> napi::Result<Option<Buffer>> {
        Ok(self.scope()?.secret(&name).map(|v| v.to_vec().into()))
    }

    /// Gives the config `name` a value for this test, once it satisfies the
    /// config's schema. A config name has one scope across the app, so it is
    /// the name alone. `value` and what it returns are JSON text: the value as
    /// the runtime holds it, with placeholders for its secret fields.
    #[napi]
    pub fn set_config(&self, name: String, value: String) -> napi::Result<String> {
        let value: serde_json::Value = serde_json::from_str(&value)
            .map_err(|e| Error::new(Status::InvalidArg, format!("invalid JSON: {e}")))?;
        let value = self.scope()?.set_config(&name, value).map_err(|errors| {
            Error::new(
                Status::InvalidArg,
                format!(
                    "the value for config {name:?} does not satisfy its schema: {}",
                    errors.join("; ")
                ),
            )
        })?;
        Ok(value.to_string())
    }

    /// The value the test has given a config, as JSON text, if it has.
    #[napi]
    pub fn config(&self, name: String) -> napi::Result<Option<String>> {
        Ok(self.scope()?.config(&name).map(|v| v.to_string()))
    }
}

/// An error of the core's test scope: a test that cannot start from what it
/// asks for, or infrastructure that could not be provisioned.
fn infra_err(err: anyhow::Error) -> Error {
    Error::new(Status::GenericFailure, format!("{err:#}"))
}

/// A wait given in milliseconds, if one is given.
fn timeout(ms: Option<f64>) -> Option<Duration> {
    ms.filter(|ms| ms.is_finite() && *ms >= 0.0)
        .map(|ms| Duration::from_secs_f64(ms / 1000.0))
}

/// Runs work that waits on the daemon off the JavaScript thread.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> napi::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Error::new(Status::GenericFailure, e.to_string()))?
        .map_err(infra_err)
}
