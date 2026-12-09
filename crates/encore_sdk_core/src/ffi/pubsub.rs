//! Pub/Sub: publish messages and register subscription handlers.

use std::collections::HashMap;
use std::ffi::{CString, c_char, c_int, c_void};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::abi::*;
use super::telemetry::parent_context;
use crate::api;
use crate::names::EncoreName;
use crate::pubsub::{Message, SubName, SubscriptionHandler};
use crate::telemetry::{SpanContext, SpanContextExt};

/// Publish a message to a topic.
///
/// `parent` is the host's active span context (25 bytes) or NULL; the publish
/// span is its child, or a root without one.
///
/// `payload` / `payload_len` is the raw message payload; it is delivered to
/// subscribers verbatim (the runtime does not inspect it). `attrs_json` is a
/// JSON object of string→string message attributes, or NULL for none.
/// `ordering_key` is the message's ordering key, which an ordered topic's
/// message needs and an unordered topic's cannot have, or NULL for none. On
/// success the broker-assigned message id is written to `*out_message_id` as
/// an owned C string the caller must release with [`encore_string_free`].
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// `rt` must be a valid runtime handle. `parent` must be NULL or point to 25
/// readable bytes. `topic` must be a valid C string. `(payload, payload_len)` must describe a valid byte range. `attrs_json`
/// and `ordering_key` must each be NULL or a valid C string. `out_message_id`
/// and `out_err` must each be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_pubsub_publish(
    rt: *mut EncoreRuntime,
    parent: *const u8,
    topic: *const c_char,
    payload: *const u8,
    payload_len: usize,
    attrs_json: *const c_char,
    ordering_key: *const c_char,
    out_message_id: *mut *mut c_char,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(topic_name) = cstr(topic, out_err, "topic name") else {
            return ENCORE_ERR;
        };

        let payload = bytes(payload, payload_len).to_vec();
        let attrs = match parse_attrs(attrs_json) {
            Ok(attrs) => attrs,
            Err(msg) => {
                set_err(out_err, msg);
                return ENCORE_ERR;
            }
        };
        let ordering_key = match opt_cstr(ordering_key, out_err, "ordering key") {
            Ok(key) => key.map(str::to_owned),
            Err(()) => return ENCORE_ERR,
        };

        let topic = match rt.rt().pubsub().topic(EncoreName::from(topic_name)) {
            Some(t) => t,
            None => {
                set_err(
                    out_err,
                    format!("encore: topic {topic_name:?} is not configured"),
                );
                return ENCORE_ERR;
            }
        };

        // `publish` borrows the topic only to construct a self-contained
        // 'static future, so it is safe to drive on the runtime thread pool.
        let fut = {
            let _guard = parent_context(parent).attach();
            topic.publish(payload, attrs, ordering_key)
        };
        complete(rt.handle(), done, out_err, fut, move |res| match res {
            Ok(id) => {
                if !out_message_id.is_null() {
                    *out_message_id = owned_cstring(id);
                }
                ENCORE_OK
            }
            Err(err) => {
                set_err(
                    out_err,
                    format!("encore: failed to publish message: {err:#}"),
                );
                ENCORE_ERR
            }
        })
    })
}

/// One message of a batch given to [`encore_pubsub_publish_batch`]. The
/// fields are as [`encore_pubsub_publish`] takes them.
#[repr(C)]
pub struct EncorePublishEntry {
    /// The raw message payload.
    pub payload: *const u8,
    pub payload_len: usize,
    /// A JSON object of string→string message attributes, or NULL for none.
    pub attrs_json: *const c_char,
    /// The message's ordering key, or NULL for none.
    pub ordering_key: *const c_char,
}

