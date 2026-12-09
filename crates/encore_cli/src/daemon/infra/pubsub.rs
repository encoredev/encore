//! The local Pub/Sub brokers: one for each app and infra namespace, kept on
//! disk, open for as long as the daemon runs.
//!
//! A broker belongs to the namespace, not to a session (see
//! `workspace/docs/adr/0005-the-broker-keeps-its-messages.md`). A session
//! serves it to its services on a port of its own for as long as it is open
//! and listens to what it reports. The API reads and changes it whether or not
//! a session is open, which is what lets a subscription be paused, or a poison
//! message discarded, before the app starts again.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use encore_infra_emu::nsq::{self, ChannelConfig, Description, Event, Nsqd};
use encore_lib::settings::{RemappedTopic, ResourceBindings};
use encore_parser::AppProto;
use encore_pubsub_filter::Filter;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::daemon::infra::postgres::ClusterId;
use crate::daemon::run::runtime_config::ensure_valid_nsq_name;

/// How many events a session that falls behind can miss before it is told
/// it lagged. Only the feed loses anything: a channel with messages waiting
/// says so again.
const EVENT_BUFFER: usize = 4096;

/// A namespace's broker, and the events it reports, for whoever listens.
pub struct Broker {
    nsqd: Arc<Nsqd>,
    events: broadcast::Sender<Event>,
}

impl Broker {
    /// The broker itself.
    pub fn nsqd(&self) -> &Arc<Nsqd> {
        &self.nsqd
    }

    /// Everything the broker reports from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }
}

/// Every broker opened, by the directory it is kept in. An async lock: it is
/// held while a broker is opened, so that one directory is never opened twice.
static BROKERS: LazyLock<tokio::sync::Mutex<HashMap<PathBuf, Arc<Broker>>>> =
    LazyLock::new(Default::default);

/// The broker kept in `dir`, opened if it is not open yet. Opening reads the
/// store back, so it is done on the blocking pool; the broker then runs on
/// the Tokio runtime.
pub async fn broker(dir: &Path) -> nsq::Result<Arc<Broker>> {
    let mut brokers = BROKERS.lock().await;
    if let Some(broker) = brokers.get(dir) {
        return Ok(broker.clone());
    }
    let (events, _) = broadcast::channel(EVENT_BUFFER);
    let observer = {
        let events = events.clone();
        Arc::new(move |event: Event| {
            let _ = events.send(event);
        })
    };
    let opts = nsq::Options {
        dir: Some(dir.to_path_buf()),
        observer: Some(observer),
        describe: Some(Arc::new(describe)),
        ..Default::default()
    };
    let nsqd = tokio::task::spawn_blocking(move || Nsqd::open(opts))
        .await
        .map_err(|err| nsq::Error::Other(format!("failed to open pub/sub broker: {err}")))??;
    let broker = Arc::new(Broker {
        nsqd: Arc::new(nsqd),
        events,
    });
    brokers.insert(dir.to_path_buf(), broker.clone());
    Ok(broker)
}

/// Closes the broker kept in `dir`, if it is open: for a namespace whose data
/// is about to be removed. Whoever still holds it holds a broker on files that
/// are gone; the next to ask for the broker opens one afresh.
pub async fn close(dir: &Path) {
    BROKERS.lock().await.remove(dir);
}

/// The directory the broker of an `(app, namespace)` is kept in.
///
/// The app's key and the namespace are directory names (see
/// [`data_dir_name`](crate::daemon::run::namespace::data_dir_name)), as for
/// the namespace's objects.
pub fn data_dir(cluster_id: &ClusterId) -> PathBuf {
    use crate::daemon::run::namespace::data_dir_name;
    encore_lib::paths::cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("encore"))
        .join("pubsub")
        .join(data_dir_name(&cluster_id.name))
        .join(data_dir_name(&cluster_id.namespace))
}

/// How much of a message's payload a preview shows, in characters.
const PREVIEW_CHARS: usize = 200;

