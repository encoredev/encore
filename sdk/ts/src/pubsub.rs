use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use napi::bindgen_prelude::Buffer;
use napi::{Env, Error, JsDate, JsFunction, JsObject, JsUnknown, NapiRaw, NapiValue, Status};
use napi_derive::napi;

use encore_sdk_core::pubsub::{SubscriptionObj, TopicObj};
use encore_sdk_core::telemetry::{SpanContext, SpanContextExt};
use encore_sdk_core::{api, pubsub};

use crate::error::{coerce_to_api_error, js_exception};
use crate::napi_util::{OnceSender, PromiseHandler, await_promise};
use crate::telemetry::parent_context;
use crate::threadsafe_function::{ThreadSafeCallContext, ThreadsafeFunction};

#[napi]
pub struct PubSubTopic {
    topic: TopicObj,
}

#[napi]
impl PubSubTopic {
    pub(crate) fn new(topic: TopicObj) -> Self {
        Self { topic }
    }

    /// Publish a message. `data` is the raw payload, delivered to subscribers
    /// verbatim, with its `attributes`. `orderingKey` is the message's ordering
    /// key, which an ordered topic's message needs and an unordered topic's
    /// cannot have.
    #[napi(ts_return_type = "Promise<string>")]
    pub fn publish(
        &self,
        env: Env,
        data: Buffer,
        attributes: HashMap<String, String>,
        source: Option<Buffer>,
        ordering_key: Option<String>,
    ) -> napi::Result<JsObject> {
        let fut = {
            let _guard = parent_context(source).attach();
            self.topic.publish(data.to_vec(), attributes, ordering_key)
        };
        let fut = async move {
            match fut.await {
                Ok(id) => Ok(id),
                Err(e) => Err(Error::new(
                    Status::GenericFailure,
                    format!("failed to publish: {e}"),
                )),
            }
        };

        env.spawn_future(fut)
    }

    /// Publish up to 1000 messages, resolving to each one's outcome in the
    /// order given. It is not atomic: some messages can be published and
    /// others not. On an ordered topic the messages of one key are published
    /// in order, and none after one of them fails. It rejects, publishing
    /// nothing, only when the batch as a whole is refused, as one of more
    /// than 1000 messages is.
    #[napi(ts_return_type = "Promise<Array<PubSubPublishOutcome>>")]
    pub fn publish_batch(
        &self,
        env: Env,
        entries: Vec<PubSubBatchEntry>,
        source: Option<Buffer>,
    ) -> napi::Result<JsObject> {
        if let Err(e) = pubsub::check_batch_size(entries.len()) {
            return Err(Error::new(
                Status::GenericFailure,
                format!("failed to publish: {e}"),
            ));
        }
        let messages = entries
            .into_iter()
            .map(|entry| pubsub::OutgoingMessage {
                payload: entry.data.to_vec(),
                attrs: entry.attributes,
                ordering_key: entry.ordering_key,
            })
            .collect();
        let fut = {
            let _guard = parent_context(source).attach();
            self.topic.publish_batch(messages)
        };
        let fut = async move {
            match fut.await {
                Ok(results) => Ok(results
                    .into_iter()
                    .map(|result| match result {
                        Ok(id) => PubSubPublishOutcome {
                            id: Some(id),
                            error: None,
                        },
                        Err(e) => PubSubPublishOutcome {
                            id: None,
                            error: Some(format!("failed to publish: {e}")),
                        },
                    })
                    .collect::<Vec<_>>()),
                Err(e) => Err(Error::new(
                    Status::GenericFailure,
                    format!("failed to publish: {e}"),
                )),
            }
        };

        env.spawn_future(fut)
    }
}

/// One message of a batch to publish: its raw payload, its attributes, and
/// its ordering key, which an ordered topic's message needs and an unordered
/// topic's cannot have.
#[napi(object)]
pub struct PubSubBatchEntry {
    pub data: Buffer,
    pub attributes: HashMap<String, String>,
    pub ordering_key: Option<String>,
}

/// What became of one message of a batch: its `id` if it was published,
/// otherwise the `error` saying why not.
#[napi(object)]
pub struct PubSubPublishOutcome {
    pub id: Option<String>,
    pub error: Option<String>,
}

/// A PubSub message delivered to a subscription handler.
///
/// Carries the core message attributes. The payload is exposed as raw bytes
/// via `data`; callers are responsible for deserializing it themselves.
#[napi]
pub struct PubSubMessage {
    inner: Arc<pubsub::Message>,
    /// The delivery's span, which the handler's spans are children of.
    span_ctx: Option<SpanContext>,
}

impl PubSubMessage {
    pub fn new(inner: Arc<pubsub::Message>, span_ctx: Option<SpanContext>) -> Self {
        Self { inner, span_ctx }
    }
}

#[napi]
impl PubSubMessage {
    /// The unique message id assigned by the cloud provider.
    #[napi(getter)]
    pub fn id(&self) -> String {
        self.inner.id.clone()
    }

    /// The raw message payload bytes.
    #[napi(getter)]
    pub fn data(&self) -> Buffer {
        self.inner.data.raw_body.clone().into()
    }

    /// The message attributes set when publishing.
    #[napi(getter)]
    pub fn attributes(&self) -> HashMap<String, String> {
        self.inner.data.attrs.clone()
    }

    /// The key it was published with, on an ordered topic.
    #[napi(getter)]
    pub fn ordering_key(&self) -> Option<String> {
        self.inner.ordering_key.clone()
    }

    /// The delivery attempt for this message, starting at 1.
    #[napi(getter)]
    pub fn delivery_attempt(&self) -> u32 {
        self.inner.attempt
    }