/// Publish up to [`MAX_BATCH_SIZE`](crate::pubsub::MAX_BATCH_SIZE) messages
/// (1000) to a topic.
///
/// It is not atomic. On return `out_ids[i]` holds message `i`'s id, or NULL
/// if it was not published, in which case `out_errs[i]` holds why; each is
/// an owned C string to release with [`encore_string_free`]. The messages of
/// one ordering key are published in order, and once one fails the later
/// ones are not published. It returns `ENCORE_ERR`, with `out_err` set and
/// nothing published, only when the batch as a whole is refused: an invalid
/// argument or more than 1000 messages. A topic that is not configured
/// refuses each message on its own, as it does a single publish.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// `rt` must be a valid runtime handle. `parent` must be NULL or point to 25
/// readable bytes. `topic` must be a valid C string. `entries` must point to `count` readable entries, each valid as
/// [`encore_pubsub_publish`] requires of its arguments, unless `count` is 0.
/// `out_ids` and `out_errs` must each point to `count` writable `char*`.
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_pubsub_publish_batch(
    rt: *mut EncoreRuntime,
    parent: *const u8,
    topic: *const c_char,
    entries: *const EncorePublishEntry,
    count: usize,
    out_ids: *mut *mut c_char,
    out_errs: *mut *mut c_char,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(topic_name) = cstr(topic, out_err, "topic name") else {
            return ENCORE_ERR;
        };
        if count > 0 && (entries.is_null() || out_ids.is_null() || out_errs.is_null()) {
            set_err(
                out_err,
                "encore: a batch's entries and answers cannot be NULL".to_string(),
            );
            return ENCORE_ERR;
        }

        if let Err(err) = crate::pubsub::check_batch_size(count) {
            set_err(out_err, format!("encore: failed to publish batch: {err:#}"));
            return ENCORE_ERR;
        }
        let entries: &[EncorePublishEntry] = if count == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(entries, count)
        };
        let mut messages = Vec::with_capacity(count);
        for (i, entry) in entries.iter().enumerate() {
            let attrs = match parse_attrs(entry.attrs_json) {
                Ok(attrs) => attrs,
                Err(msg) => {
                    set_err(out_err, format!("message {i}: {msg}"));
                    return ENCORE_ERR;
                }
            };
            let ordering_key = match opt_cstr(entry.ordering_key, out_err, "ordering key") {
                Ok(key) => key.map(str::to_owned),
                Err(()) => return ENCORE_ERR,
            };
            messages.push(crate::pubsub::OutgoingMessage {
                payload: bytes(entry.payload, entry.payload_len).to_vec(),
                attrs,
                ordering_key,
            });
        }

        let Some(topic) = rt.rt().pubsub().topic(EncoreName::from(topic_name)) else {
            set_err(
                out_err,
                format!("encore: topic {topic_name:?} is not configured"),
            );
            return ENCORE_ERR;
        };

        let fut = {
            let _guard = parent_context(parent).attach();
            topic.publish_batch(messages)
        };
        complete(rt.handle(), done, out_err, fut, move |res| match res {
            Ok(results) => {
                for (i, result) in results.into_iter().enumerate() {
                    let (id, err) = match result {
                        Ok(id) => (owned_cstring(id), std::ptr::null_mut()),
                        Err(err) => (
                            std::ptr::null_mut(),
                            owned_cstring(format!("encore: failed to publish message: {err:#}")),
                        ),
                    };
                    *out_ids.add(i) = id;
                    *out_errs.add(i) = err;
                }
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("encore: failed to publish batch: {err:#}"));
                ENCORE_ERR
            }
        })
    })
}

/// Parses a nullable C string holding a JSON object of string→string message
/// attributes. NULL and the empty string mean no attributes.
///
/// # Safety
/// `attrs_json` must be NULL or a valid C string.
pub(super) unsafe fn parse_attrs(
    attrs_json: *const c_char,
) -> Result<HashMap<String, String>, String> {
    if attrs_json.is_null() {
        return Ok(HashMap::new());
    }
    let raw = std::ffi::CStr::from_ptr(attrs_json)
        .to_str()
        .map_err(|e| format!("encore: pubsub attributes are not valid UTF-8: {e}"))?;
    if raw.is_empty() {
        return Ok(HashMap::new());
    }
    serde_json::from_str(raw)
        .map_err(|e| format!("encore: pubsub attributes must be a JSON object of strings: {e}"))
}

