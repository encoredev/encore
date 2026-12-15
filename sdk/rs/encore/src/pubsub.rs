//! Pub/Sub topics and subscriptions.
//!
//! Declare topics and subscriptions as module-level `static`s. Topics are typed
//! by their message payload, and subscriptions bind a topic to an async handler
//! function:
//!
//! ```no_run
//! use encore::pubsub::{Message, Subscription, Topic};
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Serialize, Deserialize)]
//! struct SignupEvent {
//!     user_id: String,
//! }
//!
//! static SIGNUPS: Topic<SignupEvent> = Topic::new("signups");
//!
//! #[encore::pubsub::register]
//! static WELCOME: Subscription<SignupEvent> =
//!     Subscription::new(&SIGNUPS, "send-welcome", send_welcome);
//!
//! async fn send_welcome(msg: Message<SignupEvent>) -> Result<(), encore::Error> {
//!     println!("welcome, {}", msg.data.user_id);
//!     Ok(())
//! }
//!
//! async fn signed_up(user_id: String) -> Result<(), encore::Error> {
//!     SIGNUPS.publish(&SignupEvent { user_id }).await?;
//!     Ok(())
//! }
//! ```
//!
//! # Encodings
//!
//! A topic's second type parameter specifies its wire encoding: [`Json`] by
//! default, [`Raw`] for raw byte payloads, or `Protobuf` when the `protobuf`
//! feature is enabled. Because the encoding is part of the topic's type,
//! publishers and subscribers stay in agreement and Encore can read it
//! statically.
//!
//! # Ordered topics
//!
//! An [`OrderedTopic`] delivers messages sharing the same ordering key in the
//! order they were published. Pass the ordering key when calling `publish`.
//!
//! # Batches
//!
//! `publish_batch` publishes up to [`MAX_BATCH_SIZE`] messages in fewer
//! round-trips than individual publishes, returning message IDs in input order.
//! Batch publishing is not atomic: on partial failure, [`BatchError`] reports
//! which messages succeeded and which failed. On an ordered topic, messages
//! sharing a key are published in order, and if one fails, subsequent messages
//! with that key are not published.
//!
//! # References
//!
//! Encore infers service permissions from direct method calls on a `Topic`. To
//! pass a topic to helper functions, create a permission-scoped reference via
//! [`Topic::reference`] with [`perms::Publisher`], and accept the [`Publisher`]
//! (or [`OrderedPublisher`]) trait in the helper.
//!
//! # Starting subscriptions
//!
//! Rust `static`s are lazy, so subscriptions must be started explicitly.
//! Annotate subscriptions with [`#[encore::pubsub::register]`](macro@register)
//! so [`crate::initialize`] or [`crate::run_blocking`] starts them
//! automatically; otherwise call [`Subscription::start`] manually.
//!
//! # Testing
//!
//! Under `encore test`, each test has an isolated Pub/Sub scope and
//! subscriptions do not run automatically. Inspect messages published during a
//! test with [`testing::published`](crate::testing::published), and invoke
//! subscription handlers explicitly with
//! [`testing::deliver`](crate::testing::deliver).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use encore_sdk_core::pubsub as core_pubsub;
use encore_sdk_core::reqctx::Values;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{ErrCode, Error};
use crate::runtime::core;
use crate::testing;

/// Registers a subscription `static` to be started automatically when the
/// application initializes.
///
/// Apply this attribute to a `static Subscription<T>`. It also lets you pass an
/// `async fn` name directly instead of wrapping it in a boxing closure for
/// [`Subscription::new`].
///
/// ```no_run
/// # use encore::pubsub::{Message, Subscription, Topic};
/// # static SIGNUPS: Topic<String> = Topic::new("signups");
/// #[encore::pubsub::register]
/// static WELCOME: Subscription<String> =
///     Subscription::new(&SIGNUPS, "send-welcome", send_welcome).max_concurrency(4);
///
/// async fn send_welcome(msg: Message<String>) -> Result<(), encore::Error> {
///     Ok(())
/// }
/// ```
pub use encore_macros::register;

/// A Pub/Sub message delivered to a subscription handler.
#[derive(Debug, Clone)]
pub struct Message<T> {
    /// Unique message ID within the topic.
    pub id: String,
    /// Decoded message payload.
    pub data: T,
    /// Raw encoded message bytes before decoding.
    pub raw_data: Vec<u8>,
    /// Attributes published alongside the message.
    ///
    /// On delivered messages, internal `encore_ctx_*` Request Context
    /// attributes are stripped and exposed through [`crate::reqctx`] instead;
    /// messages returned by [`testing::published`] retain them as published.
    pub attributes: HashMap<String, String>,
    pub publish_time: SystemTime,
    /// 1-based delivery attempt number. On GCP, it counts the message's failed
    /// deliveries plus one, so a message redelivered because an earlier one
    /// with its ordering key failed may keep its number.
    pub delivery_attempt: u32,
    /// Ordering key set when published to an [`OrderedTopic`].
    pub ordering_key: Option<String>,
}

/// The message attribute each published message carries its payload's format
/// in: its topic's [`Encoding::CONTENT_TYPE`]. It tells a subscriber that
/// reads [`Message::raw_data`] how to read the bytes. A publisher that sets it
/// in its attributes keeps its own value, to name the format of a [`Raw`]
/// payload, say.
pub const CONTENT_TYPE_ATTRIBUTE: &str = "encore_content_type";

/// Wire encoding for a topic's messages.
pub trait Encoding<T> {
    /// The media type of the encoded bytes, sent in
    /// [`CONTENT_TYPE_ATTRIBUTE`].
    const CONTENT_TYPE: &'static str = "application/octet-stream";

    fn encode(value: &T) -> Result<Vec<u8>, Error>;
    fn decode(raw: &[u8]) -> Result<T, Error>;
}

/// Sets `attributes`' content type to `E`'s, unless they name one.
fn with_content_type<T, E: Encoding<T>>(attributes: &mut HashMap<String, String>) {
    attributes
        .entry(CONTENT_TYPE_ATTRIBUTE.to_string())
        .or_insert_with(|| E::CONTENT_TYPE.to_string());
}

/// JSON encoding for message types implementing `Serialize` and `Deserialize`
/// (the default topic encoding).
pub enum Json {}

impl<T: Serialize + DeserializeOwned> Encoding<T> for Json {
    const CONTENT_TYPE: &'static str = "application/json";

    fn encode(value: &T) -> Result<Vec<u8>, Error> {
        serde_json::to_vec(value).map_err(|e| Error::wrap(ErrCode::InvalidArgument, e))
    }

    fn decode(raw: &[u8]) -> Result<T, Error> {
        serde_json::from_slice(raw).map_err(|e| Error::wrap(ErrCode::InvalidArgument, e))
    }
}

