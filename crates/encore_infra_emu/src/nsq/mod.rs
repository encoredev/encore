//! The local Pub/Sub broker: an NSQ (`nsqd`) server for local development —
//! a single-instance implementation of the
//! [NSQ TCP protocol](https://nsq.io/clients/tcp_protocol_spec.html) that
//! keeps its messages.
//!
//! [`Nsqd`] is the broker (topics, each fanning out to channels); [`Server`]
//! binds one to a TCP listener and serves the protocol. A broker opened on a
//! directory keeps everything there ([`Store`]): each channel's queue, whether
//! it is paused, and the history of every message, so a broker opened on the
//! same directory again carries on where the last one left off. Without a
//! directory the same is kept in memory.
//!
//! Beyond what nsqd does, a broker:
//! - refuses a message larger than [`MAX_MESSAGE_SIZE`];
//! - makes a message a dead letter of its channel once the channel's retry
//!   policy ([`ChannelConfig`]) is exhausted, rather than retrying it forever;
//! - delivers the messages sharing an *ordering key* in order, one at a time
//!   on each channel, as Pub/Sub's ordered topics do;
//! - hands a channel only the messages its filter takes, as a filtered
//!   Pub/Sub subscription is delivered only the messages it matches;
//! - lets its host see a channel's queue, pause and resume a channel or a
//!   whole topic, discard queued messages, and release dead ones;
//! - keeps every message, with each delivery attempt, for a while after its
//!   channels are done with it ([`HistoryLimits`]);
//! - tells its host what happens, as [`Event`]s.
//!
//! Bodies are opaque to the broker; a host that can read one says what it is
//! ([`Options::describe`]): the id its publisher gave it, a preview, the
//! ordering key it was published with, and the attributes channel filters
//! read. NSQ has no ordering keys, and the
//! client the Encore runtime uses sends only nsqd's commands, so the key
//! travels in the body, where an nsqd would carry it along unread. There is
//! no `nsqlookupd` discovery and no HTTP API — clients connect directly over
//! TCP, which is all the Encore runtime's NSQ client needs.

mod channel;
mod conn;
mod error;
mod message;
mod protocol;
mod store;
mod topic;
mod writer;

pub use channel::{
    ChannelConfig, ChannelKey, ChannelSummary, DEFAULT_RETENTION, QueuePage, QueuedMessage,
};
pub use error::{Error, Result};
pub use store::{
    AttemptRecord, DeliveryRecord, DeliveryState, HistoryQuery, MessageDetail, MessageSummary,
    Outcome, Store, format_id, parse_id,
};
pub use topic::Topic;

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;

use channel::{ChannelEvent, ChannelHandle, Pick};
use writer::{Write, Writer};

/// The largest message the broker takes, in bytes: the body as the publisher
/// sent it. A larger one is refused, never truncated.
pub const MAX_MESSAGE_SIZE: usize = 10 * 1024 * 1024;

/// Something that happened in the broker, as its host is told.
#[derive(Debug, Clone)]
pub enum Event {
    /// A message was stored, with a delivery on each of `channels`.
    Published {
        topic: String,
        id: String,
        key: Option<String>,
        size: u64,
        channels: Vec<String>,
    },
    /// A channel has messages to deliver and no consumer to deliver them to.
    /// Said at most once a second for a channel.
    Waiting { topic: String, channel: String },
    /// A message was handed to a consumer.
    AttemptStarted {
        topic: String,
        channel: String,
        id: String,
        key: Option<String>,
        /// What the consumer was told: 1 for the first attempt.
        attempt: u16,
    },
    /// A delivery attempt ended, leaving the message in state `next`.
    AttemptEnded {
        topic: String,
        channel: String,
        id: String,
        key: Option<String>,
        /// As [`AttemptStarted`](Event::AttemptStarted) said it.
        attempt: u16,
        outcome: Outcome,
        next: DeliveryState,
        /// When a retrying message is due (Unix ns).
        due_unix_ns: Option<i64>,
    },
    /// A channel, or with no channel a whole topic, was changed by request or
    /// by its retention.
    Changed {
        topic: String,
        channel: Option<String>,
        change: Change,
    },
}

/// What [`Event::Changed`] reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Paused,
    Resumed,
    /// This many messages were discarded (or will be, once in flight no more).
    Discarded(u64),
    /// This many dead or retrying messages were made to wait again.
    Released(u64),
    /// This many queued messages outlived the channel's retention.
    Expired(u64),
}

/// Told of every [`Event`]. It is called on the broker's own tasks, so it
/// must not block.
pub type Observer = Arc<dyn Fn(Event) + Send + Sync>;

/// What a host reads out of a message's body as it is published, kept with
/// the message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Description {
    /// The id its publisher gave it: what it can then be looked up by.
    pub key: Option<String>,
    /// A short look at what it carries, for listings.
    pub preview: Option<String>,
    /// The key it is delivered in order by: after every message published
    /// with the same key before it, on each channel.
    pub ordering_key: Option<String>,
    /// Its attributes, which channel filters read. Not stored.
    pub attributes: BTreeMap<String, String>,
}