/// What a message is, when its body is the SDK's envelope (`{"id", "attrs",
/// "body", "body_base64", "ordering_key"}`): the id its publisher gave it — what `publish()`
/// returned to the app and what its subscriber is handed — the start of its
/// payload, the ordering key it was published with to an ordered topic, and
/// the attributes subscription filters read. Anything else is shown as text.
///
/// A message published for a system test, which says so in an attribute
/// (the Request Context field `encore-test`, in a test session), is
/// delivered in order among that test's messages only: the key the broker
/// orders it by is the test's id and the message's own. An ordered
/// subscription delivers a key's messages one at a time, so one test's
/// message that fails and waits to be retried would otherwise hold back
/// every other test's with the same key. Its subscribers read the key it was
/// published with, which the message itself carries.
pub fn describe(body: &[u8]) -> Description {
    match open_envelope(body) {
        Some(envelope) => Description {
            key: Some(envelope.id),
            preview: Some(shorten(&match &envelope.payload {
                Payload::Json(value) => value.to_string(),
                Payload::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            })),
            ordering_key: envelope.ordering_key.map(|key| {
                let test = envelope
                    .attrs
                    .get(&test_attribute())
                    .and_then(|field| crate::daemon::test::system::test_of(field));
                match test {
                    Some(test) => format!("{test}/{key}"),
                    None => key,
                }
            }),
            attributes: envelope.attrs,
        },
        None => Description {
            preview: Some(shorten(&String::from_utf8_lossy(body))),
            ..Default::default()
        },
    }
}

/// The message attribute that says which system test a message was
/// published for.
pub(crate) fn test_attribute() -> String {
    format!(
        "{}{}",
        encore_reqauth::reqctx::ATTRIBUTE_PREFIX,
        encore_telemetry::propagation::TEST_FIELD
    )
}

fn shorten(text: &str) -> String {
    match text.char_indices().nth(PREVIEW_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// A message as the SDK publishes it.
pub struct Envelope {
    pub id: String,
    pub attrs: BTreeMap<String, String>,
    pub payload: Payload,
    /// The key the broker delivers it in order by, and its subscribers read
    /// as its ordering key. The SDK sets it on a message published to an
    /// ordered topic.
    pub ordering_key: Option<String>,
}

/// What a message carries, as its subscribers get it.
#[derive(Debug, PartialEq)]
pub enum Payload {
    Json(Value),
    /// A payload that is not JSON as it stands (a `[]byte` or protobuf
    /// topic's, say), which the SDK carries as base64.
    Bytes(Vec<u8>),
}

/// Reads the SDK's envelope, if `body` is one.
pub fn open_envelope(body: &[u8]) -> Option<Envelope> {
    let Value::Object(mut envelope) = serde_json::from_slice::<Value>(body).ok()? else {
        return None;
    };
    let Value::String(id) = envelope.remove("id")? else {
        return None;
    };
    let attrs = match envelope.remove("attrs") {
        Some(Value::Object(attrs)) => attrs
            .into_iter()
            .map(|(key, value)| match value {
                Value::String(text) => (key, text),
                other => (key, other.to_string()),
            })
            .collect(),
        _ => BTreeMap::new(),
    };
    let ordering_key = match envelope.remove("ordering_key") {
        Some(Value::String(key)) => Some(key),
        _ => None,
    };
    let payload = match envelope.remove("body_base64") {
        Some(Value::String(encoded)) => Payload::Bytes(STANDARD.decode(encoded).ok()?),
        _ => Payload::Json(envelope.remove("body").unwrap_or(Value::Null)),
    };
    Some(Envelope {
        id,
        attrs,
        payload,
        ordering_key,
    })
}

/// Wraps a payload as the SDK's publisher does, with a new id, for `topic`,
/// with its ordering key on an ordered topic. Returns the id and the body to
/// publish, or why the message cannot be published: as the SDK refuses to, a
/// message to an ordered topic without a key, or with it empty, and one to an
/// unordered topic with a key.
pub fn seal_envelope(
    topic: &DeclaredTopic,
    payload: Value,
    attrs: &BTreeMap<String, String>,
    ordering_key: Option<&str>,
) -> Result<(String, Vec<u8>), String> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 12];
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    let id = hex::encode(bytes);
    let mut envelope = json!({ "id": id, "attrs": attrs, "body": payload });
    let name = &topic.name;
    match (topic.ordered, ordering_key) {
        (true, None) => {
            return Err(format!(
                "topic {name} is ordered, so a message needs an ordering key"
            ));
        }
        (true, Some("")) => return Err("the ordering key cannot be empty".to_string()),
        (true, Some(key)) => envelope["ordering_key"] = Value::String(key.to_string()),
        (false, Some(_)) => {
            return Err(format!(
                "topic {name} is not ordered, so a message cannot have an ordering key"
            ));
        }
        (false, None) => {}
    }
    let body = serde_json::to_vec(&envelope).unwrap_or_default();
    Ok((id, body))
}

