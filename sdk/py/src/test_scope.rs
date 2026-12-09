//! The `TestScope` Python class: one test's infrastructure and overrides, as
//! the core's [`encore_sdk_core::test_scope`] holds them. Which test a call
//! belongs to is the pure-Python `encore.testing`'s to work out; this hands
//! it the scope's resources as the handles the SDK uses everywhere else.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use encore_sdk_core::Runtime as CoreRuntime;
use encore_sdk_core::pubsub as core_pubsub;
use encore_sdk_core::system_test::{NotSettled, Outcome};
use encore_sdk_core::test_scope::{Published, TestScope as CoreScope};
use pyo3::exceptions::{PyTimeoutError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;

use crate::clickhouse::ClickHouseDatabase;
use crate::error::to_pyerr;
use crate::object::Bucket;
use crate::postgres::PostgresHandle;
use crate::pubsub::PubSubMessage;
use crate::redis::RedisDatabase;

/// One test's infrastructure: its own instances of the app's databases,
/// buckets and Redis databases, each provisioned when the test first uses
/// it, what it published, and the values it gave secrets and configs.
/// Released by `end`.
#[pyclass(frozen)]
pub struct TestScope {
    rt: Arc<CoreRuntime>,
    /// `None` once ended.
    scope: Mutex<Option<Arc<CoreScope>>>,
}

impl TestScope {
    pub(crate) fn new(rt: Arc<CoreRuntime>, scope: Arc<CoreScope>) -> Self {
        Self {
            rt,
            scope: Mutex::new(Some(scope)),
        }
    }

    /// The core's scope, unless the test has ended.
    pub(crate) fn core(&self) -> PyResult<Arc<CoreScope>> {
        self.scope
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| {
                to_pyerr("the test has already ended and its infrastructure has been released")
            })
    }
}

/// An error of the core's test scope: a test that cannot start from what it
/// asks for, or infrastructure that could not be provisioned. With its
/// causes, as `anyhow` writes them.
pub(crate) fn scope_err(err: impl std::fmt::Display) -> PyErr {
    to_pyerr(format!("{err:#}"))
}

/// What a system test's calls and messages carry of the test: its field's
/// value, and its span as a 25-byte context and tracestate.
type Carried<'py> = (String, Option<(Bound<'py, PyBytes>, String)>);

/// An error of asking a system test's session: a `TimeoutError` for an app
/// that did not settle, which says what was still under way.
fn session_err(not_settled: bool, err: impl std::fmt::Display) -> PyErr {
    match not_settled {
        true => PyTimeoutError::new_err(format!("{err:#}")),
        false => scope_err(err),
    }
}

/// How long a wait may take, from seconds.
fn wait(timeout: Option<f64>) -> PyResult<Option<Duration>> {
    timeout
        .map(|seconds| {
            Duration::try_from_secs_f64(seconds)
                .map_err(|_| PyValueError::new_err(format!("invalid timeout duration: {seconds}")))
        })
        .transpose()
}

/// A message a test published, as a subscription's handler is handed one.
fn message(published: Published, attempt: u32) -> PubSubMessage {
    let message = core_pubsub::Message {
        id: published.id,
        publish_time: published.publish_time.into(),
        attempt,
        ordering_key: published.ordering_key,
        data: core_pubsub::MessageData {
            attrs: published.attributes,
            raw_body: published.payload,
        },
    };
    PubSubMessage::new(Arc::new(message), None)
}

#[pymethods]
impl TestScope {
    /// The scope's id: the instance id its resources are provisioned under.
    #[getter]
    fn id(&self) -> PyResult<String> {
        Ok(self.core()?.id().to_string())
    }

    /// Whether the test has ended.
    #[getter]
    fn ended(&self) -> bool {
        self.scope
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
    }

    /// Ends the test: its resources are released once nothing else holds
    /// the scope. Ending it again does nothing.
    #[pyo3(signature = () -> "None")]
    pub(crate) fn end(&self, py: Python<'_>) {
        let scope = self.scope.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Releasing waits on the daemon.
        py.detach(move || drop(scope));
    }

    /// Makes the test's resources start from the fixture `fixture`, built
    /// already, or from their initial state for None. Raises once the test
    /// has used a resource, unless it is what they started from.
    #[pyo3(signature = (fixture) -> "None")]
    fn use_fixture(&self, fixture: Option<&str>) -> PyResult<()> {
        self.core()?.use_fixture(fixture).map_err(scope_err)
    }

    /// The test's read-write handle on its instance of the database `name`.
    /// The instance is provisioned when the handle is first used.
    #[pyo3(signature = (name) -> "PostgresHandle")]
    fn sql_database(&self, name: String) -> PyResult<PostgresHandle> {
        Ok(PostgresHandle::for_test(self.core()?, name.into()))
    }