/// Describes a message from its body.
pub type Describe = Arc<dyn Fn(&[u8]) -> Description + Send + Sync>;

/// A message as it was published: its id ([`format_id`]), and the channels
/// it was handed to, which are those of its topic that take it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub id: String,
    pub channels: Vec<String>,
}

/// Whether a channel takes a message, by its description: a channel with a
/// filter is handed only the messages it takes, and has no delivery of the
/// others.
pub type Filter = Arc<dyn Fn(&Description) -> bool + Send + Sync>;

/// A channel's [`Filter`], and the key it is known by: one set again with
/// the same key is taken to be the same filter.
#[derive(Clone)]
pub struct ChannelFilter {
    pub key: String,
    pub takes: Filter,
}

/// How much of what its channels are done with the broker keeps.
#[derive(Debug, Clone, Copy)]
pub struct HistoryLimits {
    /// For how long after the last of its channels was done with it.
    pub keep: Duration,
    /// At most this many body bytes in all; the oldest goes first.
    pub max_bytes: u64,
}

impl Default for HistoryLimits {
    fn default() -> Self {
        HistoryLimits {
            keep: Duration::from_secs(7 * 24 * 60 * 60),
            max_bytes: 1024 * 1024 * 1024,
        }
    }
}

/// How often history beyond its limits is collected.
const GC_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Options configuring the broker.
#[derive(Default)]
pub struct Options {
    /// Where the broker keeps its messages; in memory when `None`.
    pub dir: Option<PathBuf>,
    /// If true, log verbosely.
    pub verbose: bool,
    /// Told of everything that happens.
    pub observer: Option<Observer>,
    /// Says what each message published is.
    pub describe: Option<Describe>,
    pub history: HistoryLimits,
}

/// Which of a channel's queued messages to discard or release.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// These messages, by id ([`format_id`]) or by their publisher's id;
    /// every message when empty.
    pub messages: Vec<String>,
    /// Messages in these states; any state when empty.
    pub states: Vec<DeliveryState>,
}

/// A local Pub/Sub broker.
pub struct Nsqd {
    store: Arc<Store>,
    writer: Writer,
    topics: Mutex<BTreeMap<String, Arc<Topic>>>,
    observer: Option<Observer>,
    describe: Option<Describe>,
    gc: tokio::task::JoinHandle<()>,
    #[allow(dead_code)]
    verbose: bool,
}

impl std::fmt::Debug for Nsqd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Nsqd").finish_non_exhaustive()
    }
}

impl Drop for Nsqd {
    fn drop(&mut self) {
        self.gc.abort();
    }
}

impl Nsqd {
    /// Opens a broker: on `opts.dir`, finding its topics and channels as they
    /// were left, or in memory. Must be called within a Tokio runtime, which
    /// runs its channels.
    ///
    /// Blocks: it reads every channel back from the store. Call it from the
    /// blocking pool (`tokio::task::spawn_blocking`), as [`Server::start`]
    /// does.
    pub fn open(opts: Options) -> Result<Nsqd> {
        let store = Arc::new(match &opts.dir {
            Some(dir) => Store::open(dir, opts.describe.as_ref())?,
            None => Store::in_memory()?,
        });
        let gc = {
            let store = store.clone();
            let limits = opts.history;
            tokio::spawn(async move {
                let mut every = tokio::time::interval(GC_INTERVAL);
                loop {
                    every.tick().await;
                    let store = store.clone();
                    let collected = tokio::task::spawn_blocking(move || {
                        store.gc(
                            message::now_nanos(),
                            limits.keep.as_nanos() as i64,
                            limits.max_bytes,
                        )
                    })
                    .await;
                    if let Ok(Err(err)) = collected {
                        tracing::warn!("nsq: could not collect history: {err}");
                    }
                }
            })
        };
        let nsqd = Nsqd {
            writer: Writer::spawn(store.clone()),
            store,
            topics: Mutex::new(BTreeMap::new()),
            observer: opts.observer,
            describe: opts.describe,
            gc,
            verbose: opts.verbose,
        };
        {
            let mut topics = nsqd.topics.lock().unwrap();
            for (name, paused) in nsqd.store.topics()? {
                topics.insert(name.clone(), Arc::new(nsqd.new_topic(name, paused)));
            }
        }
        let now_ns = message::now_nanos();
        for (topic, channel) in nsqd.store.channels()? {
            let loaded = nsqd.store.load_channel(&topic, &channel, now_ns)?;
            nsqd.get_or_create_topic(&topic)
                .restore_channel(&channel, loaded);
        }
        Ok(nsqd)
    }

    /// The broker's message store, for reading history.
    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    /// Returns the topic of the given name, creating it if new.
    pub fn get_or_create_topic(&self, name: &str) -> Arc<Topic> {
        let mut topics = self.topics.lock().unwrap();
        topics
            .entry(name.to_string())
            .or_insert_with(|| {
                // One the store had was taken up as the broker was opened.
                self.writer.send(Write::Topic {
                    topic: name.to_string(),
                });
                Arc::new(self.new_topic(name.to_string(), false))
            })
            .clone()
    }