/// An app's topics and subscriptions as it declares them, and the broker of
/// the namespace serving them, with a channel for each subscription.
pub struct AppPubSub {
    pub broker: Arc<Broker>,
    /// Sorted by name.
    pub topics: Vec<DeclaredTopic>,
}

/// A topic the app declares.
pub struct DeclaredTopic {
    pub name: String,
    /// Its name to the broker.
    pub nsq: String,
    pub doc: String,
    /// Each message has an ordering key, and the messages sharing a key are
    /// delivered in order.
    pub ordered: bool,
    /// Sorted by name.
    pub subscriptions: Vec<DeclaredSubscription>,
    /// Where it is when it is on an NSQ Encore doesn't run, which the broker
    /// knows nothing of.
    pub remapped: Option<RemappedTopic>,
}

/// Why a topic or subscription can't be acted on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicError {
    /// The app declares no such topic or subscription.
    NotFound(String),
    /// The topic is on an NSQ Encore doesn't run.
    Remapped(String),
}

impl std::fmt::Display for TopicError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TopicError::NotFound(msg) | TopicError::Remapped(msg) => f.write_str(msg),
        }
    }
}

impl From<TopicError> for String {
    fn from(err: TopicError) -> String {
        err.to_string()
    }
}

impl DeclaredTopic {
    /// The names of the subscriptions a published message was handed to,
    /// sorted: those whose filter it matched.
    pub fn delivered_to(&self, published: &nsq::Published) -> Vec<String> {
        self.subscriptions
            .iter()
            .filter(|s| published.channels.contains(&s.nsq))
            .map(|s| s.name.clone())
            .collect()
    }
}

/// A subscription the app declares.
pub struct DeclaredSubscription {
    pub name: String,
    /// Its channel's name to the broker.
    pub nsq: String,
    /// The service whose handler processes its messages.
    pub service: String,
    pub config: ChannelConfig,
}

impl AppPubSub {
    /// The app's Pub/Sub as `meta` declares it, served by the broker of the
    /// `(app, namespace)` `cluster`, opened if need be, but for the topics
    /// `bindings` put on an NSQ Encore doesn't run.
    pub async fn open(
        meta: &AppProto,
        cluster: &ClusterId,
        bindings: &ResourceBindings,
    ) -> nsq::Result<AppPubSub> {
        let broker = broker(&data_dir(cluster)).await?;
        configure(broker.nsqd(), &subscriptions(meta, bindings)).await;
        let resources = meta.data.resources.as_ref();
        let mut topics: Vec<DeclaredTopic> = resources
            .map(|r| {
                r.pubsub_topics
                    .values()
                    .map(|t| DeclaredTopic {
                        name: t.name.clone(),
                        nsq: ensure_valid_nsq_name(&t.name),
                        doc: t
                            .def
                            .as_ref()
                            .and_then(|d| d.doc.clone())
                            .unwrap_or_default(),
                        ordered: t.ordered,
                        subscriptions: Vec::new(),
                        remapped: bindings.pubsub_topic(&t.name),
                    })
                    .collect()
            })
            .unwrap_or_default();
        topics.sort_by(|a, b| a.name.cmp(&b.name));
        for sub in resources
            .map(|r| r.pubsub_subscriptions.values().collect::<Vec<_>>())
            .unwrap_or_default()
        {
            let Some(topic) = topics.iter_mut().find(|t| t.name == sub.topic) else {
                continue;
            };
            topic.subscriptions.push(DeclaredSubscription {
                name: sub.name.clone(),
                nsq: ensure_valid_nsq_name(&sub.name),
                service: sub
                    .def
                    .as_ref()
                    .map(|d| d.service_name.clone())
                    .unwrap_or_default(),
                config: channel_config(sub),
            });
        }
        for topic in &mut topics {
            topic.subscriptions.sort_by(|a, b| a.name.cmp(&b.name));
        }
        Ok(AppPubSub { broker, topics })
    }

    /// The broker.
    pub fn nsqd(&self) -> &Arc<Nsqd> {
        self.broker.nsqd()
    }

