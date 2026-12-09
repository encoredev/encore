//! Native Pub/Sub bindings. Python owns payload decoding and subscription startup.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use encore_sdk_core::telemetry::{SpanContext, SpanContextExt};
use encore_sdk_core::{api, pubsub as core};
use futures::future::{BoxFuture, FutureExt, Shared};
use pyo3::exceptions::{PyRuntimeError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};
use pyo3_async_runtimes::TaskLocals;
use pyo3_async_runtimes::tokio::get_current_locals;

use crate::aio::{self, future_into_py, into_future};
use crate::error::to_pyerr;
use crate::telemetry::parent_context;

#[pyclass]
pub struct PubSubTopic {
    topic: core::TopicObj,
}

#[pyclass]
pub struct PubSubMessage {
    inner: Arc<core::Message>,
    /// The context its handler runs in: its delivery span's.
    span_ctx: Option<SpanContext>,
}

#[pyclass]
pub struct PubSubSubscriptionConfig {
    pub(crate) topic_name: String,
    pub(crate) subscription_name: String,
    handler: Py<PyAny>,
}

#[pyclass]
pub struct PubSubSubscription {
    sub: Arc<core::SubscriptionObj>,
    handler: Py<PyAny>,
    /// Once subscribed.
    consumer: Mutex<Option<Consumer>>,
}

/// A subscription's handler, as the core has it, and its consumption.
struct Consumer {
    handler: Arc<PythonSubscriptionHandler>,
    /// Ends with the subscription, at shutdown. The subscription runs as a
    /// task of its own: an awaitable of it that is cancelled stops waiting,
    /// not consuming.
    consuming: Shared<BoxFuture<'static, api::APIResult<()>>>,
}

#[derive(Debug)]
struct PythonSubscriptionHandler {
    handler: Py<PyAny>,
    /// The loop the handler runs on: the last one it was subscribed on.
    locals: Mutex<TaskLocals>,
}

impl PubSubTopic {
    pub fn new(topic: core::TopicObj) -> Self {
        Self { topic }
    }
}

impl PubSubMessage {
    pub fn new(inner: Arc<core::Message>, span_ctx: Option<SpanContext>) -> Self {
        let span_ctx = span_ctx.filter(SpanContext::is_valid);
        Self { inner, span_ctx }
    }

    #[cfg(test)]
    pub(crate) fn inner(&self) -> &core::Message {
        &self.inner
    }
}

impl PubSubSubscription {
    pub fn new(
        sub: Arc<core::SubscriptionObj>,
        config: &PubSubSubscriptionConfig,
        py: Python<'_>,
    ) -> Self {
        Self {
            sub,
            handler: config.handler.clone_ref(py),
            consumer: Mutex::new(None),
        }
    }
}

#[pymethods]
impl PubSubTopic {
    /// Publish raw payload bytes with optional attributes, and the ordering key
    /// an ordered topic's message needs.
    #[pyo3(signature = (payload, attributes, source=None, *, ordering_key=None) -> "typing.Awaitable[str]")]
    fn publish<'py>(
        &self,
        py: Python<'py>,
        payload: Vec<u8>,
        attributes: HashMap<String, String>,
        source: Option<&[u8]>,
        ordering_key: Option<String>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let fut = {
            let _guard = parent_context(source).attach();
            self.topic.publish(payload, attributes, ordering_key)
        };
        future_into_py(py, async move { fut.await.map_err(to_pyerr) })
    }

    /// Publish up to 1000 messages, each as `(payload, attributes,
    /// ordering_key)`, answering for each in order with `(id, None)` or
    /// `(None, why it failed)`. It is not atomic. It raises, and publishes
    /// nothing, when the whole batch is refused.
    #[pyo3(signature = (messages, source=None) -> "typing.Awaitable[list[tuple[str | None, str | None]]]")]
    fn publish_batch<'py>(
        &self,
        py: Python<'py>,
        messages: Vec<BatchEntry>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        core::check_batch_size(messages.len()).map_err(to_pyerr)?;
        let messages = messages
            .into_iter()
            .map(|(payload, attrs, ordering_key)| core::OutgoingMessage {
                payload,
                attrs,
                ordering_key,
            })
            .collect();
        let fut = {
            let _guard = parent_context(source).attach();
            self.topic.publish_batch(messages)
        };
        future_into_py(py, async move {
            let results = fut.await.map_err(to_pyerr)?;
            Ok(results
                .into_iter()
                .map(|result| match result {
                    Ok(id) => (Some(id), None),
                    Err(err) => (None, Some(err.to_string())),
                })
                .collect::<Vec<(Option<String>, Option<String>)>>())
        })
    }
}

/// A message of a batch: its payload, attributes and ordering key.
type BatchEntry = (Vec<u8>, HashMap<String, String>, Option<String>);

#[pymethods]
impl PubSubMessage {
    /// The unique message id assigned by the cloud provider.
    #[getter]
    fn id(&self) -> String {
        self.inner.id.clone()
    }

    /// The raw message payload, without JSON decoding.
    #[getter]
    fn data<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.inner.data.raw_body)
    }

    /// The attributes supplied when publishing the message.
    #[getter]
    fn attributes(&self) -> HashMap<String, String> {
        self.inner.data.attrs.clone()
    }

    /// The key it was published with, on an ordered topic.
    #[getter]
    fn ordering_key(&self) -> Option<String> {
        self.inner.ordering_key.clone()
    }

    /// The delivery attempt, starting at one.
    #[getter]
    fn delivery_attempt(&self) -> u32 {
        self.inner.attempt
    }

    /// The UTC publication time, or None if the provider did not supply it.
    #[getter]
    fn publish_time(&self) -> DateTime<Utc> {
        self.inner.publish_time
    }

    /// The 25-byte context of the span its handler runs in, or None when
    /// there is none.
    #[getter]
    fn span_context<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        self.span_ctx
            .as_ref()
            .map(|ctx| PyBytes::new(py, &ctx.to_bytes()))
    }

    /// The W3C tracestate of the span its handler runs in, carrying Encore's
    /// propagation mark; empty when there is none.
    #[getter]
    fn tracestate(&self) -> String {
        self.span_ctx
            .as_ref()
            .map(|ctx| ctx.trace_state().header())
            .unwrap_or_default()
    }
}