    fn new_topic(&self, name: String, paused: bool) -> Topic {
        Topic::new(
            name,
            self.store.clone(),
            self.writer.clone(),
            self.observer.clone(),
            paused,
        )
    }

    /// Waits until everything the broker's channels have reported is in the
    /// store, so that what is read from it next is up to date.
    pub async fn flush(&self) {
        self.writer.flush().await
    }

    fn topic(&self, name: &str) -> Option<Arc<Topic>> {
        self.topics.lock().unwrap().get(name).cloned()
    }

    fn channel(&self, topic: &str, channel: &str) -> Result<ChannelHandle> {
        self.topic(topic)
            .and_then(|t| t.channel(channel))
            .ok_or_else(|| Error::NotFound(format!("there is no channel {topic}/{channel}")))
    }

    /// Creates a topic and one of its channels, so that messages published
    /// before any consumer connects are kept for it. Mirrors how the daemon
    /// creates topics and channels from app metadata.
    pub fn create_channel(&self, topic: &str, channel: &str) {
        self.get_or_create_topic(topic)
            .get_or_create_channel(channel);
    }

    /// Creates a channel if need be, and sets how it treats failures and old
    /// messages.
    pub fn configure_channel(&self, topic: &str, channel: &str, config: ChannelConfig) {
        self.get_or_create_topic(topic)
            .get_or_create_channel(channel)
            .send(ChannelEvent::Configure(config));
    }

    /// Creates a channel if need be, and sets which messages it is handed:
    /// those `filter` takes, or with none all of them. When that changed, by
    /// the filters' keys, the channel's waiting and retrying messages the
    /// filter does not take are discarded, as if they had been published
    /// under it; returns how many. A broker just opened has no filters, as
    /// they are not stored, so the first filter set brings what it kept in
    /// line. Those in flight finish, and dead letters stay. A filter removed
    /// or widened brings nothing back: what it excluded was never queued.
    ///
    /// Publishes to the topic wait meanwhile, so none is routed by a filter
    /// no longer current, and changes to it happen one at a time.
    pub async fn filter_channel(
        &self,
        topic: &str,
        channel: &str,
        filter: Option<ChannelFilter>,
    ) -> Result<u64> {
        let handle = self.get_or_create_topic(topic);
        let target = handle.get_or_create_channel(channel);
        let _publishing = handle.publishing().await;
        if !handle.set_filter(channel, filter) {
            return Ok(0);
        }
        let filter = handle.filter(channel);
        // As each message is handed out, it is checked once more: one that
        // came back to the queue since, failed or released, is not sent.
        let gate = filter.clone().map(|takes| -> channel::Gate {
            let describe = self.describe.clone();
            Arc::new(move |body: &[u8]| {
                takes(&describe.as_ref().map(|d| d(body)).unwrap_or_default())
            })
        });
        target.send(ChannelEvent::Gate(gate));
        match filter {
            Some(filter) => self.discard_excluded(topic, channel, &filter).await,
            None => Ok(0),
        }
    }

    /// Discards the channel's waiting and retrying messages `filter` does not
    /// take, returning how many.
    async fn discard_excluded(&self, topic: &str, channel: &str, filter: &Filter) -> Result<u64> {
        let states = vec![DeliveryState::Waiting, DeliveryState::Retrying];
        let excluded = self.excluded(topic, channel, filter, &states).await?;
        // An empty selection would be every message.
        if excluded.is_empty() {
            return Ok(0);
        }
        let pick = Pick {
            seqs: Some(excluded),
            states,
        };
        let handle = self.channel(topic, channel)?;
        handle
            .ask(|reply| ChannelEvent::Discard { pick, reply })
            .await
            .ok_or_else(stopped)
    }

    /// The numbers of the channel's messages in `states` that `filter` does
    /// not take.
    async fn excluded(
        &self,
        topic: &str,
        channel: &str,
        filter: &Filter,
        states: &[DeliveryState],
    ) -> Result<HashSet<u64>> {
        let mut excluded = HashSet::new();
        let mut offset = 0;
        loop {
            let page = self
                .queue(topic, channel, states.to_vec(), offset, 256)
                .await?;
            if page.messages.is_empty() {
                break;
            }
            offset += page.messages.len();
            for queued in &page.messages {
                let Some(detail) = self.message(&queued.id).await? else {
                    continue;
                };
                if !filter(&self.describe(&detail.body)) {
                    excluded.extend(parse_id(&queued.id));
                }
            }
            if offset as u64 >= page.total {
                break;
            }
        }
        Ok(excluded)
    }

    /// What the host says a body is, if it says.
    pub(crate) fn describe(&self, body: &[u8]) -> Description {
        self.describe
            .as_ref()
            .map(|describe| describe(body))
            .unwrap_or_default()
    }