/// Raw byte encoding that passes `Vec<u8>` payloads through unmodified.
pub enum Raw {}

impl Encoding<Vec<u8>> for Raw {
    fn encode(value: &Vec<u8>) -> Result<Vec<u8>, Error> {
        Ok(value.clone())
    }

    fn decode(raw: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(raw.to_vec())
    }
}

/// Protocol Buffers encoding for `prost` message types.
#[cfg(feature = "protobuf")]
pub enum Protobuf {}

#[cfg(feature = "protobuf")]
impl<T: prost::Message + Default> Encoding<T> for Protobuf {
    const CONTENT_TYPE: &'static str = "application/protobuf";

    fn encode(value: &T) -> Result<Vec<u8>, Error> {
        Ok(value.encode_to_vec())
    }

    fn decode(raw: &[u8]) -> Result<T, Error> {
        T::decode(raw).map_err(|e| Error::wrap(ErrCode::InvalidArgument, e))
    }
}

/// Marker type for an unordered [`Topic`].
pub enum Unordered {}

/// Marker type for an ordered [`Topic`] ([`OrderedTopic`]).
pub enum Ordered {}

/// A Pub/Sub topic carrying messages of type `T` with encoding `E`.
pub struct Topic<T, E = Json, O = Unordered> {
    name: &'static str,
    /// Read by Encore's parser from the declaration, not by the runtime.
    #[allow(dead_code)]
    exactly_once: bool,
    _marker: PhantomData<Carries<T, E, O>>,
}

/// What a topic's type parameters stand for, none of which it holds.
type Carries<T, E, O> = fn() -> (T, E, O);

/// A [`Topic`] that delivers messages sharing an ordering key in publish order.
///
/// A message that fails is retried before later messages with its key are
/// delivered. On GCP, later messages already received when one fails can be
/// handled before its retry, and are then delivered again after it, so handlers
/// must be idempotent.
pub type OrderedTopic<T, E = Json> = Topic<T, E, Ordered>;

/// Options for publishing a single message.
///
/// ```no_run
/// # use std::collections::HashMap;
/// # use encore::pubsub::{PublishOptions, Topic};
/// # static SIGNUPS: Topic<String> = Topic::new("signups");
/// # async fn f(tags: HashMap<String, String>) -> Result<(), encore::Error> {
/// let event = "ada".to_string();
/// SIGNUPS
///     .publish_with(
///         &event,
///         PublishOptions::new()
///             .attributes(tags)
///             .attribute("source", "web"),
///     )
///     .await?;
/// # Ok(())
/// # }
/// ```
///
/// Custom attributes are delivered alongside the message. Attributes prefixed
/// with `encore_ctx_` are reserved for Encore's Request Context propagation.
#[derive(Debug, Clone, Default)]
pub struct PublishOptions {
    attributes: HashMap<String, String>,
}

impl PublishOptions {
    /// Creates empty publish options with no attributes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets a message attribute, overwriting any existing value with the same key.
    pub fn attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    /// Adds multiple message attributes from a map or iterator of pairs (such as
    /// `[("source", "web")]`), overwriting any existing keys.
    pub fn attributes<K, V>(mut self, attributes: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        extend(&mut self.attributes, attributes);
        self
    }
}

/// Adds `attributes` to `into`, replacing those of the same names.
fn extend<K: Into<String>, V: Into<String>>(
    into: &mut HashMap<String, String>,
    attributes: impl IntoIterator<Item = (K, V)>,
) {
    into.extend(attributes.into_iter().map(|(k, v)| (k.into(), v.into())));
}

impl<T, E, O> Topic<T, E, O> {
    /// Declares a Pub/Sub topic.
    ///
    /// This constructor is `const` so it can initialize a module-scope `static`,
    /// whose type specifies the message type and encoding. Chain option methods
    /// directly onto the declaration:
    ///
    /// ```no_run
    /// use encore::pubsub::{OrderedTopic, Raw, Topic};
    ///
    /// static EVENTS: Topic<String> = Topic::new("events");
    /// static PAYMENTS: Topic<String> = Topic::new("payments").exactly_once();
    /// static BLOBS: Topic<Vec<u8>, Raw> = Topic::new("blobs");
    /// static CHANGES: OrderedTopic<String> = OrderedTopic::new("changes");
    /// ```
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            exactly_once: false,
            _marker: PhantomData,
        }
    }

    /// References an existing topic declared by another service (possibly in
    /// another language). To declare a new topic, use [`Topic::new`].
    ///
    /// `name` must be a string literal so Encore can resolve it statically.
    /// Topic options are defined at the original declaration, not on `named`.
    /// Ensure that `T` and `E` match the declaring topic's schema, as
    /// cross-language types cannot be checked by Rust's type checker.
    ///
    /// ```no_run
    /// static SIGNUPS: encore::pubsub::Topic<String> = encore::pubsub::Topic::named("signups");
    /// ```
    pub const fn named(name: &'static str) -> Self {
        Self::new(name)
    }

    /// Configures the topic for exactly-once delivery instead of at-least-once.
    pub const fn exactly_once(mut self) -> Self {
        self.exactly_once = true;
        self
    }

    /// Attaches a key/value tag to the topic (for example, `.tag("data", "pci")`)
    /// for policy and governance tooling.
    ///
    /// Call once per tag with unique keys. Both `key` and `value` must be string
    /// literals so Encore can parse them statically. Keys must start with a
    /// letter, contain only lowercase letters, digits, `_`, and `-`, and must
    /// not start with `encore` (reserved for Encore's own tags). Values use the
    /// same character set or may be empty. Each key and value is at most 63
    /// characters, and a topic may have at most 32 tags.
    ///
    /// ```no_run
    /// use encore::pubsub::Topic;
    ///
    /// static PAYMENTS: Topic<String> = Topic::new("payments").tag("data", "pci");
    /// ```
    pub const fn tag(self, _key: &'static str, _value: &'static str) -> Self {
        self
    }

    /// Returns the name this topic was declared with.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Creates a permission-scoped [`TopicRef`] granting permission `P`
    /// (currently [`perms::Publisher`]).
    ///
    /// Unlike `Topic`, a `TopicRef` can be passed to helper functions; the
    /// calling service is granted the permissions specified in `P`. The type
    /// parameter `P` must always be written explicitly so Encore can analyze
    /// permissions statically.
    ///
    /// ```no_run
    /// use encore::pubsub::{perms, Publisher, Topic, TopicRef};
    ///
    /// static SIGNUPS: Topic<String> = Topic::new("signups");
    /// static NOTIFY: TopicRef<perms::Publisher, String> = SIGNUPS.reference::<perms::Publisher>();
    ///
    /// // Library code accepts the permission trait.
    /// async fn notify(topic: &impl Publisher<String>, user: &String) -> Result<(), encore::Error> {
    ///     topic.publish(user).await?;
    ///     Ok(())
    /// }
    /// ```
    ///
    /// ```compile_fail,E0284
    /// # use encore::pubsub::{perms, Topic, TopicRef};
    /// # static SIGNUPS: Topic<String> = Topic::new("signups");
    /// // Permissions cannot be inferred from the target type.
    /// static NOTIFY: TopicRef<perms::Publisher, String> = SIGNUPS.reference();
    /// ```
    pub const fn reference<P: TopicPerms>(&'static self) -> TopicRef<P::Id, T, E, O> {
        TopicRef {
            name: self.name,
            perms: PhantomData,
            _marker: PhantomData,
        }
    }
}