    /// The test's write handle on its instance of the ClickHouse database
    /// `name`. The instance is provisioned when the handle is first used.
    #[pyo3(signature = (name) -> "ClickHouseDatabase")]
    fn clickhouse_database(&self, name: String) -> PyResult<ClickHouseDatabase> {
        Ok(ClickHouseDatabase::for_test(self.core()?, name.into()))
    }

    /// The test's instance of the bucket `name`, provisioned now if this is
    /// the test's first use of it.
    #[pyo3(signature = (name) -> "Bucket")]
    fn bucket(&self, py: Python<'_>, name: String) -> PyResult<Bucket> {
        let scope = self.core()?;
        let bucket = py
            .detach(move || scope.bucket(&name.into()))
            .map_err(scope_err)?;
        Ok(Bucket::new(bucket))
    }

    /// The test's handle on its instance of the Redis database `name`,
    /// provisioned now if this is the test's first use of it.
    #[pyo3(signature = (name) -> "RedisDatabase")]
    fn redis_database(&self, py: Python<'_>, name: String) -> PyResult<RedisDatabase> {
        let scope = self.core()?;
        let client = py
            .detach(move || {
                // The client is made in a Tokio context.
                let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
                scope.redis(&name.into())
            })
            .map_err(scope_err)?;
        Ok(RedisDatabase::from_client((*client).clone()))
    }

    /// Records a message the test published to the topic `topic`, with the
    /// Request Context fields the runtime would have sent it with, and
    /// returns its id. It is sent nowhere.
    #[pyo3(signature = (topic, payload, attributes, ordering_key=None) -> "str")]
    fn record_published(
        &self,
        topic: &str,
        payload: Vec<u8>,
        mut attributes: HashMap<String, String>,
        ordering_key: Option<String>,
    ) -> PyResult<String> {
        self.rt.reqctx_fields().retain_published(&mut attributes);
        Ok(self
            .core()?
            .record_published(topic, payload, attributes, ordering_key))
    }

    /// What the test has published to the topic `topic`, in order.
    #[pyo3(signature = (topic) -> "list[PubSubMessage]")]
    fn published(&self, topic: &str) -> PyResult<Vec<PubSubMessage>> {
        Ok(self
            .core()?
            .published(topic)
            .into_iter()
            .map(|published| message(published, 1))
            .collect())
    }

    /// The next message the test published to `topic` that `subscription`
    /// has not handled and its filter matches, with its delivery attempt; or
    /// None once it has handled them all. Settle it with `settle_delivery`.
    #[pyo3(signature = (topic, subscription) -> "typing.Optional[PubSubMessage]")]
    fn next_delivery(&self, topic: &str, subscription: &str) -> PyResult<Option<PubSubMessage>> {
        Ok(self
            .core()?
            .next_delivery(topic, subscription)
            .map(|delivery| message(delivery.message, delivery.attempt)))
    }

    /// Settles the message `next_delivery` last handed `subscription`: past
    /// it once handled, or handed over again, as its next attempt, if not.
    #[pyo3(signature = (topic, subscription, handled) -> "None")]
    fn settle_delivery(&self, topic: &str, subscription: &str, handled: bool) -> PyResult<()> {
        self.core()?.settle_delivery(topic, subscription, handled);
        Ok(())
    }