    /// Publishes `body` to `topic`, as a client's `PUB` does, returning the
    /// message's id and the channels it was handed to once it is stored.
    pub async fn publish(&self, topic: &str, body: Bytes) -> Result<Published> {
        let description = self.describe(&body);
        let mut published = self
            .get_or_create_topic(topic)
            .publish(vec![(description, body)], None)
            .await?;
        Ok(published.remove(0))
    }

    /// How every channel stands, by topic and channel.
    pub async fn channels(&self) -> Vec<ChannelSummary> {
        let topics: Vec<Arc<Topic>> = self.topics.lock().unwrap().values().cloned().collect();
        let mut out = Vec::new();
        for topic in topics {
            for (_, handle) in topic.channels() {
                if let Some(summary) = handle.ask(ChannelEvent::Summary).await {
                    out.push(summary);
                }
            }
        }
        out
    }

    /// Whether a topic is paused, when the broker has it.
    pub fn topic_paused(&self, topic: &str) -> Option<bool> {
        self.topic(topic).map(|t| t.is_paused())
    }

    /// A page of a channel's queue: its messages in `states` (any when
    /// empty).
    pub async fn queue(
        &self,
        topic: &str,
        channel: &str,
        states: Vec<DeliveryState>,
        offset: usize,
        limit: usize,
    ) -> Result<QueuePage> {
        let mut page = self
            .channel(topic, channel)?
            .ask(|reply| ChannelEvent::List {
                states,
                offset,
                limit,
                reply,
            })
            .await
            .ok_or_else(stopped)?;
        let seqs: Vec<u64> = page
            .messages
            .iter()
            .filter_map(|m| parse_id(&m.id))
            .collect();
        self.flush().await;
        let store = self.store.clone();
        let mut previews = tokio::task::spawn_blocking(move || store.previews(&seqs))
            .await
            .map_err(|err| Error::Other(err.to_string()))??;
        for message in &mut page.messages {
            if let Some(seq) = parse_id(&message.id) {
                message.preview = previews.remove(&seq);
            }
        }
        Ok(page)
    }

    /// Pauses a channel, or with no channel, the whole topic. Messages
    /// published meanwhile still queue.
    pub async fn pause(&self, topic: &str, channel: Option<&str>) -> Result<()> {
        self.set_paused(topic, channel, true).await
    }

    /// Resumes what [`pause`](Self::pause) paused.
    pub async fn resume(&self, topic: &str, channel: Option<&str>) -> Result<()> {
        self.set_paused(topic, channel, false).await
    }

    async fn set_paused(&self, topic: &str, channel: Option<&str>, paused: bool) -> Result<()> {
        match channel {
            Some(channel) => {
                let handle = self.channel(topic, channel)?;
                handle.send(ChannelEvent::Pause(paused));
                // Answered once the pause is in place.
                handle
                    .ask(ChannelEvent::Summary)
                    .await
                    .ok_or_else(stopped)?;
            }
            None => {
                let t = self.get_or_create_topic(topic);
                if t.is_paused() == paused {
                    return Ok(());
                }
                self.writer.send(Write::Paused {
                    topic: topic.to_string(),
                    channel: None,
                    paused,
                });
                t.set_paused(paused);
                for (_, handle) in t.channels() {
                    handle.ask(ChannelEvent::Summary).await;
                }
                if let Some(observer) = &self.observer {
                    observer(Event::Changed {
                        topic: topic.to_string(),
                        channel: None,
                        change: if paused {
                            Change::Paused
                        } else {
                            Change::Resumed
                        },
                    });
                }
            }
        }
        // A pause is kept from now on, the broker opened again or not.
        self.flush().await;
        Ok(())
    }

    /// Discards queued messages from a channel, or with no channel from each
    /// of the topic's. One in flight is discarded once its attempt ends.
    /// Returns how many.
    pub async fn discard(
        &self,
        topic: &str,
        channel: Option<&str>,
        selection: &Selection,
    ) -> Result<u64> {
        let pick = self.pick(selection).await?;
        let mut count = 0;
        for handle in self.targets(topic, channel)? {
            let pick = pick.clone();
            count += handle
                .ask(|reply| ChannelEvent::Discard { pick, reply })
                .await
                .ok_or_else(stopped)?;
        }
        self.flush().await;
        Ok(count)
    }