impl<T, E: Encoding<T>, O> Topic<T, E, O> {
    /// The app's topic, which a publish outside a test goes to.
    fn topic(&self) -> Result<core_pubsub::TopicObj, Error> {
        core()
            .pubsub()
            .topic(self.name.into())
            .ok_or_else(|| Error::not_found(format!("topic {:?} is not configured", self.name)))
    }

    /// Records a message the current test published, as the runtime would
    /// have sent it: with the Request Context fields it keeps. It is sent
    /// nowhere: nothing handles what a test publishes until it delivers it.
    fn record(
        &self,
        test: &testing::Scope,
        payload: Vec<u8>,
        mut attributes: HashMap<String, String>,
        ordering_key: Option<String>,
    ) -> Result<String, Error> {
        core().reqctx_fields().retain_published(&mut attributes);
        Ok(test
            .core_scope()?
            .record_published(self.name, payload, attributes, ordering_key))
    }

    /// Encodes and publishes a message: to the app's topic, or under `encore
    /// test` to the current test, which notes it for the test to read back
    /// and sends it nowhere.
    ///
    /// The message carries the Request Context fields of the current
    /// context, in place of any `encore_ctx_*` attributes given: the runtime
    /// publishes it with those the app declares with `pubsub`.
    async fn send(
        &self,
        data: &T,
        mut attributes: HashMap<String, String>,
        ordering_key: Option<&str>,
    ) -> Result<String, Error> {
        use encore_sdk_core::telemetry::opentelemetry::Context;
        use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;

        let payload = E::encode(data)?;
        let ordering_key = ordering_key.map(str::to_owned);
        // In a system test the message carries the test, and is sent: the
        // subscriptions handle it in the services that declare them.
        let cx = testing::outgoing(&Context::current());
        Values::of(&cx).to_attributes(&mut attributes);
        with_content_type::<T, E>(&mut attributes);
        if core().system_test().is_none()
            && let Some(test) = testing::active()?
        {
            return self.record(&test, payload, attributes, ordering_key);
        }
        self.topic()?
            .publish(payload, attributes, ordering_key)
            .with_context(cx)
            .await
            .map_err(unavailable)
    }

    /// Encodes and publishes a batch of messages, as [`send`](Self::send)
    /// does each. A batch with a message that cannot be sent as it is — one
    /// that does not encode, or has an empty ordering key — or more than
    /// [`MAX_BATCH_SIZE`] messages is not sent at all.
    async fn send_batch(&self, messages: Vec<Outgoing<'_, T>>) -> Result<Vec<String>, BatchError> {
        let count = messages.len();
        if count == 0 {
            return Ok(Vec::new());
        }
        if count > MAX_BATCH_SIZE {
            return Err(BatchError::refused(
                count,
                Error::invalid_argument(format!(
                    "batch has {count} messages, exceeding the maximum of {MAX_BATCH_SIZE}"
                )),
            ));
        }

        use encore_sdk_core::telemetry::opentelemetry::Context;
        use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;

        let mut outgoing = Vec::with_capacity(count);
        let mut unsendable = Vec::new();
        for (i, msg) in messages.into_iter().enumerate() {
            let payload = match msg.ordering_key {
                Some("") => Err(Error::invalid_argument(format!(
                    "ordering key for topic {:?} cannot be empty",
                    self.name
                ))),
                _ => E::encode(msg.data),
            };
            match payload {
                Ok(payload) => outgoing.push(core_pubsub::OutgoingMessage {
                    payload,
                    attrs: msg.attributes.clone(),
                    ordering_key: msg.ordering_key.map(str::to_owned),
                }),
                Err(err) => unsendable.push((i, err)),
            }
        }
        if let Some(&(first, _)) = unsendable.first() {
            return Err(BatchError::unsendable(count, first, unsendable));
        }

        // Each message carries the Request Context fields, as one sent alone.
        // Read once the batch is known to be sendable: which test the batch
        // is for is the runtime's to say, and a batch refused as it is
        // needs none.
        let cx = testing::outgoing(&Context::current());
        let fields = Values::of(&cx);
        for msg in &mut outgoing {
            fields.to_attributes(&mut msg.attrs);
            with_content_type::<T, E>(&mut msg.attrs);
        }

        let refused = |err| BatchError::refused(count, err);
        if core().system_test().is_none()
            && let Some(test) = testing::active().map_err(refused)?
        {
            return outgoing
                .into_iter()
                .map(|msg| self.record(&test, msg.payload, msg.attrs, msg.ordering_key))
                .collect::<Result<_, _>>()
                .map_err(refused);
        }
        let results = self
            .topic()
            .map_err(refused)?
            .publish_batch(outgoing)
            .with_context(cx)
            .await
            .map_err(|err| refused(Error::wrap(ErrCode::InvalidArgument, format!("{err:#}"))))?;
        let results = settle(count, results);
        BatchError::check(results)
    }

    /// What the current test has published to the topic, decoded.
    pub(crate) fn published_in(&self, test: &testing::Scope) -> Result<Vec<Message<T>>, Error> {
        test.published(self.name)
            .into_iter()
            .map(|published| {
                Ok(Message {
                    data: E::decode(&published.payload)?,
                    id: published.id,
                    raw_data: published.payload,
                    ordering_key: published.ordering_key,
                    attributes: published.attributes,
                    publish_time: published.publish_time,
                    delivery_attempt: 1,
                })
            })
            .collect()
    }
}

impl<T, E: Encoding<T>> Topic<T, E, Unordered> {
    /// Publishes a message and returns its message ID.
    pub async fn publish(&self, data: &T) -> Result<String, Error> {
        self.send(data, HashMap::new(), None).await
    }

    /// Publishes a message with explicit [`PublishOptions`] (such as custom
    /// attributes) and returns its message ID.
    pub async fn publish_with(&self, data: &T, options: PublishOptions) -> Result<String, Error> {
        self.send(data, options.attributes, None).await
    }