    /// The topic the app declares by this name, on the broker: one on an NSQ
    /// Encore doesn't run is refused, saying where it is.
    pub fn topic(&self, name: &str) -> Result<&DeclaredTopic, TopicError> {
        let topic = self.topics.iter().find(|t| t.name == name).ok_or_else(|| {
            let names: Vec<&str> = self.topics.iter().map(|t| t.name.as_str()).collect();
            TopicError::NotFound(match names.as_slice() {
                [] => format!("topic {name:?} not found (this app declares no topics)"),
                names => format!(
                    "topic {name:?} not found; available topics: {}",
                    names.join(", ")
                ),
            })
        })?;
        match &topic.remapped {
            Some(remapped) => Err(TopicError::Remapped(refusal(name, remapped))),
            None => Ok(topic),
        }
    }

    /// The subscription of `topic` the app declares by this name.
    pub fn subscription(
        &self,
        topic: &str,
        name: &str,
    ) -> Result<(&DeclaredTopic, &DeclaredSubscription), TopicError> {
        let topic = self.topic(topic)?;
        let sub = topic
            .subscriptions
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| {
                let names: Vec<&str> = topic
                    .subscriptions
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect();
                TopicError::NotFound(match names.as_slice() {
                    [] => format!(
                        "subscription {name:?} not found on topic {} (it has no subscriptions)",
                        topic.name
                    ),
                    names => format!(
                        "subscription {name:?} not found on topic {}; available subscriptions: {}",
                        topic.name,
                        names.join(", ")
                    ),
                })
            })?;
        Ok((topic, sub))
    }

    /// The Encore name of the topic the broker knows as `nsq`; `nsq` itself
    /// for one the app no longer declares.
    pub fn topic_name(&self, nsq: &str) -> String {
        self.topics
            .iter()
            .find(|t| t.nsq == nsq)
            .map_or_else(|| nsq.to_string(), |t| t.name.clone())
    }

    /// The Encore name of the subscription the broker knows as channel
    /// `channel` of topic `nsq_topic`; `channel` itself for one the app no
    /// longer declares.
    pub fn subscription_name(&self, nsq_topic: &str, channel: &str) -> String {
        self.topics
            .iter()
            .find(|t| t.nsq == nsq_topic)
            .and_then(|t| t.subscriptions.iter().find(|s| s.nsq == channel))
            .map_or_else(|| channel.to_string(), |s| s.name.clone())
    }
}

/// A declared subscription, as the broker knows it: its topic and channel by
/// their NSQ names, how it treats failures and old messages, and which
/// messages it receives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub topic: String,
    pub channel: String,
    pub config: ChannelConfig,
    /// Its filter: it is handed only the messages this matches. `None` takes
    /// them all, and one the metadata does not hold whole none.
    pub filter: Option<Result<Filter, String>>,
}

/// The app's subscriptions as the broker knows them, sorted: those of the
/// topics on it, which are those `bindings` don't put on an NSQ Encore doesn't
/// run.
pub fn subscriptions(meta: &AppProto, bindings: &ResourceBindings) -> Vec<Subscription> {
    let mut subs: Vec<Subscription> = meta
        .data
        .resources
        .as_ref()
        .map(|r| {
            r.pubsub_subscriptions
                .values()
                .filter(|s| bindings.pubsub_topic(&s.topic).is_none())
                .map(|s| Subscription {
                    topic: ensure_valid_nsq_name(&s.topic),
                    channel: ensure_valid_nsq_name(&s.name),
                    config: channel_config(s),
                    filter: s.filter.as_ref().map(|f| {
                        encore_parser::filter_from_proto(f).ok_or_else(|| {
                            format!("the metadata holds no tree of the filter `{}`", f.source)
                        })
                    }),
                })
                .collect()
        })
        .unwrap_or_default();
    subs.sort_by(|a, b| (&a.topic, &a.channel).cmp(&(&b.topic, &b.channel)));
    subs
}

/// Why topic `name`, which is where `remapped` says, can't be acted on: as
/// for a remapped database, Encore doesn't manage it.
pub fn refusal(name: &str, remapped: &RemappedTopic) -> String {
    format!(
        "topic {name:?} is remapped to {} by {}; Encore does not manage it, so use NSQ's own \
         tools there",
        remapped.uri(name),
        remapped.by
    )
}