    /// Makes dead and retrying messages of a channel, or with no channel of
    /// each of the topic's, wait again, their attempts counted from zero.
    /// Returns how many.
    ///
    /// A dead letter its channel's filter does not take, because the filter
    /// changed since it died, is discarded instead: released, it would be
    /// handed to a subscriber that excludes it.
    pub async fn release(
        &self,
        topic: &str,
        channel: Option<&str>,
        selection: &Selection,
    ) -> Result<u64> {
        let mut pick = self.pick(selection).await?;
        if pick.states.is_empty() {
            pick.states = vec![DeliveryState::Dead, DeliveryState::Retrying];
        }
        let handle = self
            .topic(topic)
            .ok_or_else(|| Error::NotFound(format!("there is no topic {topic}")))?;
        // The filters stay as they are meanwhile.
        let _publishing = handle.publishing().await;
        let names: Vec<String> = match channel {
            Some(channel) => vec![channel.to_string()],
            None => handle
                .channels()
                .into_iter()
                .map(|(name, _)| name)
                .collect(),
        };
        let mut count = 0;
        for name in names {
            let target = self.channel(topic, &name)?;
            if let Some(filter) = handle.filter(&name)
                && pick.states.contains(&DeliveryState::Dead)
            {
                let dead = [DeliveryState::Dead];
                let excluded: HashSet<u64> = self
                    .excluded(topic, &name, &filter, &dead)
                    .await?
                    .into_iter()
                    .filter(|seq| pick.matches(*seq, DeliveryState::Dead))
                    .collect();
                if !excluded.is_empty() {
                    let discard = Pick {
                        seqs: Some(excluded),
                        states: dead.to_vec(),
                    };
                    target
                        .ask(|reply| ChannelEvent::Discard {
                            pick: discard,
                            reply,
                        })
                        .await
                        .ok_or_else(stopped)?;
                }
            }
            let pick = pick.clone();
            count += target
                .ask(|reply| ChannelEvent::Release { pick, reply })
                .await
                .ok_or_else(stopped)?;
        }
        self.flush().await;
        Ok(count)
    }

    fn targets(&self, topic: &str, channel: Option<&str>) -> Result<Vec<ChannelHandle>> {
        match channel {
            Some(channel) => Ok(vec![self.channel(topic, channel)?]),
            None => Ok(self
                .topic(topic)
                .ok_or_else(|| Error::NotFound(format!("there is no topic {topic}")))?
                .channels()
                .into_iter()
                .map(|(_, handle)| handle)
                .collect()),
        }
    }

    async fn pick(&self, selection: &Selection) -> Result<Pick> {
        let seqs = if selection.messages.is_empty() {
            None
        } else {
            let store = self.store.clone();
            let ids = selection.messages.clone();
            let seqs = tokio::task::spawn_blocking(move || {
                ids.iter()
                    .map(|id| match store.resolve(id)? {
                        Some(seq) => Ok(seq),
                        None => Err(Error::NotFound(format!("there is no message {id}"))),
                    })
                    .collect::<Result<HashSet<u64>>>()
            })
            .await
            .map_err(|err| Error::Other(err.to_string()))??;
            Some(seqs)
        };
        Ok(Pick {
            seqs,
            states: selection.states.clone(),
        })
    }

    /// Stored messages, newest first.
    pub async fn history(&self, query: HistoryQuery) -> Result<Vec<MessageSummary>> {
        self.flush().await;
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.history(&query))
            .await
            .map_err(|err| Error::Other(err.to_string()))?
    }

    /// One stored message, by its id or its publisher's.
    pub async fn message(&self, id: &str) -> Result<Option<MessageDetail>> {
        self.flush().await;
        let store = self.store.clone();
        let id = id.to_string();
        tokio::task::spawn_blocking(move || store.message(&id))
            .await
            .map_err(|err| Error::Other(err.to_string()))?
    }

    /// Drops the history of `topic`, or of every topic: the messages every
    /// channel is done with. Returns how many.
    pub async fn purge(&self, topic: Option<&str>) -> Result<u64> {
        self.flush().await;
        let store = self.store.clone();
        let topic = topic.map(str::to_string);
        tokio::task::spawn_blocking(move || store.purge(topic.as_deref()))
            .await
            .map_err(|err| Error::Other(err.to_string()))?
    }
}

fn stopped() -> Error {
    Error::Other("the channel has stopped".to_string())
}

/// An NSQ server bound to a TCP listener, serving a broker.
pub struct Server {
    /// The bound local address.
    pub addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
    nsqd: Arc<Nsqd>,
}

impl Server {
    /// Opens a broker and serves it on an ephemeral port of `127.0.0.1`.
    pub async fn start(opts: Options) -> Result<Server> {
        Self::start_on("127.0.0.1:0", opts).await
    }

    /// Opens a broker and serves it on `addr` (a port of 0 binds an open
    /// port).
    pub async fn start_on(addr: &str, opts: Options) -> Result<Server> {
        let nsqd = tokio::task::spawn_blocking(move || Nsqd::open(opts))
            .await
            .map_err(|err| Error::Other(format!("open the broker: {err}")))??;
        Self::serve(addr, Arc::new(nsqd)).await
    }

    /// Serves a broker that is already open on `addr`. The broker outlives
    /// the server.
    pub async fn serve(addr: &str, nsqd: Arc<Nsqd>) -> Result<Server> {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(Error::Io)?;
        let local = listener.local_addr().map_err(Error::Io)?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(accept_loop(listener, nsqd.clone(), rx));
        Ok(Server {
            addr: local,
            shutdown: Some(tx),
            handle,
            nsqd,
        })
    }

    /// The address clients connect to, e.g. `127.0.0.1:54321`. Unlike an HTTP
    /// emulator this is a bare `host:port` — the form NSQ daemons advertise and
    /// the runtime's NSQ client expects.
    pub fn endpoint(&self) -> String {
        self.addr.to_string()
    }