    /// Publishes up to [`MAX_BATCH_SIZE`] messages in a batch and returns their
    /// message IDs in input order.
    ///
    /// Batch publishing is not atomic: if some messages fail, [`BatchError`]
    /// contains both the IDs of published messages and errors for failed ones.
    /// Passing an empty slice is a no-op.
    pub async fn publish_batch(
        &self,
        messages: &[BatchMessage<'_, T>],
    ) -> Result<Vec<String>, BatchError> {
        let messages = messages
            .iter()
            .map(|msg| Outgoing {
                data: msg.data,
                attributes: &msg.attributes,
                ordering_key: None,
            })
            .collect();
        self.send_batch(messages).await
    }
}

impl<T, E: Encoding<T>> Topic<T, E, Ordered> {
    /// Publishes a message with an ordering key and returns its message ID.
    ///
    /// Messages sharing the same `ordering_key` are delivered in publish order.
    pub async fn publish(&self, data: &T, ordering_key: &str) -> Result<String, Error> {
        self.publish_with(data, ordering_key, PublishOptions::default())
            .await
    }

    /// Publishes a message with an ordering key and explicit [`PublishOptions`],
    /// returning its message ID.
    pub async fn publish_with(
        &self,
        data: &T,
        ordering_key: &str,
        options: PublishOptions,
    ) -> Result<String, Error> {
        if ordering_key.is_empty() {
            return Err(Error::invalid_argument(format!(
                "ordering key for topic {:?} cannot be empty",
                self.name
            )));
        }
        self.send(data, options.attributes, Some(ordering_key))
            .await
    }

    /// Publishes up to [`MAX_BATCH_SIZE`] ordered messages in a batch and
    /// returns their message IDs in input order.
    ///
    /// Messages sharing an ordering key are published in order. Batch
    /// publishing is not atomic: if a message fails, subsequent messages with
    /// the same ordering key are not published to preserve ordering, and
    /// [`BatchError`] reports each message's outcome. Passing an empty slice is
    /// a no-op.
    pub async fn publish_batch(
        &self,
        messages: &[OrderedBatchMessage<'_, T>],
    ) -> Result<Vec<String>, BatchError> {
        let messages = messages
            .iter()
            .map(|msg| Outgoing {
                data: msg.data,
                attributes: &msg.attributes,
                ordering_key: Some(msg.ordering_key),
            })
            .collect();
        self.send_batch(messages).await
    }
}

/// A core error publishing a message, as the SDK's.
fn unavailable(err: anyhow::Error) -> Error {
    Error::wrap(ErrCode::Unavailable, format!("{err:#}"))
}

/// The core's answers for a batch of `count` messages, as the SDK's. A
/// message the core did not answer for was not published.
fn settle(
    count: usize,
    answers: Vec<anyhow::Result<core_pubsub::MessageId>>,
) -> Vec<Result<String, Error>> {
    let mut answers = answers.into_iter();
    (0..count)
        .map(|_| match answers.next() {
            Some(Ok(id)) => Ok(id),
            Some(Err(err)) => Err(unavailable(err)),
            None => Err(Error::unavailable(
                "missing publish result for message in batch",
            )),
        })
        .collect()
}

/// Maximum number of messages accepted by a single `publish_batch` call.
pub const MAX_BATCH_SIZE: usize = core_pubsub::MAX_BATCH_SIZE;

/// A single message in a batch passed to [`Topic::publish_batch`], containing
/// the payload and optional attributes.
///
/// ```no_run
/// # use encore::pubsub::{BatchMessage, Topic};
/// # static SIGNUPS: Topic<String> = Topic::new("signups");
/// # async fn f() -> Result<(), encore::Error> {
/// let (ada, grace) = ("ada".to_string(), "grace".to_string());
/// let ids = SIGNUPS
///     .publish_batch(&[
///         BatchMessage::new(&ada),
///         BatchMessage::new(&grace).attribute("source", "import"),
///     ])
///     .await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct BatchMessage<'a, T> {
    pub data: &'a T,
    /// Custom attributes delivered alongside the message (same rules as
    /// [`PublishOptions::attributes`]).
    pub attributes: HashMap<String, String>,
}

impl<'a, T> BatchMessage<'a, T> {
    /// Creates a batch message with no attributes.
    pub fn new(data: &'a T) -> Self {
        Self {
            data,
            attributes: HashMap::new(),
        }
    }

    /// Sets a message attribute, overwriting any existing value with the same key.
    pub fn attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    /// Adds multiple message attributes from a map or iterator of pairs (such as
    /// `[("source", "web")]`), overwriting any existing keys.
    pub fn attributes<K, V>(mut self, attributes: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        extend(&mut self.attributes, attributes);
        self
    }
}

impl<T> Clone for BatchMessage<'_, T> {
    fn clone(&self) -> Self {
        Self {
            data: self.data,
            attributes: self.attributes.clone(),
        }
    }
}

/// A single message in a batch passed to [`OrderedTopic::publish_batch`],
/// containing the payload, ordering key, and optional attributes.
#[derive(Debug)]
pub struct OrderedBatchMessage<'a, T> {
    pub data: &'a T,
    /// Non-empty ordering key; messages sharing a key are delivered in publish
    /// order.
    pub ordering_key: &'a str,
    /// Custom attributes delivered alongside the message (same rules as
    /// [`PublishOptions::attributes`]).
    pub attributes: HashMap<String, String>,
}

impl<'a, T> OrderedBatchMessage<'a, T> {
    /// Creates an ordered batch message with no attributes.
    pub fn new(data: &'a T, ordering_key: &'a str) -> Self {
        Self {
            data,
            ordering_key,
            attributes: HashMap::new(),
        }
    }

    /// Sets a message attribute, overwriting any existing value with the same key.
    pub fn attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    /// Adds multiple message attributes from a map or iterator of pairs (such as
    /// `[("source", "web")]`), overwriting any existing keys.
    pub fn attributes<K, V>(mut self, attributes: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        extend(&mut self.attributes, attributes);
        self
    }
}

impl<T> Clone for OrderedBatchMessage<'_, T> {
    fn clone(&self) -> Self {
        Self {
            data: self.data,
            ordering_key: self.ordering_key,
            attributes: self.attributes.clone(),
        }
    }
}

/// A message of a batch, whichever kind of topic it is for.
struct Outgoing<'a, T> {
    data: &'a T,
    attributes: &'a HashMap<String, String>,
    ordering_key: Option<&'a str>,
}

/// Error returned when one or more messages in a `publish_batch` call could not
/// be published.
///
/// `results` contains one entry per input message in order: `Ok(message_id)`
/// for published messages and `Err(error)` for failed ones. Batch publishing is
/// not atomic, so some messages may succeed while others fail. If the entire
/// batch is invalid before sending (for example, exceeding [`MAX_BATCH_SIZE`],
/// an encoding error, or an empty ordering key), nothing is published and every
/// entry is an `Err`.
///
/// `BatchError` converts into [`Error`] (using the error code of the first
/// failed message) so it can be propagated with `?`.
#[derive(Debug, Clone)]
pub struct BatchError {
    pub results: Vec<Result<String, Error>>,
}