    /// What a system test's calls and messages carry of the test, for those
    /// whose context does not hold it already: the value of the Request
    /// Context field `encore-test`, in a field's wire form, and the test's
    /// span, as its 25-byte context and tracestate, where the process
    /// records spans. None for any other test.
    #[pyo3(signature = () -> "typing.Optional[tuple[str, typing.Optional[tuple[bytes, str]]]]")]
    fn carried<'py>(&self, py: Python<'py>) -> PyResult<Option<Carried<'py>>> {
        let scope = self.core()?;
        Ok(scope.carry().map(|carried| {
            let span = carried.context_bytes().map(|context| {
                (
                    PyBytes::new(py, &context),
                    carried.tracestate().unwrap_or_default(),
                )
            });
            (carried.field.to_string(), span)
        }))
    }

    /// The headers that make a request part of a system test, as lowercase
    /// names and values: the field `encore-test`, and the test's span as
    /// `traceparent` and `tracestate`. Empty for any other test.
    #[pyo3(signature = () -> "list[tuple[str, str]]")]
    fn headers(&self) -> PyResult<Vec<(String, String)>> {
        Ok(self
            .core()?
            .carry()
            .map(|carried| carried.headers())
            .unwrap_or_default())
    }

    /// Waits until nothing the tests set in motion is still running or
    /// queued in the test session, for at most `timeout` seconds, 30 for
    /// None. Blocks until the daemon answers.
    ///
    /// Raises:
    ///     TimeoutError: The app did not settle: it says what was still
    ///         under way.
    #[pyo3(signature = (timeout=None) -> "None")]
    fn settled(&self, py: Python<'_>, timeout: Option<f64>) -> PyResult<()> {
        let scope = self.core()?;
        let timeout = wait(timeout)?;
        py.detach(move || scope.settled(timeout))
            .map_err(|err| session_err(err.downcast_ref::<NotSettled>().is_some(), err))
    }

    /// What the test session recorded for the test so far, as the JSON of
    /// the core's `Telemetry::to_json`: with `settle`, once the session has
    /// settled, as `settled` waits for it. Blocks until the daemon answers.
    ///
    /// Raises:
    ///     TimeoutError: The app did not settle: it says what was still
    ///         under way.
    #[pyo3(signature = (settle, timeout=None) -> "str")]
    fn telemetry(&self, py: Python<'_>, settle: bool, timeout: Option<f64>) -> PyResult<String> {
        let scope = self.core()?;
        let timeout = wait(timeout)?;
        py.detach(move || {
            scope
                .telemetry(settle, timeout)
                .map(|recorded| recorded.to_json())
        })
        .map_err(|err| session_err(err.downcast_ref::<NotSettled>().is_some(), err))
    }

    /// The test's browser, which the test session runs for it, as JSON
    /// (`ws_endpoint`, `urls`, `recording`, `steps_url`): started the first
    /// time the test
    /// asks, the same one after that. `options` is JSON of how the test
    /// wants it (`record`, `args`, `width`, `height`), or empty. Blocks
    /// until the browser has started.
    #[pyo3(signature = (options="") -> "str")]
    fn browser(&self, py: Python<'_>, options: &str) -> PyResult<String> {
        let scope = self.core()?;
        let options = options.to_string();
        py.detach(move || {
            let options = encore_sdk_core::system_test::BrowserOptions::from_json(&options)?;
            scope.browser(&options).map(|browser| browser.to_json())
        })
        .map_err(|err| session_err(false, err))
    }

    /// Says how the test ended, `passed`, `failed` or `skipped`, for a
    /// system test's session to record when the test ends.
    #[pyo3(signature = (outcome) -> "None")]
    fn set_outcome(&self, outcome: &str) -> PyResult<()> {
        let outcome = match outcome {
            "passed" => Outcome::Passed,
            "failed" => Outcome::Failed,
            "skipped" => Outcome::Skipped,
            other => {
                return Err(PyValueError::new_err(format!(
                    "invalid test outcome {other:?}: expected 'passed', 'failed', or 'skipped'"
                )));
            }
        };
        self.core()?.set_outcome(outcome);
        Ok(())
    }

    /// Gives the secret `name` a value for this test, in place of the app's.
    #[pyo3(signature = (name, value) -> "None")]
    fn set_secret(&self, name: &str, value: Vec<u8>) -> PyResult<()> {
        self.core()?.set_secret(name, value);
        Ok(())
    }

    /// The value the test has given the secret `name`, if it has.
    #[pyo3(signature = (name) -> "typing.Optional[bytes]")]
    fn secret(&self, name: &str) -> PyResult<Option<Vec<u8>>> {
        Ok(self.core()?.secret(name).map(|value| value.to_vec()))
    }

    /// Gives the config `name` — an app-wide one if `shared` — a value for
    /// this test, as JSON text, once it satisfies the config's schema.
    /// Returns the value as the runtime holds it, with a placeholder where
    /// each secret field goes.
    ///
    /// Raises:
    ///     ValueError: The value is not JSON, or does not satisfy the schema.
    #[pyo3(signature = (name, value) -> "str")]
    fn set_config(&self, name: &str, value: &str) -> PyResult<String> {
        let value: serde_json::Value = serde_json::from_str(value)
            .map_err(|err| PyValueError::new_err(format!("invalid JSON: {err}")))?;
        let value = self.core()?.set_config(name, value).map_err(|errors| {
            PyValueError::new_err(format!(
                "the value for config {name:?} does not satisfy its schema: {}",
                errors.join("; ")
            ))
        })?;
        Ok(value.to_string())
    }

    /// The value the test has given the config `name`, as `set_config`
    /// returned it, if it has.
    #[pyo3(signature = (name) -> "typing.Optional[str]")]
    fn config(&self, name: &str) -> PyResult<Option<String>> {
        Ok(self.core()?.config(name).map(|value| value.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    #[test]
    fn a_published_message_is_handed_over_with_its_attempt() {
        let published = Published {
            id: "id".into(),
            payload: b"{}".to_vec(),
            attributes: HashMap::from([("region".into(), "eu".into())]),
            ordering_key: Some("ada".into()),
            publish_time: SystemTime::UNIX_EPOCH,
        };
        let native = message(published, 2);
        let inner = native.inner();
        assert_eq!(inner.id, "id");
        assert_eq!(inner.attempt, 2);
        assert_eq!(inner.ordering_key.as_deref(), Some("ada"));
        assert_eq!(inner.data.attrs["region"], "eu");
        assert_eq!(inner.data.raw_body, b"{}");
        assert_eq!(inner.publish_time.timestamp(), 0);
    }
}