    /// The broker served.
    pub fn nsqd(&self) -> &Arc<Nsqd> {
        &self.nsqd
    }

    /// Gracefully shuts the server down (stops accepting; existing connection
    /// tasks are detached and end when their sockets close).
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        let handle = std::mem::replace(&mut self.handle, tokio::spawn(async {}));
        let _ = handle.await;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.handle.abort();
    }
}

/// Accepts connections until the shutdown signal fires, spawning a task per
/// connection.
async fn accept_loop(
    listener: tokio::net::TcpListener,
    nsqd: Arc<Nsqd>,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
) {
    loop {
        tokio::select! {
            res = listener.accept() => {
                match res {
                    Ok((stream, _peer)) => {
                        let nsqd = nsqd.clone();
                        tokio::spawn(async move {
                            if let Err(e) = conn::handle_connection(stream, nsqd).await {
                                tracing::debug!("nsq connection ended: {e}");
                            }
                        });
                    }
                    Err(e) => tracing::warn!("nsq accept error: {e}"),
                }
            }
            _ = &mut shutdown => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Collects every event the broker reports.
    fn recorder() -> (Observer, Arc<Mutex<Vec<Event>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        (
            Arc::new(move |e: Event| seen.lock().unwrap().push(e)),
            events,
        )
    }

    async fn settled<T>(mut f: impl FnMut() -> Option<T>) -> T {
        for _ in 0..200 {
            if let Some(v) = f() {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out");
    }

    #[tokio::test]
    async fn a_publish_from_the_host_is_stored_for_every_channel_and_reported() {
        let (observer, events) = recorder();
        let nsqd = Nsqd::open(Options {
            observer: Some(observer),
            describe: Some(Arc::new(|body: &[u8]| Description {
                key: Some(String::from_utf8_lossy(body).into_owned()),
                preview: Some("p".to_string()),
                ..Default::default()
            })),
            ..Default::default()
        })
        .unwrap();
        nsqd.create_channel("orders", "billing");
        nsqd.create_channel("orders", "email");

        let published = nsqd
            .publish("orders", Bytes::from_static(b"k"))
            .await
            .unwrap();
        assert_eq!(published.id, format_id(1));
        assert_eq!(published.channels, ["billing", "email"]);
        let id = published.id;
        assert!(matches!(
            &events.lock().unwrap()[0],
            Event::Published { topic, key: Some(key), channels, .. }
                if topic == "orders" && key == "k" && channels == &["billing", "email"]
        ));
        let channels = nsqd.channels().await;
        assert_eq!(channels.len(), 2);
        assert!(channels.iter().all(|c| c.waiting == 1));
        // Nobody consumes: each channel says so.
        settled(|| {
            let waiting = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, Event::Waiting { .. }))
                .count();
            (waiting == 2).then_some(())
        })
        .await;
        // It can be found by its publisher's id, and shows what the host said.
        let detail = nsqd.message("k").await.unwrap().unwrap();
        assert_eq!(
            (detail.summary.id, detail.summary.preview.as_deref()),
            (id, Some("p"))
        );
        let page = nsqd.queue("orders", "email", vec![], 0, 10).await.unwrap();
        assert_eq!(page.messages[0].preview.as_deref(), Some("p"));
    }

    /// Describes a body `region:key` as having the attribute `region`.
    fn region_described(observer: Option<Observer>) -> Nsqd {
        Nsqd::open(Options {
            observer,
            describe: Some(Arc::new(|body: &[u8]| {
                let body = String::from_utf8_lossy(body);
                let (region, key) = body.split_once(':').unwrap();
                Description {
                    key: Some(key.to_string()),
                    attributes: BTreeMap::from([("region".to_string(), region.to_string())]),
                    ..Default::default()
                }
            })),
            ..Default::default()
        })
        .unwrap()
    }

    /// A filter taking the messages in `region`, known by its name.
    fn in_region(region: &'static str) -> ChannelFilter {
        ChannelFilter {
            key: region.to_string(),
            takes: Arc::new(move |d: &Description| {
                d.attributes.get("region").map(String::as_str) == Some(region)
            }),
        }
    }

    #[tokio::test]
    async fn a_filtered_channel_is_handed_only_the_messages_its_filter_takes() {
        let (observer, events) = recorder();
        let nsqd = region_described(Some(observer));
        nsqd.create_channel("orders", "all");
        let filter = |f| nsqd.filter_channel("orders", "eu", f);
        assert_eq!(filter(Some(in_region("eu"))).await.unwrap(), 0);

        let eu = nsqd
            .publish("orders", Bytes::from_static(b"eu:1"))
            .await
            .unwrap();
        assert_eq!(eu.channels, ["all", "eu"]);
        let us = nsqd
            .publish("orders", Bytes::from_static(b"us:2"))
            .await
            .unwrap();
        assert_eq!(us.channels, ["all"]);
        let published: Vec<Vec<String>> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Published { channels, .. } => Some(channels.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(published, vec![vec!["all", "eu"], vec!["all"]]);
        let waiting = |channels: &[ChannelSummary], name: &str| {
            channels.iter().find(|c| c.channel == name).unwrap().waiting
        };
        let channels = nsqd.channels().await;
        assert_eq!(
            (waiting(&channels, "all"), waiting(&channels, "eu")),
            (2, 1)
        );
        // The message the filter did not take is kept, with no delivery on
        // the filtered channel.
        let us = nsqd.message("2").await.unwrap().unwrap();
        let channels: Vec<&str> = us
            .summary
            .deliveries
            .iter()
            .map(|d| d.channel.as_str())
            .collect();
        assert_eq!(channels, ["all"]);

        // Without its filter, the channel is handed every message again.
        assert_eq!(filter(None).await.unwrap(), 0);
        nsqd.publish("orders", Bytes::from_static(b"us:3"))
            .await
            .unwrap();
        let channels = nsqd.channels().await;
        assert_eq!(waiting(&channels, "eu"), 2);
    }

    #[tokio::test]
    async fn a_late_exclusion_ends_only_the_attempt_it_was_made_for() {
        let nsqd = region_described(None);
        nsqd.create_channel("orders", "sub");
        nsqd.publish("orders", Bytes::from_static(b"eu:1"))
            .await
            .unwrap();
        let channel = nsqd.channel("orders", "sub").unwrap();
        let (out, mut frames) = tokio::sync::mpsc::unbounded_channel();
        channel.send(ChannelEvent::AddConsumer {
            id: 1,
            out,
            msg_timeout: Duration::from_secs(60),
        });
        channel.send(ChannelEvent::Rdy { id: 1, count: 1 });
        let Some(protocol::Frame::Message(msg)) = frames.recv().await else {
            panic!("expected a message");
        };
        assert_eq!(msg.attempts, 1);
        let in_flight = || async { nsqd.channels().await[0].in_flight };
        // A result for an attempt that has ended since is not this one's.
        channel.send(ChannelEvent::Excluded { seq: 1, n: 0 });
        assert_eq!(in_flight().await, 1);
        // One for this attempt ends it.
        channel.send(ChannelEvent::Excluded { seq: 1, n: 1 });
        assert_eq!(in_flight().await, 0);
    }

    /// The keys of the messages waiting on `channel` of `orders`, sorted.
    async fn waiting_keys(nsqd: &Nsqd, channel: &str) -> Vec<String> {
        let page = nsqd
            .queue("orders", channel, vec![], 0, 1000)
            .await
            .unwrap();
        let mut keys: Vec<String> = page.messages.into_iter().filter_map(|m| m.key).collect();
        keys.sort();
        keys
    }

    #[tokio::test]
    async fn a_changed_filter_discards_what_is_queued_that_it_does_not_take() {
        let nsqd = region_described(None);
        nsqd.create_channel("orders", "sub");
        for body in ["eu:1", "us:2", "eu:3"] {
            nsqd.publish("orders", Bytes::from(body)).await.unwrap();
        }
        let filter = |f| nsqd.filter_channel("orders", "sub", f);
        // A filter set over a queue keeps only what it takes waiting.
        assert_eq!(filter(Some(in_region("eu"))).await.unwrap(), 1);
        assert_eq!(waiting_keys(&nsqd, "sub").await, ["1", "3"]);
        // The same filter again changes nothing.
        assert_eq!(filter(Some(in_region("eu"))).await.unwrap(), 0);
        // One that takes nothing queued discards everything.
        assert_eq!(filter(Some(in_region("us"))).await.unwrap(), 2);
        assert!(waiting_keys(&nsqd, "sub").await.is_empty());
        // Removed, it brings back nothing it excluded.
        assert_eq!(filter(None).await.unwrap(), 0);
        assert!(waiting_keys(&nsqd, "sub").await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_filter_change_and_publishes_happen_one_at_a_time() {
        // Publishes racing a filter change are routed by the filter before
        // it or after it, never by the old one once the queue is brought in
        // line: what waits is what the final filter takes.
        let nsqd = Arc::new(region_described(None));
        nsqd.filter_channel("orders", "sub", Some(in_region("us")))
            .await
            .unwrap();
        let mut tasks = Vec::new();
        for i in 0..200 {
            let publisher = nsqd.clone();
            tasks.push(tokio::spawn(async move {
                let region = if i % 2 == 0 { "eu" } else { "us" };
                let body = Bytes::from(format!("{region}:{i}"));
                publisher.publish("orders", body).await.unwrap();
            }));
            if i == 100 {
                let nsqd = nsqd.clone();
                tasks.push(tokio::spawn(async move {
                    nsqd.filter_channel("orders", "sub", Some(in_region("eu")))
                        .await
                        .unwrap();
                }));
            }
        }
        for task in tasks {
            task.await.unwrap();
        }
        let waiting = waiting_keys(&nsqd, "sub").await;
        assert!(!waiting.is_empty());
        for key in waiting {
            let i: u32 = key.parse().unwrap();
            assert_eq!(i % 2, 0, "{i} is not in eu");
        }
    }

    #[tokio::test]
    async fn a_message_larger_than_the_limit_is_refused_whole() {
        let nsqd = Nsqd::open(Options::default()).unwrap();
        nsqd.create_channel("t", "c");
        let err = nsqd
            .publish("t", Bytes::from(vec![0u8; MAX_MESSAGE_SIZE + 1]))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::TooLarge { .. }), "{err}");
        assert!(
            nsqd.history(HistoryQuery::default())
                .await
                .unwrap()
                .is_empty()
        );
        nsqd.publish("t", Bytes::from(vec![0u8; MAX_MESSAGE_SIZE]))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_paused_topic_keeps_queueing_and_says_nothing_is_waiting() {
        let (observer, events) = recorder();
        let nsqd = Nsqd::open(Options {
            observer: Some(observer),
            ..Default::default()
        })
        .unwrap();
        nsqd.create_channel("t", "c");
        nsqd.pause("t", None).await.unwrap();
        nsqd.publish("t", Bytes::from_static(b"x")).await.unwrap();
        let summary = &nsqd.channels().await[0];
        assert!(summary.topic_paused && summary.is_paused());
        assert_eq!(summary.waiting, 1);
        assert!(
            !events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, Event::Waiting { .. }))
        );

        nsqd.resume("t", None).await.unwrap();
        settled(|| {
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, Event::Waiting { .. }))
                .then_some(())
        })
        .await;
    }

    #[tokio::test]
    async fn queued_messages_can_be_discarded_and_history_purged() {
        let nsqd = Nsqd::open(Options::default()).unwrap();
        nsqd.create_channel("t", "c");
        let a = nsqd
            .publish("t", Bytes::from_static(b"a"))
            .await
            .unwrap()
            .id;
        nsqd.publish("t", Bytes::from_static(b"b")).await.unwrap();

        let one = Selection {
            messages: vec![a.clone()],
            ..Default::default()
        };
        assert_eq!(nsqd.discard("t", Some("c"), &one).await.unwrap(), 1);
        let page = nsqd.queue("t", "c", vec![], 0, 10).await.unwrap();
        assert_eq!(page.total, 1);
        assert_ne!(page.messages[0].id, a);

        let detail = nsqd.message(&a).await.unwrap().unwrap();
        assert_eq!(detail.summary.deliveries[0].state, DeliveryState::Discarded);
        assert_eq!(nsqd.purge(None).await.unwrap(), 1, "only what is done with");
        assert!(nsqd.message(&a).await.unwrap().is_none());

        let missing = Selection {
            messages: vec!["nope".into()],
            ..Default::default()
        };
        assert!(matches!(
            nsqd.discard("t", Some("c"), &missing).await,
            Err(Error::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn a_channel_never_waits_on_the_store() {
        let nsqd = Nsqd::open(Options::default()).unwrap();
        nsqd.create_channel("t", "c");
        nsqd.publish("t", Bytes::from_static(b"x")).await.unwrap();
        let channel = nsqd.channel("t", "c").unwrap();
        let (out, mut frames) = tokio::sync::mpsc::unbounded_channel();
        channel.send(ChannelEvent::AddConsumer {
            id: 1,
            out,
            msg_timeout: Duration::from_secs(60),
        });
        channel.send(ChannelEvent::Rdy { id: 1, count: 1 });
        let msg_id = match frames.recv().await {
            Some(protocol::Frame::Message(m)) => m.id,
            _ => panic!("expected a message"),
        };

        // While something holds the store, as a long collection would, the
        // channel takes the ack and answers at once.
        let store = nsqd.store().clone();
        let held = tokio::task::spawn_blocking(move || store.hold(Duration::from_millis(500)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let started = std::time::Instant::now();
        channel.send(ChannelEvent::Fin { id: 1, msg_id });
        let summary = channel.ask(ChannelEvent::Summary).await.unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(summary.in_flight, 0);

        // And what it reported is in the store once the store is free.
        held.await.unwrap();
        let detail = nsqd.message(&format_id(1)).await.unwrap().unwrap();
        assert_eq!(detail.summary.deliveries[0].state, DeliveryState::Acked);
    }

    #[tokio::test]
    async fn a_broker_opened_again_finds_its_queues_and_pauses() {
        let dir = tempfile::tempdir().unwrap();
        let opts = || Options {
            dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        {
            let nsqd = Nsqd::open(opts()).unwrap();
            nsqd.create_channel("t", "c");
            nsqd.pause("t", Some("c")).await.unwrap();
            nsqd.publish("t", Bytes::from_static(b"x")).await.unwrap();
        }
        let nsqd = Nsqd::open(opts()).unwrap();
        let summary = &nsqd.channels().await[0];
        assert_eq!(
            (summary.topic.as_str(), summary.channel.as_str()),
            ("t", "c")
        );
        assert!(summary.paused);
        assert_eq!(summary.waiting, 1);
    }
}