impl BatchError {
    /// Iterates over the IDs of messages that were published, in input order.
    pub fn published(&self) -> impl Iterator<Item = &str> {
        self.results.iter().filter_map(|r| r.as_deref().ok())
    }

    /// Iterates over the index and error of each message that failed to publish.
    pub fn failed(&self) -> impl Iterator<Item = (usize, &Error)> {
        self.results
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.as_ref().err().map(|err| (i, err)))
    }

    /// A batch of `count` messages refused whole, for `err`.
    fn refused(count: usize, err: Error) -> Self {
        Self {
            results: vec![Err(err); count],
        }
    }

    /// A batch of `count` messages refused whole for the messages that cannot
    /// be sent, the first at index `first`: each says why, and the rest that
    /// they were not sent because of it.
    fn unsendable(count: usize, first: usize, unsendable: Vec<(usize, Error)>) -> Self {
        let mut results: Vec<Result<String, Error>> = (0..count)
            .map(|_| {
                Err(Error::invalid_argument(format!(
                    "not published: batch was rejected because message {first} is invalid"
                )))
            })
            .collect();
        for (i, err) in unsendable {
            results[i] = Err(err);
        }
        Self { results }
    }

    /// The ids, when every message was published.
    fn check(results: Vec<Result<String, Error>>) -> Result<Vec<String>, BatchError> {
        if results.iter().all(Result::is_ok) {
            Ok(results.into_iter().map(Result::unwrap).collect())
        } else {
            Err(Self { results })
        }
    }
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let failed = self.failed().count();
        let total = self.results.len();
        write!(f, "{failed} of {total} messages failed to publish")?;
        if let Some((i, err)) = self.failed().next() {
            write!(f, "; message {i}: {}", err.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for BatchError {}

impl From<BatchError> for Error {
    fn from(err: BatchError) -> Self {
        let code = err
            .failed()
            .next()
            .map_or(ErrCode::Unknown, |(_, err)| err.code);
        Error::new(code, err.to_string())
    }
}

/// Permission marker types for [`TopicRef`]. Each permission corresponds to a
/// trait in [`pubsub`](super).
pub mod perms {
    use super::{TopicPerms, sealed::Sealed};

    /// Permission to publish messages ([`Publisher`](super::Publisher) or
    /// [`OrderedPublisher`](super::OrderedPublisher)).
    pub enum Publisher {}

    impl Sealed for Publisher {}

    impl TopicPerms for Publisher {
        type Id = Self;
    }
}

mod sealed {
    pub trait Sealed {}
}

/// Sealed trait implemented by topic permission markers in [`perms`].
pub trait TopicPerms: sealed::Sealed {
    /// Always `Self`. [`Topic::reference`] returns `TopicRef<P::Id, …>`,
    /// which the compiler cannot work back from to `P`, so `P` is never
    /// inferred.
    #[doc(hidden)]
    type Id: TopicPerms;
}

/// A copyable, permission-scoped reference to a [`Topic`], created by
/// [`Topic::reference`].
///
/// Exposes only the methods permitted by `P` (for example,
/// `TopicRef<perms::Publisher, T>` can publish). Library code should accept the
/// corresponding trait ([`Publisher`] or [`OrderedPublisher`]) instead of
/// `TopicRef` directly.
pub struct TopicRef<P, T, E = Json, O = Unordered> {
    name: &'static str,
    perms: PhantomData<fn() -> P>,
    _marker: PhantomData<Carries<T, E, O>>,
}

/// A permission-scoped reference to an [`OrderedTopic`].
pub type OrderedTopicRef<P, T, E = Json> = TopicRef<P, T, E, Ordered>;

impl<P, T, E, O> Clone for TopicRef<P, T, E, O> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P, T, E, O> Copy for TopicRef<P, T, E, O> {}

impl<P, T, E, O> TopicRef<P, T, E, O> {
    /// Returns the name of the referenced topic.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The topic, to publish through.
    const fn topic(&self) -> Topic<T, E, O> {
        Topic::new(self.name)
    }
}

impl<T, E: Encoding<T>> TopicRef<perms::Publisher, T, E, Unordered> {
    /// See [`Topic::publish`].
    pub async fn publish(&self, data: &T) -> Result<String, Error> {
        self.topic().publish(data).await
    }

    /// See [`Topic::publish_with`].
    pub async fn publish_with(&self, data: &T, options: PublishOptions) -> Result<String, Error> {
        self.topic().publish_with(data, options).await
    }

    /// See [`Topic::publish_batch`].
    pub async fn publish_batch(
        &self,
        messages: &[BatchMessage<'_, T>],
    ) -> Result<Vec<String>, BatchError> {
        self.topic().publish_batch(messages).await
    }
}

impl<T, E: Encoding<T>> TopicRef<perms::Publisher, T, E, Ordered> {
    /// See [`Topic::publish`](Topic#method.publish-1).
    pub async fn publish(&self, data: &T, ordering_key: &str) -> Result<String, Error> {
        self.topic().publish(data, ordering_key).await
    }

    /// See [`Topic::publish_with`](Topic#method.publish_with-1).
    pub async fn publish_with(
        &self,
        data: &T,
        ordering_key: &str,
        options: PublishOptions,
    ) -> Result<String, Error> {
        self.topic().publish_with(data, ordering_key, options).await
    }

    /// See [`Topic::publish_batch`](Topic#method.publish_batch-1).
    pub async fn publish_batch(
        &self,
        messages: &[OrderedBatchMessage<'_, T>],
    ) -> Result<Vec<String>, BatchError> {
        self.topic().publish_batch(messages).await
    }
}

/// Trait for publishing messages of type `T` to an unordered topic.
///
/// Implemented by [`TopicRef`] when granted [`perms::Publisher`]. Accept
/// `&impl Publisher<T>` in helper functions so they work with references and
/// test fakes:
///
/// ```no_run
/// # use encore::pubsub::{perms, Publisher, Topic};
/// # static SIGNUPS: Topic<String> = Topic::new("signups");
/// async fn signed_up(topic: &impl Publisher<String>, user: &String) -> Result<(), encore::Error> {
///     topic.publish(user).await?;
///     Ok(())
/// }
///
/// # async fn f(user: String) -> Result<(), encore::Error> {
/// signed_up(&SIGNUPS.reference::<perms::Publisher>(), &user).await?;
/// # Ok(())
/// # }
/// ```
///
/// [`Topic`] intentionally does not implement this trait so Encore can track
/// permissions statically via [`Topic::reference`]:
///
/// ```compile_fail,E0277
/// # use encore::pubsub::{Publisher, Topic};
/// # static SIGNUPS: Topic<String> = Topic::new("signups");
/// # async fn signed_up(topic: &impl Publisher<String>) {}
/// # async fn f() {
/// signed_up(&SIGNUPS).await;
/// # }
/// ```
///
/// Methods return `impl Future + Send` (making the trait compatible with
/// spawned tasks, though not dyn-compatible).
pub trait Publisher<T>: Send + Sync {
    /// See [`Topic::publish`].
    fn publish(&self, data: &T) -> impl Future<Output = Result<String, Error>> + Send {
        self.publish_with(data, PublishOptions::default())
    }

    /// See [`Topic::publish_with`].
    fn publish_with(
        &self,
        data: &T,
        options: PublishOptions,
    ) -> impl Future<Output = Result<String, Error>> + Send;

    /// See [`Topic::publish_batch`].
    fn publish_batch(
        &self,
        messages: &[BatchMessage<'_, T>],
    ) -> impl Future<Output = Result<Vec<String>, BatchError>> + Send;

    /// Returns the name of the topic.
    fn name(&self) -> &'static str;
}

/// Trait for publishing messages of type `T` with ordering keys to an ordered
/// topic.
///
/// Implemented by [`OrderedTopicRef`] when granted [`perms::Publisher`]. Accept
/// `&impl OrderedPublisher<T>` in helper functions.
pub trait OrderedPublisher<T>: Send + Sync {
    /// See [`Topic::publish`](Topic#method.publish-1).
    fn publish(
        &self,
        data: &T,
        ordering_key: &str,
    ) -> impl Future<Output = Result<String, Error>> + Send {
        self.publish_with(data, ordering_key, PublishOptions::default())
    }

    /// See [`Topic::publish_with`](Topic#method.publish_with-1).
    fn publish_with(
        &self,
        data: &T,
        ordering_key: &str,
        options: PublishOptions,
    ) -> impl Future<Output = Result<String, Error>> + Send;

    /// See [`Topic::publish_batch`](Topic#method.publish_batch-1).
    fn publish_batch(
        &self,
        messages: &[OrderedBatchMessage<'_, T>],
    ) -> impl Future<Output = Result<Vec<String>, BatchError>> + Send;

    /// Returns the name of the topic.
    fn name(&self) -> &'static str;
}

impl<T: Sync, E: Encoding<T>> Publisher<T> for TopicRef<perms::Publisher, T, E, Unordered> {
    fn publish_with(
        &self,
        data: &T,
        options: PublishOptions,
    ) -> impl Future<Output = Result<String, Error>> + Send {
        self.publish_with(data, options)
    }

    fn publish_batch(
        &self,
        messages: &[BatchMessage<'_, T>],
    ) -> impl Future<Output = Result<Vec<String>, BatchError>> + Send {
        self.publish_batch(messages)
    }

    fn name(&self) -> &'static str {
        self.name
    }
}

impl<T: Sync, E: Encoding<T>> OrderedPublisher<T> for TopicRef<perms::Publisher, T, E, Ordered> {
    fn publish_with(
        &self,
        data: &T,
        ordering_key: &str,
        options: PublishOptions,
    ) -> impl Future<Output = Result<String, Error>> + Send {
        self.publish_with(data, ordering_key, options)
    }

    fn publish_batch(
        &self,
        messages: &[OrderedBatchMessage<'_, T>],
    ) -> impl Future<Output = Result<Vec<String>, BatchError>> + Send {
        self.publish_batch(messages)
    }

    fn name(&self) -> &'static str {
        self.name
    }
}

/// Async handler function signature for a [`Subscription`].
///
/// Returning `Err` triggers redelivery according to the subscription's retry
/// policy.
pub type Handler<T> = fn(Message<T>) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>;

/// A subscription that delivers messages from a [`Topic`] to a handler function.
pub struct Subscription<T> {
    name: &'static str,
    topic: &'static str,
    decode: fn(&[u8]) -> Result<T, Error>,
    handler: Handler<T>,
    started: AtomicBool,
}

impl<T> Subscription<T> {
    /// Declares a subscription to `topic`.
    ///
    /// This constructor is `const` so it can initialize a module-scope `static`.
    /// Pass a closure returning a boxed future (`|msg| Box::pin(send_welcome(msg))`),
    /// or annotate the `static` with
    /// [`#[encore::pubsub::register]`](macro@register) to pass `send_welcome`
    /// directly and start the subscription automatically at startup.
    ///
    /// ```no_run
    /// # use std::time::Duration;
    /// # use encore::pubsub::{Message, Subscription, Topic};
    /// # static SIGNUPS: Topic<String> = Topic::new("signups");
    /// # async fn send_welcome(_: Message<String>) -> Result<(), encore::Error> { Ok(()) }
    /// static WELCOME: Subscription<String> =
    ///     Subscription::new(&SIGNUPS, "send-welcome", |msg| Box::pin(send_welcome(msg)))
    ///         .ack_deadline(Duration::from_secs(60))
    ///         .max_attempts(5);
    /// ```
    pub const fn new<E: Encoding<T>, O>(
        topic: &'static Topic<T, E, O>,
        name: &'static str,
        handler: Handler<T>,
    ) -> Self {
        Self {
            name,
            topic: topic.name,
            decode: E::decode,
            handler,
            started: AtomicBool::new(false),
        }
    }

    /// Sets how long the broker waits for acknowledgment before it can
    /// redeliver a message. Defaults to 30 seconds.
    ///
    /// GCP pull uses this deadline for the initial lease and each renewal,
    /// rounded up to whole seconds and limited to 10–600 seconds. GCP push
    /// uses it directly.
    pub const fn ack_deadline(self, _deadline: Duration) -> Self {
        self
    }

    /// Sets how long Encore renews a pulled message's lease from receipt, including
    /// time queued. Defaults to 1 hour or `ack_deadline`, whichever is longer.
    /// Must be at least `ack_deadline`. SQS caps this at 12 hours.
    /// When renewals stop, the handler keeps running and the broker may
    /// redeliver the message. Ignored for push subscriptions.
    pub const fn max_lease_duration(self, _duration: Duration) -> Self {
        self
    }

    /// Sets how long undelivered messages are retained before expiring
    /// (defaults to 7 days).
    pub const fn message_retention(self, _retention: Duration) -> Self {
        self
    }

    /// Sets the minimum retry backoff after a failed delivery (defaults to 10
    /// seconds).
    pub const fn min_backoff(self, _backoff: Duration) -> Self {
        self
    }

    /// Sets the maximum retry backoff after a failed delivery (defaults to 10
    /// minutes).
    pub const fn max_backoff(self, _backoff: Duration) -> Self {
        self
    }

    /// Sets the maximum number of times a message is delivered, including the
    /// first delivery, before it is moved to the dead-letter queue (defaults to
    /// 100). Must be between 1 (no retries) and 100. On GCP, the minimum is 5,
    /// so lower values behave as 5.
    pub const fn max_attempts(self, _attempts: u32) -> Self {
        self
    }

    /// Limits how many messages this subscription processes concurrently in
    /// each service instance (defaults to 100). Must be at least 1. On an ordered
    /// topic, messages sharing an ordering key are processed one at a time.
    ///
    /// It has no effect on GCP Cloud Run for unordered topics, whose messages
    /// are pushed with a concurrency GCP adapts.
    pub const fn max_concurrency(self, _concurrency: u32) -> Self {
        self
    }

    /// Filters which messages are delivered to this subscription based on their
    /// attributes. Unmatched messages are skipped before delivery (defaults to
    /// receiving all messages).
    ///
    /// Uses a cloud-portable subset of [CEL](https://cel.dev), the language
    /// policies are written in:
    ///
    /// ```text
    /// .filter(r#"attrs.region in ["eu-west-1", "eu-north-1"] && !attrs.kind.startsWith("test-")"#)
    /// ```
    ///
    /// Supported operations:
    /// - Comparisons: `attrs.region == "eu"`, `!=`, `in [...]`, and
    ///   `.startsWith("eu-")` (use `attrs["iana.org-lang"]` for attribute
    ///   names containing characters outside letters, digits, and `_`).
    /// - Presence checks: `has(attrs.region)`, or `"iana.org-lang" in attrs`.
    ///   A missing attribute reads as the empty string, so positive value
    ///   checks evaluate to false if it is missing, while negated checks
    ///   evaluate to true.
    /// - Boolean logic: `&&`, `||`, `!`, and parentheses.
    ///
    /// Must be a string literal so Encore can parse and validate it against
    /// cloud provider limits.
    pub const fn filter(self, _filter: &'static str) -> Self {
        self
    }

    /// Assigns this subscription to a named worker declared in the `workers`
    /// section of the service's `encore.service.json`.
    ///
    /// Only that worker process consumes messages for this subscription. If
    /// omitted, the service's main process consumes it. Must be a string
    /// literal.
    pub const fn worker(self, _worker: &'static str) -> Self {
        self
    }

    /// Attaches a key/value tag to the subscription (for example,
    /// `.tag("data", "pci")`) for policy and governance tooling.
    ///
    /// Call once per tag with unique keys. Both `key` and `value` must be string
    /// literals so Encore can parse them statically. Keys must start with a
    /// letter, contain only lowercase letters, digits, `_`, and `-`, and must
    /// not start with `encore` (reserved for Encore's own tags). Values use the
    /// same character set or may be empty. Each key and value is at most 63
    /// characters, and a subscription may have at most 32 tags.
    ///
    /// ```no_run
    /// # use encore::pubsub::{Message, Subscription, Topic};
    /// # static SIGNUPS: Topic<String> = Topic::new("signups");
    /// # async fn send_welcome(_: Message<String>) -> Result<(), encore::Error> { Ok(()) }
    /// static WELCOME: Subscription<String> =
    ///     Subscription::new(&SIGNUPS, "send-welcome", |msg| Box::pin(send_welcome(msg)))
    ///         .tag("team", "growth");
    /// ```
    pub const fn tag(self, _key: &'static str, _value: &'static str) -> Self {
        self
    }

    /// Returns the name this subscription was declared with.
    pub const fn name(&self) -> &'static str {
        self.name
    }
}

impl<T: Send + 'static> Subscription<T> {
    /// Starts consuming messages for this subscription if it has not already
    /// been started.
    ///
    /// Subscriptions annotated with
    /// [`#[encore::pubsub::register]`](macro@register) are started
    /// automatically; call this manually for unregistered subscriptions.
    pub fn start(&'static self) -> Result<(), Error> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let subscription = core()
            .pubsub()
            .subscription(core_pubsub::SubName {
                topic: self.topic.into(),
                subscription: self.name.into(),
            })
            .ok_or_else(|| {
                Error::not_found(format!(
                    "subscription {:?} on topic {:?} is not configured",
                    self.name, self.topic
                ))
            })?;
        let (topic, name) = (self.topic, self.name);
        core().tokio_handle().spawn(async move {
            let handler = Arc::new(Runner { subscription: self });
            if let Err(err) = subscription.subscribe(handler).await {
                eprintln!("encore: subscription {name:?} on topic {topic:?} stopped: {err}");
            }
        });
        Ok(())
    }
}

impl<T: Send + 'static> Subscription<T> {
    /// Hands the subscription's handler what the test `test` published to
    /// its topic and it has not handled: see [`testing::deliver`].
    pub(crate) async fn deliver_in(&'static self, test: &testing::Scope) -> Result<usize, Error> {
        use encore_sdk_core::telemetry::opentelemetry::Context;
        use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt;
        use encore_sdk_core::test_scope::MAX_DELIVERIES;

        let scope = test.core_scope()?;
        let mut handled = 0;
        while let Some(delivery) = scope.next_delivery(self.topic, self.name) {
            if handled == MAX_DELIVERIES {
                return Err(Error::new(
                    ErrCode::ResourceExhausted,
                    format!(
                        "subscription {:?} processed {MAX_DELIVERIES} messages in a single \
                         deliver() call and more remain: check whether the handler publishes \
                         back to its own topic {:?} on every invocation",
                        self.name, self.topic
                    ),
                ));
            }
            let published = delivery.message;
            // The Request Context fields the message carries are the
            // handler's context, as in a real delivery.
            let mut attributes = published.attributes;
            let fields = Values::take_attributes(&mut attributes);
            let context = fields.in_context(&Context::new());
            let outcome = async {
                let message = Message {
                    data: (self.decode)(&published.payload)?,
                    id: published.id,
                    raw_data: published.payload,
                    ordering_key: published.ordering_key,
                    attributes,
                    publish_time: published.publish_time,
                    delivery_attempt: delivery.attempt,
                };
                (self.handler)(message).await
            }
            .with_context(context)
            .await;
            scope.settle_delivery(self.topic, self.name, outcome.is_ok());
            outcome?;
            handled += 1;
        }
        Ok(handled)
    }
}

/// Hands the runtime's messages to a subscription's handler.
struct Runner<T: 'static> {
    subscription: &'static Subscription<T>,
}

impl<T> fmt::Debug for Runner<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscription")
            .field("topic", &self.subscription.topic)
            .field("name", &self.subscription.name)
            .finish()
    }
}