/// Callback invoked by the runtime for each delivered message on a
/// subscription registered with [`encore_pubsub_subscribe`].
///
/// All pointers passed to the callback are valid only for the duration of the
/// call; copy anything that must outlive it. The callback runs on one of the
/// runtime's threads, which run everything else too, so it must not block:
/// it hands the message to the host's own handler and returns, and the host
/// reports the handler's outcome with [`encore_pubsub_delivery_done`]. The
/// message counts as in flight until then, against the subscription's
/// concurrency limit.
///
/// Parameters:
/// * `user_data` — the opaque pointer supplied at registration.
/// * `message_id` — the broker message id.
/// * `publish_time_unix_nano` — publish time in nanoseconds since the Unix
///   epoch, or `-1` if outside the representable nanosecond range.
/// * `delivery_attempt` — 1-based redelivery counter.
/// * `attrs_json` — a JSON object of string→string message attributes (`"{}"`
///   when there are none).
/// * `ordering_key` — the key it was published with, on an ordered topic, or
///   NULL.
/// * `data` / `data_len` — the raw message body.
/// * `span_ctx` — the delivery span's 25-byte context: the parent of the
///   handler's spans.
/// * `span_tracestate` — the W3C `tracestate` of the handler's context, NULL
///   when it has none. It carries the propagation mark when the runtime
///   config's `check_propagation` is on: the handler's spans inherit it, and
///   its calls send it, as a request's would.
/// * `delivery` — the delivery, to pass to [`encore_pubsub_delivery_done`]
///   exactly once, from any thread.
pub type EncoreSubscriptionCallback = extern "C" fn(
    user_data: *mut c_void,
    message_id: *const c_char,
    publish_time_unix_nano: i64,
    delivery_attempt: u32,
    attrs_json: *const c_char,
    ordering_key: *const c_char,
    data: *const u8,
    data_len: usize,
    span_ctx: *const u8,
    span_tracestate: *const c_char,
    delivery: *mut EncoreDelivery,
);

/// A message delivered to a host's handler, whose outcome the host reports
/// with [`encore_pubsub_delivery_done`].
pub struct EncoreDelivery {
    outcome: tokio::sync::oneshot::Sender<c_int>,
}

/// Report a delivered message's outcome: `0` acknowledges it, any other value
/// negatively acknowledges it (the broker redelivers it as its retry policy
/// says). Frees `delivery`. Does not block.
///
/// # Safety
/// `delivery` must be one a subscription callback was given, and not already
/// done.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_pubsub_delivery_done(delivery: *mut EncoreDelivery, status: c_int) {
    if delivery.is_null() {
        return;
    }
    let delivery = Box::from_raw(delivery);
    // The subscription may have stopped waiting, as at shutdown.
    let _ = delivery.outcome.send(status);
}

struct GoSubHandler {
    cb: EncoreSubscriptionCallback,
    user_data: SendPtr,
}

impl std::fmt::Debug for GoSubHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoSubHandler").finish_non_exhaustive()
    }
}

impl SubscriptionHandler for GoSubHandler {
    fn handle_message(
        &self,
        msg: Arc<Message>,
        span_ctx: SpanContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
        let cb = self.cb;
        let user_data = self.user_data;
        Box::pin(async move {
            // The callback hands the message over and returns; the host's
            // handler runs on, holding none of the runtime's threads.
            let (tx, rx) = tokio::sync::oneshot::channel();
            let delivery = Box::into_raw(Box::new(EncoreDelivery { outcome: tx }));
            invoke_callback(cb, user_data, &msg, &span_ctx, delivery);
            match rx.await {
                Ok(0) => Ok(()),
                Ok(code) => Err(handler_failed(format!(
                    "subscription handler returned non-zero status {code}"
                ))),
                Err(_) => Err(handler_failed(
                    "the subscription handler's delivery was dropped without an outcome".into(),
                )),
            }
        })
    }
}

/// A foreign handler's failure, as the core records and logs it.
fn handler_failed(message: String) -> api::Error {
    api::Error {
        code: api::ErrCode::Internal,
        message: api::ErrCode::Internal.default_public_message().into(),
        internal_message: Some(message),
        stack: None,
        details: None,
        exception: None,
    }
}