#[pymethods]
impl PubSubSubscriptionConfig {
    #[new]
    #[pyo3(signature = (*, topic_name, subscription_name, handler: "typing.Callable[[PubSubMessage], typing.Awaitable[None]]") -> "PubSubSubscriptionConfig")]
    fn new(
        topic_name: String,
        subscription_name: String,
        handler: Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        if !handler.is_callable() {
            return Err(PyTypeError::new_err(
                "subscription handler must be callable",
            ));
        }
        Ok(Self {
            topic_name,
            subscription_name,
            handler: handler.unbind(),
        })
    }
}

#[pymethods]
impl PubSubSubscription {
    /// Consume messages on the calling asyncio loop until subscription shutdown.
    /// Handler completion acknowledges a message; exceptions propagate to the core
    /// so the provider can apply its retry policy. Subscribing again moves the
    /// handler to the calling loop: the subscription has one handler.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn subscribe<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        // Capture the loop at subscription startup, not module-level declaration.
        let locals = get_current_locals(py)?;
        let consuming = {
            let mut consumer = self.consumer.lock().unwrap_or_else(|p| p.into_inner());
            match &*consumer {
                Some(consumer) => {
                    *consumer
                        .handler
                        .locals
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = locals;
                    consumer.consuming.clone()
                }
                None => {
                    let handler = Arc::new(PythonSubscriptionHandler {
                        handler: self.handler.clone_ref(py),
                        locals: Mutex::new(locals),
                    });
                    let sub = self.sub.clone();
                    let core_handler = handler.clone();
                    let task = pyo3_async_runtimes::tokio::get_runtime()
                        .spawn(async move { sub.subscribe(core_handler).await });
                    let consuming = async move {
                        task.await
                            .unwrap_or_else(|err| Err(api::Error::internal(err)))
                    }
                    .boxed()
                    .shared();
                    *consumer = Some(Consumer {
                        handler,
                        consuming: consuming.clone(),
                    });
                    consuming
                }
            }
        };
        future_into_py(py, async move { consuming.await.map_err(to_pyerr) })
    }
}

impl core::SubscriptionHandler for PythonSubscriptionHandler {
    fn handle_message(
        &self,
        message: Arc<core::Message>,
        span_ctx: SpanContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
        // The async handler's body runs on the captured Python loop, which
        // attaches the span's context and the message's Request Context.
        let future = aio::attach_or_err(|py| {
            let locals = self
                .locals
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            // Until it is subscribed on another loop: the handler's coroutine
            // would never run.
            if aio::is_closed(&locals.event_loop(py)) {
                return Err(PyRuntimeError::new_err(
                    "the asyncio event loop that started this subscription is closed",
                ));
            }
            let message = PubSubMessage::new(message, Some(span_ctx));
            let awaitable = self.handler.call1(py, (message,))?;
            into_future(&locals, awaitable.into_bound(py))
        });
        Box::pin(async move {
            let future = future.map_err(handler_error)?;
            future.await.map_err(handler_error)?;
            Ok(())
        })
    }
}

/// What a handler raised, for the core to record on the delivery's span and
/// log: the exception's type, message and traceback, as a request's span
/// has them.
fn handler_error(error: PyErr) -> api::Error {
    // Described in Python, unless the interpreter is exiting.
    let (internal_message, exception) =
        match aio::attach(|py| (error.to_string(), exception(py, &error))) {
            Some((message, exception)) => (message, Some(Box::new(exception))),
            None => ("the interpreter is exiting".into(), None),
        };
    api::Error {
        code: api::ErrCode::Internal,
        message: api::ErrCode::Internal.default_public_message().into(),
        internal_message: Some(internal_message),
        stack: None,
        details: None,
        exception,
    }
}

/// `error` as OpenTelemetry records an exception: its type's qualified
/// name, `str()` of it, and `traceback.format_exception()` of it.
fn exception(py: Python<'_>, error: &PyErr) -> api::Exception {
    let value = error.value(py);
    let type_name = value
        .get_type()
        .qualname()
        .map(|name| name.to_string())
        .unwrap_or_else(|_| "Exception".into());
    let message = value
        .str()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stacktrace = (|| -> PyResult<String> {
        let lines = py.import("traceback")?.call_method1(
            "format_exception",
            (value.get_type(), value, value.getattr("__traceback__")?),
        )?;
        PyString::new(py, "")
            .call_method1("join", (lines,))?
            .extract()
    })()
    .ok();
    api::Exception {
        type_name,
        message,
        stacktrace,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_s_ordering_key_is_the_one_it_was_delivered_with() {
        for key in [Some("customer-123"), None] {
            let message = Arc::new(core::Message {
                id: "message-id".into(),
                publish_time: Utc::now(),
                attempt: 1,
                ordering_key: key.map(str::to_owned),
                data: core::MessageData {
                    attrs: HashMap::from([("customer_id".into(), "other".into())]),
                    raw_body: Vec::new(),
                },
            });
            let native = PubSubMessage::new(message, None);
            assert_eq!(native.ordering_key().as_deref(), key);
            assert_eq!(native.attributes()["customer_id"], "other");
        }
    }
}