impl<T: Send + 'static> core_pubsub::SubscriptionHandler for Runner<T> {
    fn handle_message(
        &self,
        msg: Arc<core_pubsub::Message>,
        span_ctx: encore_sdk_core::telemetry::SpanContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), encore_sdk_core::api::Error>> + Send + 'static>>
    {
        use encore_sdk_core::telemetry::opentelemetry::Context;
        use encore_sdk_core::telemetry::opentelemetry::trace::{FutureExt, TraceContextExt};

        let subscription = self.subscription;
        // What the handler does is traced under the delivery's span, with the
        // Request Context fields the message carries. Their attributes are
        // Encore's: the handler reads the fields from its context.
        let mut attributes = msg.data.attrs.clone();
        let fields = Values::take_attributes(&mut attributes);
        let mut delivery = Context::new().with_remote_span_context(span_ctx);
        if !fields.is_empty() {
            delivery = fields.in_context(&delivery);
        }
        let handle = async move {
            // What the core records of a failure: no client is answered
            // with it, so the message is all internal.
            let failed = |err: Error| {
                let code = encore_sdk_core::api::ErrCode::from(err.code);
                encore_sdk_core::api::Error {
                    code,
                    message: code.default_public_message().into(),
                    internal_message: Some(err.message),
                    stack: None,
                    details: None,
                    exception: None,
                }
            };
            let message = Message {
                id: msg.id.clone(),
                data: (subscription.decode)(&msg.data.raw_body).map_err(failed)?,
                raw_data: msg.data.raw_body.clone(),
                ordering_key: msg.ordering_key.clone(),
                attributes,
                publish_time: msg.publish_time.into(),
                delivery_attempt: msg.attempt,
            };
            (subscription.handler)(message).await.map_err(failed)
        };
        Box::pin(handle.with_context(delivery))
    }
}