    /// The time the message was published.
    #[napi(getter)]
    pub fn publish_time(&self, env: Env) -> napi::Result<JsDate> {
        env.create_date(self.inner.publish_time.timestamp_millis() as f64)
    }

    /// The context of the span its handler runs in, with the W3C tracestate
    /// carrying Encore's propagation mark; null when there is none.
    #[napi(getter)]
    pub fn span_context(&self) -> Option<SpanContextData> {
        let ctx = self.span_ctx.as_ref().filter(|ctx| ctx.is_valid())?;
        Some(SpanContextData {
            ctx: ctx.to_bytes().to_vec().into(),
            tracestate: ctx.trace_state().header(),
        })
    }
}

#[napi(object)]
pub struct SpanContextData {
    /// 25-byte context: trace id, span id, trace flags.
    pub ctx: Buffer,
    pub tracestate: String,
}

#[napi(object)]
pub struct PubSubSubscriptionConfig {
    pub topic_name: String,
    pub subscription_name: String,
    pub handler: JsFunction,
}

impl PubSubSubscriptionConfig {
    pub fn to_handler(&self, env: Env) -> napi::Result<JSSubscriptionHandler> {
        let mut tsfn = ThreadsafeFunction::create(
            env.raw(),
            // SAFETY: `handler` is a valid JS function.
            unsafe { self.handler.raw() },
            0,
            resolve_on_js_thread,
        )?;
        // Do not keep the JS event loop alive after shutdown completes; while
        // the service is running, `encore.run()`, the HTTP server, or active
        // shutdown holds keep the loop alive.
        tsfn.unref(&env)?;

        Ok(JSSubscriptionHandler {
            handler: Arc::new(tsfn),
        })
    }
}

#[napi]
pub struct PubSubSubscription {
    sub: Arc<SubscriptionObj>,
    handler: Arc<JSSubscriptionHandler>,
}

impl PubSubSubscription {
    pub fn new(sub: Arc<SubscriptionObj>, handler: Arc<JSSubscriptionHandler>) -> Self {
        Self { sub, handler }
    }
}

#[napi]
impl PubSubSubscription {
    #[napi]
    pub async fn subscribe(&self) -> napi::Result<()> {
        self.sub
            .subscribe(self.handler.clone())
            .await
            .map_err(|e| Error::new(Status::GenericFailure, format!("failed to subscribe: {e}")))
    }
}

struct PubSubMessageRequest {
    message: PubSubMessage,
    tx: OnceSender<Result<(), api::Error>>,
}

#[derive(Debug)]
pub struct JSSubscriptionHandler {
    handler: Arc<ThreadsafeFunction<PubSubMessageRequest>>,
}

impl pubsub::SubscriptionHandler for JSSubscriptionHandler {
    fn handle_message(
        &self,
        msg: Arc<pubsub::Message>,
        span_ctx: SpanContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
        let handler = self.handler.clone();
        Box::pin(async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let tx = OnceSender::new(tx);
            let message = PubSubMessage::new(msg, Some(span_ctx));
            handler.call(
                PubSubMessageRequest { message, tx },
                crate::threadsafe_function::ThreadsafeFunctionCallMode::Blocking,
            );

            match rx.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(err),
                Err(_) => Err(api::Error::internal(anyhow::anyhow!(
                    "subscription handler did not respond",
                ))),
            }
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct SubscriptionPromiseHandler;

impl PromiseHandler for SubscriptionPromiseHandler {
    type Output = Result<(), api::Error>;

    fn resolve(&self, _: Env, _: Option<JsUnknown>) -> Self::Output {
        Ok(())
    }

    fn reject(&self, env: Env, val: napi::JsUnknown) -> Self::Output {
        let exception = js_exception(&env, &val);
        let mut err = coerce_to_api_error(env, val)?;
        err.exception = exception.map(Box::new);
        Err(err)
    }

    fn error(&self, _: Env, err: Error) -> Self::Output {
        Err(api::Error {
            code: api::ErrCode::Internal,
            message: api::ErrCode::Internal.default_public_message().into(),
            internal_message: Some(err.to_string()),
            stack: None,
            details: None,
            exception: None,
        })
    }
}

fn resolve_on_js_thread(ctx: ThreadSafeCallContext<PubSubMessageRequest>) -> napi::Result<()> {
    let handler = SubscriptionPromiseHandler;
    let message = ctx.value.message.into_instance(ctx.env)?;
    let message = unsafe { JsUnknown::from_raw_unchecked(ctx.env.raw(), message.raw()) };
    match ctx.callback.unwrap().call(None, &[message]) {
        Ok(result) => {
            await_promise(ctx.env, result, ctx.value.tx.clone(), handler);
            Ok(())
        }
        Err(err) => {
            let res = handler.error(ctx.env, err);
            ctx.value.tx.send(res);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordering_key_is_the_one_the_message_was_published_with() {
        let message = |ordering_key: Option<&str>| {
            Arc::new(pubsub::Message {
                id: "id".into(),
                publish_time: chrono::Utc::now(),
                attempt: 1,
                ordering_key: ordering_key.map(str::to_owned),
                data: pubsub::MessageData {
                    // An attribute is only the publisher's, whatever its name.
                    attrs: HashMap::from([("customer_id".into(), "other-key".into())]),
                    raw_body: Vec::new(),
                },
            })
        };
        for key in [Some("customer-123"), None] {
            assert_eq!(
                PubSubMessage::new(message(key), None)
                    .ordering_key()
                    .as_deref(),
                key
            );
        }
    }
}