/// Whether any of the app's topics is on the broker: one `bindings` don't put
/// on an NSQ Encore doesn't run. The broker isn't started when none is.
pub fn has_local_topics(meta: &AppProto, bindings: &ResourceBindings) -> bool {
    meta.data.resources.as_ref().is_some_and(|r| {
        r.pubsub_topics
            .keys()
            .any(|name| bindings.pubsub_topic(name).is_none())
    })
}

/// How many times a declared subscription's messages are delivered at most.
pub fn max_attempts(sub: &encore_lib::metapb::PubSubSubscription) -> u32 {
    sub.retry_policy
        .as_ref()
        .and_then(|r| u32::try_from(r.max_attempts).ok())
        .filter(|&n| n > 0)
        .unwrap_or(encore_parser::ir::DEFAULT_MAX_ATTEMPTS)
}

/// How a declared subscription's channel treats failures and old messages:
/// its retry policy and message retention, or the local defaults.
fn channel_config(sub: &encore_lib::metapb::PubSubSubscription) -> ChannelConfig {
    ChannelConfig {
        max_attempts: Some(max_attempts(sub)),
        retention: if sub.message_retention > 0 {
            std::time::Duration::from_nanos(sub.message_retention as u64)
        } else {
            nsq::DEFAULT_RETENTION
        },
    }
}