/// What `#[encore::pubsub::register]` expands to. Not for use by hand: it
/// changes with the macro.
#[doc(hidden)]
pub mod __private {
    use super::*;

    pub use linkme;

    /// A subscription, whatever its message type.
    pub trait AnySubscription: Sync {
        fn start(&'static self) -> Result<(), Error>;
    }

    impl<T: Send + 'static> AnySubscription for Subscription<T> {
        fn start(&'static self) -> Result<(), Error> {
            Subscription::start(self)
        }
    }

    /// Every subscription registered to be started with the app, collected at
    /// link time: a `static` says nothing of itself until it is used.
    #[linkme::distributed_slice]
    pub static SUBSCRIPTIONS: [&'static dyn AnySubscription];
}

/// Starts every subscription registered with
/// [`#[encore::pubsub::register]`](macro@register). Called when the
/// app starts; not under `encore test`, where nothing handles what a test
/// publishes.
pub(crate) fn start_registered() {
    if core().postgres().isolates_instances() {
        return;
    }
    for subscription in __private::SUBSCRIPTIONS {
        if let Err(err) = subscription.start() {
            eprintln!("encore: {err}");
        }
    }
    core().pubsub().subscriptions_started();
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use encore_sdk_core::pubsub::SubscriptionHandler as _;

    use super::*;
    use crate::reqctx::Field;

    static USER: Field<String> = Field::new("user").pubsub();
    static EVENTS: Topic<String> = Topic::new("events");
    /// The field and attributes each message was handled with.
    type Seen = (Option<String>, HashMap<String, String>);
    static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());
    static AUDIT: Subscription<String> = Subscription::new(&EVENTS, "audit", |msg| {
        Box::pin(async move {
            SEEN.lock().unwrap().push((USER.get(), msg.attributes));
            Ok(())
        })
    });