fn invoke_callback(
    cb: EncoreSubscriptionCallback,
    user_data: SendPtr,
    msg: &Message,
    span_ctx: &SpanContext,
    delivery: *mut EncoreDelivery,
) {
    let id = CString::new(msg.id.clone()).unwrap_or_default();
    let attrs_json = serde_json::to_string(&msg.data.attrs).unwrap_or_else(|_| "{}".to_owned());
    let attrs = CString::new(attrs_json).unwrap_or_default();
    // A key with a NUL in it cannot be passed; none is published with one, as
    // the publisher's key was a C string too.
    let ordering_key = msg
        .ordering_key
        .as_ref()
        .and_then(|key| CString::new(key.as_str()).ok());
    let publish_time = msg.publish_time.timestamp_nanos_opt().unwrap_or(-1);
    let tracestate = span_ctx.trace_state().header();
    // A header value has no NUL; were one there, the handler gets none.
    let tracestate = (!tracestate.is_empty())
        .then(|| CString::new(tracestate).ok())
        .flatten();
    let span_ctx = span_ctx.to_bytes();

    cb(
        user_data.0,
        id.as_ptr(),
        publish_time,
        msg.attempt,
        attrs.as_ptr(),
        ordering_key
            .as_ref()
            .map_or(std::ptr::null(), |key| key.as_ptr()),
        msg.data.raw_body.as_ptr(),
        msg.data.raw_body.len(),
        span_ctx.as_ptr(),
        tracestate.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()),
        delivery,
    )
}

/// Starts a subscription's consume loop on the runtime and returns immediately.
///
/// # Why this is spawned rather than awaited
///
/// [`SubscriptionObj::subscribe`](crate::pubsub::SubscriptionObj::subscribe) *is*
/// the consume loop: it only resolves when the runtime shuts down. Blocking a
/// foreign thread on it would therefore never return — and a foreign caller
/// registers its subscriptions during initialization (in Go, the package
/// `init()` that declares one), so the process would hang before reaching
/// `main`.
///
/// The consequence is that a failure *after* the loop starts cannot be returned
/// to the caller, so it is logged. The error worth having synchronously — a
/// subscription this process is not configured for — is reported by the caller
/// before it gets here.
fn start_subscription(
    handle: &tokio::runtime::Handle,
    sub: Arc<crate::pubsub::SubscriptionObj>,
    handler: Arc<dyn SubscriptionHandler>,
    name: String,
) -> c_int {
    handle.spawn(async move {
        if let Err(err) = sub.subscribe(handler).await {
            tracing::error!("encore: subscription {name} stopped: {err}");
        }
    });
    ENCORE_OK
}

/// Register a handler for a subscription and start consuming messages.
///
/// `callback` is invoked once per delivered message (see
/// [`EncoreSubscriptionCallback`]); `user_data` is passed through to it
/// verbatim and must remain valid until the runtime shuts down. The call
/// returns once the subscription has been established; message delivery then
/// proceeds asynchronously on the runtime's thread pool.
///
/// # Safety
/// `rt` must be a valid runtime handle. `topic` and `subscription` must be
/// valid C strings. `user_data` is opaque and must outlive the subscription.
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_pubsub_subscribe(
    rt: *mut EncoreRuntime,
    topic: *const c_char,
    subscription: *const c_char,
    callback: EncoreSubscriptionCallback,
    user_data: *mut c_void,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(topic_name) = cstr(topic, out_err, "topic name") else {
            return ENCORE_ERR;
        };
        let Some(sub_name) = cstr(subscription, out_err, "subscription name") else {
            return ENCORE_ERR;
        };

        let name = SubName {
            topic: EncoreName::from(topic_name),
            subscription: EncoreName::from(sub_name),
        };
        let sub = match rt.rt().pubsub().subscription(name) {
            Some(s) => s,
            None => {
                set_err(
                    out_err,
                    format!("encore: subscription {topic_name:?}/{sub_name:?} is not configured"),
                );
                return ENCORE_ERR;
            }
        };

        let handler: Arc<dyn SubscriptionHandler> = Arc::new(GoSubHandler {
            cb: callback,
            user_data: SendPtr(user_data),
        });

        start_subscription(
            rt.handle(),
            sub,
            handler,
            format!("{topic_name:?}/{sub_name:?}"),
        )
    })
}

/// Says the app has started its subscriptions: shortly after, the runtime
/// logs a warning for each subscription of the process's service that has no
/// handler. It also checks a while after it starts, for an app that never
/// calls this.
///
/// # Safety
/// `rt` must be a valid runtime handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_pubsub_subscriptions_started(rt: *mut EncoreRuntime) {
    if let Some(rt) = rt.as_ref() {
        rt.rt().pubsub().subscriptions_started();
    }
}