/// Creates the channel of every subscription the app declares, so that what
/// is published before its consumer first connects is kept for it, and sets
/// how each treats failures and old messages, and which messages it is
/// handed. A subscription whose filter changed, or that has one as the broker
/// is opened, has its waiting and retrying messages brought in line with it
/// before this returns, as a cloud subscription replaced with the new filter
/// would only be delivered the messages it matches.
pub async fn configure(nsqd: &Nsqd, subscriptions: &[Subscription]) {
    for sub in subscriptions {
        nsqd.configure_channel(&sub.topic, &sub.channel, sub.config);
        // The filter is the tree the metadata holds, which this daemon's
        // parser made: its source may be in a syntax filters are no longer
        // written in. One whose tree is missing is not seen, as the parser
        // leaves out a subscription whose filter it cannot read; handing it
        // every message would deliver what its author excluded, so it is
        // handed none.
        let filter = match &sub.filter {
            None => None,
            Some(Ok(filter)) => {
                let key = filter.expr().to_string();
                let filter = filter.clone();
                Some(nsq::ChannelFilter {
                    key,
                    takes: Arc::new(move |d: &Description| {
                        filter.matches(|name| d.attributes.get(name).map(String::as_str))
                    }),
                })
            }
            Some(Err(err)) => {
                tracing::warn!(
                    topic = sub.topic,
                    subscription = sub.channel,
                    error = %err,
                    "a subscription's filter cannot be read; it is handed no messages"
                );
                Some(nsq::ChannelFilter {
                    key: format!("unreadable: {err}"),
                    takes: Arc::new(|_: &Description| false),
                })
            }
        };
        match nsqd.filter_channel(&sub.topic, &sub.channel, filter).await {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                topic = sub.topic,
                subscription = sub.channel,
                discarded = n,
                "discarded the queued messages a subscription's new filter does not match"
            ),
            Err(err) => tracing::warn!(
                topic = sub.topic,
                subscription = sub.channel,
                error = %err,
                "could not bring a subscription's queue in line with its filter"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_known_by_the_id_its_publisher_gave_it() {
        let envelope = br#"{"id":"x","attrs":{"region":"eu"},"body":{"orderId":42}}"#;
        assert_eq!(
            describe(envelope),
            Description {
                key: Some("x".into()),
                preview: Some(r#"{"orderId":42}"#.into()),
                ordering_key: None,
                attributes: BTreeMap::from([("region".into(), "eu".into())]),
            }
        );
        let ordered = br#"{"id":"x","attrs":{},"body":null,"ordering_key":"cart-1"}"#;
        assert_eq!(describe(ordered).ordering_key.as_deref(), Some("cart-1"));

        // Published for a system test, it is ordered among that test's
        // messages: another test's with the same key is not behind it. The
        // key its subscribers read is the one it was published with.
        let for_test = |id: &str| {
            let field = encore_reqauth::reqctx::encode(format!("{id:?}").as_bytes());
            let body = format!(
                r#"{{"id":"x","attrs":{{"encore_ctx_encore-test":"{field}"}},"body":null,"ordering_key":"cart-1"}}"#
            );
            (
                describe(body.as_bytes()),
                open_envelope(body.as_bytes()).unwrap(),
            )
        };
        let (one, envelope) = for_test("4f2a91c03b7d5e68");
        assert_eq!(one.ordering_key.as_deref(), Some("4f2a91c03b7d5e68/cart-1"));
        assert_eq!(envelope.ordering_key.as_deref(), Some("cart-1"));
        assert_ne!(for_test("aaaa").0.ordering_key, one.ordering_key);
        assert_eq!(
            for_test("4f2a91c03b7d5e68").0.ordering_key,
            one.ordering_key
        );
        // A payload that is not JSON is carried as base64, and shown as it is.
        let bytes = br#"{"id":"x","attrs":{},"body":null,"body_base64":"cGxhaW4gYnl0ZXM="}"#;
        assert_eq!(describe(bytes).preview.as_deref(), Some("plain bytes"));
        assert_eq!(
            open_envelope(bytes).unwrap().payload,
            Payload::Bytes(b"plain bytes".to_vec())
        );
        assert_eq!(describe(b"plain text").key, None);
        assert_eq!(
            describe(b"plain text").preview.as_deref(),
            Some("plain text")
        );
        assert_eq!(describe(br#"{"id":42}"#).key, None);
        let long = "a".repeat(PREVIEW_CHARS + 10);
        assert!(describe(long.as_bytes()).preview.unwrap().ends_with('…'));
    }

    #[test]
    fn an_envelope_sealed_here_opens_as_the_sdk_would_read_it() {
        let mut topic = DeclaredTopic {
            name: "orders".into(),
            nsq: "orders".into(),
            doc: String::new(),
            ordered: false,
            subscriptions: Vec::new(),
            remapped: None,
        };
        let attrs = BTreeMap::from([("region".to_string(), "eu".to_string())]);
        let (id, body) = seal_envelope(&topic, json!({ "orderId": 42 }), &attrs, None).unwrap();
        let envelope = open_envelope(&body).unwrap();
        assert_eq!(envelope.id, id);
        assert_eq!(envelope.attrs, attrs);
        assert_eq!(envelope.payload, Payload::Json(json!({ "orderId": 42 })));
        assert_eq!(envelope.ordering_key, None);
        // An unordered topic's message has no key, as the SDK refuses one.
        let keyed = seal_envelope(&topic, json!({}), &attrs, Some("eu")).unwrap_err();
        assert!(keyed.contains("is not ordered"), "{keyed}");

        // An ordered topic's message has its key, beside its attributes.
        topic.ordered = true;
        let (_, body) = seal_envelope(&topic, json!({}), &attrs, Some("cart-1")).unwrap();
        let envelope = open_envelope(&body).unwrap();
        assert_eq!(envelope.ordering_key.as_deref(), Some("cart-1"));
        assert_eq!(envelope.attrs, attrs);
        // Without one, or with it empty, it is refused, as the SDK refuses it.
        let missing = seal_envelope(&topic, json!({}), &attrs, None).unwrap_err();
        assert!(missing.contains("needs an ordering key"), "{missing}");
        let empty = seal_envelope(&topic, json!({}), &attrs, Some("")).unwrap_err();
        assert!(empty.contains("cannot be empty"), "{empty}");
    }

    /// The broker has no channels for a topic on an NSQ Encore doesn't run,
    /// and isn't needed when every topic is on one.
    #[test]
    fn the_broker_has_only_the_topics_not_remapped() {
        use encore_lib::metapb;
        use encore_lib::settings::{NsqBroker, PubSubBinding};
        let mut resources = metapb::Resources::default();
        for (topic, sub) in [("orders", "ship"), ("signups", "welcome")] {
            resources.pubsub_topics.insert(
                topic.into(),
                metapb::PubSubTopic {
                    name: topic.into(),
                    ..Default::default()
                },
            );
            resources.pubsub_subscriptions.insert(
                format!("{topic}.{sub}"),
                metapb::PubSubSubscription {
                    topic: topic.into(),
                    name: sub.into(),
                    ..Default::default()
                },
            );
        }
        let meta = AppProto {
            data: metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            repo: Default::default(),
        };
        let mut bindings = ResourceBindings::default();
        bindings.pubsub.insert(
            "orders".into(),
            PubSubBinding::Nsq {
                hosts: vec!["nsq:4150".into()],
                topic: None,
            },
        );
        let channels: Vec<String> = subscriptions(&meta, &bindings)
            .into_iter()
            .map(|s| format!("{}/{}", s.topic, s.channel))
            .collect();
        assert_eq!(channels, ["signups/welcome"]);
        assert!(has_local_topics(&meta, &bindings));

        bindings.pubsub_broker = Some(NsqBroker {
            name: "team".into(),
            hosts: vec!["nsq:4150".into()],
            topic_prefix: None,
        });
        assert!(subscriptions(&meta, &bindings).is_empty());
        assert!(!has_local_topics(&meta, &bindings));
    }

    #[tokio::test]
    async fn a_filtered_subscription_is_handed_only_the_messages_it_matches() {
        use encore_lib::metapb;
        let sub = |name: &str, filter: Option<&str>| metapb::PubSubSubscription {
            topic: "orders".into(),
            name: name.into(),
            filter: filter.map(|source| encore_parser::filter_proto(source).unwrap()),
            ..Default::default()
        };
        let mut resources = metapb::Resources::default();
        resources
            .pubsub_subscriptions
            .insert("orders.all".into(), sub("all", None));
        resources.pubsub_subscriptions.insert(
            "orders.eu".into(),
            sub(
                "eu",
                Some(r#"attrs.region == "eu" && attrs.kind != "test""#),
            ),
        );
        let meta = AppProto {
            data: metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            repo: Default::default(),
        };
        let nsqd = Nsqd::open(nsq::Options {
            describe: Some(Arc::new(describe)),
            ..Default::default()
        })
        .unwrap();
        configure(&nsqd, &subscriptions(&meta, &Default::default())).await;

        let declared = |name: &str| DeclaredSubscription {
            name: name.into(),
            nsq: name.into(),
            service: "orders".into(),
            config: ChannelConfig::default(),
        };
        let topic = DeclaredTopic {
            name: "orders".into(),
            nsq: "orders".into(),
            doc: String::new(),
            ordered: false,
            subscriptions: vec![declared("all"), declared("eu")],
            remapped: None,
        };
        let published = [
            (vec![("region", "eu")], vec!["all", "eu"]),
            (vec![("region", "eu"), ("kind", "test")], vec!["all"]),
            (vec![("region", "us")], vec!["all"]),
            (vec![], vec!["all"]),
        ];
        for (attrs, delivered_to) in published {
            let attrs = attrs
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let (_, body) = seal_envelope(&topic, json!({}), &attrs, None).unwrap();
            let published = nsqd.publish("orders", body.into()).await.unwrap();
            // A publish says which subscriptions it was delivered to.
            assert_eq!(topic.delivered_to(&published), delivered_to, "{attrs:?}");
        }
        let waiting: BTreeMap<String, u64> = nsqd
            .channels()
            .await
            .into_iter()
            .map(|c| (c.channel, c.waiting))
            .collect();
        assert_eq!(
            waiting,
            BTreeMap::from([("all".into(), 4), ("eu".into(), 1)])
        );

        // The app changes the filter: what is queued that it does not match
        // is discarded, as a cloud subscription replaced with it would never
        // be delivered it. The same metadata again changes nothing.
        let mut meta = meta;
        let resources = meta.data.resources.as_mut().unwrap();
        resources.pubsub_subscriptions.insert(
            "orders.eu".into(),
            sub("eu", Some(r#"attrs.region == "us""#)),
        );
        for _ in 0..2 {
            configure(&nsqd, &subscriptions(&meta, &Default::default())).await;
            let waiting: BTreeMap<String, u64> = nsqd
                .channels()
                .await
                .into_iter()
                .map(|c| (c.channel, c.waiting))
                .collect();
            assert_eq!(
                waiting,
                BTreeMap::from([("all".into(), 4), ("eu".into(), 0)])
            );
        }
    }

    #[tokio::test]
    async fn a_namespace_has_one_broker_however_often_it_is_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let a = broker(dir.path()).await.unwrap();
        let b = broker(dir.path()).await.unwrap();
        assert!(Arc::ptr_eq(&a, &b));
    }
}