    #[test]
    fn publish_options_add_attributes_one_at_a_time_or_all_at_once() {
        let tags = HashMap::from([
            ("source".to_string(), "web".to_string()),
            ("tier".to_string(), "free".to_string()),
        ]);
        // A map, or pairs; a later value for a name replaces an earlier one.
        let options = PublishOptions::new()
            .attributes(tags)
            .attributes([("tier", "pro")])
            .attribute("region", "eu");
        let want: HashMap<String, String> = [("source", "web"), ("tier", "pro"), ("region", "eu")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(options.attributes, want);
    }

    #[test]
    fn a_message_names_its_encoding_s_content_type_unless_its_publisher_does() {
        let content_type = |encoded: fn(&mut HashMap<String, String>), given: &[(&str, &str)]| {
            let mut attributes: HashMap<String, String> = given
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            encoded(&mut attributes);
            attributes.remove(CONTENT_TYPE_ATTRIBUTE)
        };
        let json = with_content_type::<String, Json>;
        let raw = with_content_type::<Vec<u8>, Raw>;
        assert_eq!(content_type(json, &[]).as_deref(), Some("application/json"));
        assert_eq!(
            content_type(raw, &[]).as_deref(),
            Some("application/octet-stream")
        );
        #[cfg(feature = "protobuf")]
        assert_eq!(
            content_type(with_content_type::<prost_types::Duration, Protobuf>, &[]).as_deref(),
            Some("application/protobuf")
        );
        let own = [(CONTENT_TYPE_ATTRIBUTE, "application/avro")];
        assert_eq!(content_type(raw, &own).as_deref(), Some("application/avro"));
    }

    #[test]
    fn a_handler_runs_with_the_fields_its_message_carries() {
        let message = Arc::new(core_pubsub::Message {
            id: "1".into(),
            publish_time: SystemTime::now().into(),
            attempt: 1,
            ordering_key: None,
            data: core_pubsub::MessageData {
                attrs: HashMap::from([
                    ("encore_ctx_user".into(), "ImFkYSI".into()),
                    ("source".into(), "test".into()),
                ]),
                raw_body: b"\"hi\"".to_vec(),
            },
        });
        let runner = Runner {
            subscription: &AUDIT,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(runner.handle_message(
            message,
            encore_sdk_core::telemetry::SpanContext::empty_context(),
        ))
        .unwrap();
        let seen = SEEN.lock().unwrap();
        assert_eq!(
            *seen,
            [(
                Some("ada".to_string()),
                HashMap::from([("source".to_string(), "test".to_string())])
            )]
        );
    }

    #[test]
    fn each_message_is_answered_for_in_its_place() {
        let results = settle(
            4,
            vec![
                Ok("a".to_string()),
                Err(anyhow::anyhow!("refused")),
                Ok("c".to_string()),
            ],
        );
        assert_eq!(results[0].as_deref().unwrap(), "a");
        assert_eq!(results[1].as_ref().unwrap_err().code, ErrCode::Unavailable);
        assert_eq!(results[2].as_deref().unwrap(), "c");
        // Not answered for: not published.
        assert!(results[3].is_err());
        assert!(BatchError::check(results).is_err());
    }

    #[test]
    fn a_batch_published_whole_is_its_ids() {
        let results = settle(2, vec![Ok("a".into()), Ok("b".into())]);
        assert_eq!(BatchError::check(results).unwrap(), ["a", "b"]);
    }
}
