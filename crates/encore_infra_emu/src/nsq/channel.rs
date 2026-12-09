//! A channel: one subscription's queue under a topic.
//!
//! Each channel runs as a single actor task, which owns the channel's live
//! state: the messages waiting, retrying, in flight and dead (without their
//! bodies), the connected consumers and their RDY counts, and whether it is
//! paused. Every change is handed to the store's [`Writer`], from which a
//! channel is loaded again when the broker is opened on the same directory.
//! Connections and the broker's host drive the actor by sending
//! [`ChannelEvent`]s; it delivers waiting messages to consumers as their RDY
//! counts and the channel's in-flight budget allow. The actor never waits on
//! the store: a body is read on the blocking pool and sent to the consumer
//! from there, its slot taken before.
//!
//! A consumer failing a message (`REQ`), or not finishing it in time, makes it
//! wait again, retry after a delay, or — once the channel's retry policy is
//! exhausted — a dead letter. A consumer going away interrupts its attempts,
//! which do not count against the policy.
//!
//! The messages published with the same ordering key wait in that key's
//! *line*, in the order they were published. Of a line only its *head* is
//! delivered, and the next message heads the line once the channel is done
//! with the head: acked, dead, discarded or expired. A head that fails, times
//! out or is interrupted stays the head, and is delivered again before
//! anything behind it. Messages without a key, and the heads of different
//! keys, are delivered side by side, as many at a time as the consumers take.
//! This is Pub/Sub's ordered delivery, as GCP has it, which also moves on to a
//! key's next message once one is a dead letter. A deferred message keeps the
//! place in its line it was published to: until it is due, it holds up what
//! was published behind it, as a head retrying after a delay does. A dead
//! letter, once released, joins the back of its line, as one published then
//! would.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::message::{Message, MsgId, now_nanos};
use super::protocol::{E_FIN_FAILED, E_REQ_FAILED, E_TOUCH_FAILED, Frame, MAX_RDY_COUNT};
use super::store::{DeliveryState, Entry, LoadedChannel, Outcome, Store, format_id};
use super::writer::{Write, Writer};
use super::{Change, Event, Observer};

/// Identifies a consumer (one SUB'd connection) within a channel.
pub type ConsumerId = u64;

/// How long a queued message is kept, unless the channel says otherwise:
/// Encore's default message retention.
pub const DEFAULT_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How many body bytes a channel has in flight before it holds further
/// deliveries back. One message is always let through, whatever its size.
const IN_FLIGHT_BYTES: u64 = 256 * 1024 * 1024;

/// How long a message whose body could not be read waits before it is
/// delivered again.
const UNREADABLE_RETRY: Duration = Duration::from_secs(1);

/// How often a channel looks for queued messages past their retention.
const EXPIRY_CHECK: Duration = Duration::from_secs(60);

/// How often, at most, a channel says it has messages and no consumer.
const WAITING_NOTICE_INTERVAL: Duration = Duration::from_secs(1);

/// Identifies a channel within the broker: its topic and channel name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChannelKey {
    pub topic: String,
    pub channel: String,
}

impl ChannelKey {
    pub fn new(topic: impl Into<String>, channel: impl Into<String>) -> Self {
        ChannelKey {
            topic: topic.into(),
            channel: channel.into(),
        }
    }
}

/// How a channel treats what its consumers fail, and how long it keeps what
/// they have not processed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelConfig {
    /// Attempts before a failed message is a dead letter, the first included:
    /// an Encore subscription's `MaxAttempts`. `None` retries it forever.
    pub max_attempts: Option<u32>,
    /// How long a queued message is kept before it expires, from when it was
    /// published.
    pub retention: Duration,
}

impl Default for ChannelConfig {
    /// What a channel that nobody configured does: retry forever, as nsqd
    /// does, and keep messages as long as Encore does by default.
    fn default() -> Self {
        ChannelConfig {
            max_attempts: None,
            retention: DEFAULT_RETENTION,
        }
    }
}

impl ChannelConfig {
    /// Whether a message that has had `attempts` attempts, the last of them
    /// failed, may not be retried.
    fn exhausted(&self, attempts: u16) -> bool {
        self.max_attempts
            .is_some_and(|max| u32::from(attempts) >= max)
    }
}

/// How a channel stands.
#[derive(Debug, Clone)]
pub struct ChannelSummary {
    pub topic: String,
    pub channel: String,
    /// Paused itself.
    pub paused: bool,
    /// Its topic is paused.
    pub topic_paused: bool,
    /// Connections subscribed to it.
    pub consumers: usize,
    pub waiting: u64,
    pub retrying: u64,
    pub in_flight: u64,
    pub dead: u64,
    /// When the oldest message it is not done with was published.
    pub oldest_unix_ns: Option<i64>,
    pub config: ChannelConfig,
}

impl ChannelSummary {
    /// Whether it is delivered nothing: paused itself or by its topic.
    pub fn is_paused(&self) -> bool {
        self.paused || self.topic_paused
    }
}

/// A message on a channel's queue.
#[derive(Debug, Clone)]
pub struct QueuedMessage {
    /// See [`format_id`].
    pub id: String,
    /// The id its publisher gave it, when the host can read one.
    pub key: Option<String>,
    /// The key it is delivered in order by, if it has one.
    pub ordering_key: Option<String>,
    pub state: DeliveryState,
    /// The attempts its consumers have been told of.
    pub attempts: u16,
    pub published_unix_ns: i64,
    pub size: u64,
    /// When a retrying message is due, or by when one in flight must be
    /// finished (Unix ns).
    pub due_unix_ns: Option<i64>,
    /// In flight, and to be discarded when its attempt ends.
    pub discarding: bool,
    /// What the host said of it when it was published.
    pub preview: Option<String>,
}

/// A page of a channel's queue.
#[derive(Debug, Clone, Default)]
pub struct QueuePage {
    /// In flight first, then waiting in delivery order (those behind the
    /// head of their ordering key's line last, each line in its order),
    /// retrying by when each is due, and dead.
    pub messages: Vec<QueuedMessage>,
    /// How many messages match, on every page.
    pub total: u64,
}

/// Which of a channel's queued messages a discard or release applies to.
#[derive(Debug, Clone, Default)]
pub(crate) struct Pick {
    /// These messages only; `None` for all.
    pub seqs: Option<HashSet<u64>>,
    /// In these states only; empty for any.
    pub states: Vec<DeliveryState>,
}

impl Pick {
    pub(crate) fn matches(&self, seq: u64, state: DeliveryState) -> bool {
        self.seqs.as_ref().is_none_or(|seqs| seqs.contains(&seq))
            && (self.states.is_empty() || self.states.contains(&state))
    }
}

/// Whether a channel hands out a message, by its body: the last check of a
/// filtered channel's filter, made as each message is handed out.
pub(crate) type Gate = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

/// An event sent to a channel's actor task.
pub(crate) enum ChannelEvent {
    /// A message stored for this channel: waiting, or held until `due`.
    Arrived {
        entry: Entry,
        due: Option<(Instant, i64)>,
    },
    /// A connection subscribed to this channel.
    AddConsumer {
        id: ConsumerId,
        out: mpsc::UnboundedSender<Frame>,
        msg_timeout: Duration,
    },
    /// A consumer's connection went away; its attempts are interrupted.
    RemoveConsumer { id: ConsumerId },
    /// Update a consumer's RDY (max in-flight) count.
    Rdy { id: ConsumerId, count: i64 },
    /// Acknowledge a message.
    Fin { id: ConsumerId, msg_id: MsgId },
    /// Fail a message, to be retried after a delay.
    Req {
        id: ConsumerId,
        msg_id: MsgId,
        delay: Duration,
    },
    /// Reset a message's in-flight timeout.
    Touch { id: ConsumerId, msg_id: MsgId },
    /// Set how the channel treats failures and old messages.
    Configure(ChannelConfig),
    /// The channel's topic was paused or resumed.
    TopicPaused(bool),
    /// Pause or resume the channel itself.
    Pause(bool),
    /// Report how the channel stands.
    Summary(oneshot::Sender<ChannelSummary>),
    /// Report a page of the queue: messages in `states` (any when empty).
    List {
        states: Vec<DeliveryState>,
        offset: usize,
        limit: usize,
        reply: oneshot::Sender<QueuePage>,
    },
    /// Discard queued messages, replying with how many.
    Discard {
        pick: Pick,
        reply: oneshot::Sender<u64>,
    },
    /// Release dead and retrying messages, replying with how many.
    Release {
        pick: Pick,
        reply: oneshot::Sender<u64>,
    },
    /// A message handed out could not be read from the store: it is gone
    /// (`missing`), or the store failed. `n` is the attempt it was handed out
    /// as: one that has since ended is not this attempt's to end.
    Unreadable { seq: u64, n: u32, missing: bool },
    /// Set the check each message is handed out past; with none, every one
    /// is.
    Gate(Option<Gate>),
    /// A message handed out as attempt `n` did not pass the gate: it is
    /// discarded instead, unless that attempt has ended since.
    Excluded { seq: u64, n: u32 },
}

/// A cloneable handle used to send events to a channel's actor.
#[derive(Clone)]
pub(crate) struct ChannelHandle {
    tx: mpsc::UnboundedSender<ChannelEvent>,
}

impl ChannelHandle {
    /// Sends an event to the channel actor (a no-op if the actor has stopped).
    pub(crate) fn send(&self, ev: ChannelEvent) {
        let _ = self.tx.send(ev);
    }

    /// Sends a request and waits for its reply; `None` if the actor stopped.
    pub(crate) async fn ask<T>(
        &self,
        request: impl FnOnce(oneshot::Sender<T>) -> ChannelEvent,
    ) -> Option<T> {
        let (tx, rx) = oneshot::channel();
        self.send(request(tx));
        rx.await.ok()
    }
}

/// Spawns a channel's actor, returning a handle to it: with what the store
/// had of the channel when the broker was opened, or with nothing for a
/// channel created since. The actor runs until all handles are dropped.
pub(crate) fn spawn(
    key: ChannelKey,
    store: Arc<Store>,
    writer: Writer,
    observer: Option<Observer>,
    topic_paused: bool,
    loaded: Option<LoadedChannel>,
) -> ChannelHandle {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut actor = ChannelActor::new(key, store, writer, tx.downgrade(), observer, topic_paused);
    if let Some(loaded) = loaded {
        actor.restore(loaded);
    }
    tokio::spawn(actor.run(rx));
    ChannelHandle { tx }
}

struct Consumer {
    out: mpsc::UnboundedSender<Frame>,
    /// Maximum number of simultaneously in-flight messages this consumer accepts.
    rdy: i64,
    /// Number of messages currently in flight to this consumer.
    in_flight: i64,
    msg_timeout: Duration,
}

struct InFlight {
    consumer_id: ConsumerId,
    deadline: Instant,
    entry: Entry,
}

struct Retry {
    due: Instant,
    due_ns: i64,
    entry: Entry,
}

/// A place in an ordering key's line, behind its head.
enum Slot {
    /// A message waiting its turn.
    Waiting(Entry),
    /// A deferred message, retrying until it is due, which keeps its place
    /// meanwhile.
    Deferred(u64),
}

struct ChannelActor {
    key: ChannelKey,
    /// Read from, off the actor, for the bodies it hands out.
    store: Arc<Store>,
    writer: Writer,
    /// The actor's own mailbox, for what is done for it off the actor to
    /// report back.
    mailbox: mpsc::WeakUnboundedSender<ChannelEvent>,
    observer: Option<Observer>,
    config: ChannelConfig,
    paused: bool,
    topic_paused: bool,
    /// What can be delivered, in delivery order: messages without an
    /// ordering key, and the heads of the keys' lines.
    waiting: VecDeque<Entry>,
    retrying: Vec<Retry>,
    dead: BTreeMap<u64, Entry>,
    in_flight: HashMap<u64, InFlight>,
    in_flight_bytes: u64,
    /// In flight, to be discarded when their attempts end.
    tombstones: HashSet<u64>,
    /// What a message must pass to be handed out, when the channel has a
    /// filter.
    gate: Option<Gate>,
    /// Each ordering key's head, waiting, retrying or in flight.
    heads: HashMap<Arc<str>, u64>,
    /// Behind each key's head, the rest of its line, in the order they are
    /// to be delivered.
    lines: HashMap<Arc<str>, VecDeque<Slot>>,
    /// The newest message the channel has been handed: what a dead letter
    /// released is queued behind, as the store keeps it.
    newest: u64,
    consumers: HashMap<ConsumerId, Consumer>,
    /// Rotating cursor for fair round-robin delivery across consumers.
    rr: u64,
    next_expiry_check: Instant,
    last_waiting_notice: Option<Instant>,
}

impl ChannelActor {
    fn new(
        key: ChannelKey,
        store: Arc<Store>,
        writer: Writer,
        mailbox: mpsc::WeakUnboundedSender<ChannelEvent>,
        observer: Option<Observer>,
        topic_paused: bool,
    ) -> Self {
        ChannelActor {
            key,
            store,
            writer,
            mailbox,
            observer,
            config: ChannelConfig::default(),
            paused: false,
            topic_paused,
            waiting: VecDeque::new(),
            retrying: Vec::new(),
            dead: BTreeMap::new(),
            in_flight: HashMap::new(),
            in_flight_bytes: 0,
            tombstones: HashSet::new(),
            gate: None,
            heads: HashMap::new(),
            lines: HashMap::new(),
            newest: 0,
            consumers: HashMap::new(),
            rr: 0,
            next_expiry_check: Instant::now(),
            last_waiting_notice: None,
        }
    }

    /// Takes up the channel as the store had it.
    ///
    /// The store keeps no lines, so each key's head is found again: the
    /// message that was being delivered — in flight when the broker went
    /// away, retrying after an attempt, or waiting to be attempted again —
    /// and failing that, the first of the line waiting or deferred. The rest
    /// of the line follows in the order the store has them queued.
    fn restore(&mut self, loaded: LoadedChannel) {
        let now = Instant::now();
        let now_ns = now_nanos();
        self.paused = loaded.paused;
        self.newest = loaded.newest;
        let mut heads: HashMap<Arc<str>, (u8, usize, u64)> = HashMap::new();
        for (place, (state, _, entry)) in loaded.entries.iter().enumerate() {
            let Some(key) = &entry.ordering_key else {
                continue;
            };
            let rank = match state {
                _ if loaded.interrupted.contains(&entry.seq) => 0,
                // A deferred message has never been attempted.
                DeliveryState::Retrying if entry.n > 0 => 1,
                // A released one counts its attempts from zero again.
                DeliveryState::Waiting if entry.attempts > 0 => 2,
                DeliveryState::Waiting | DeliveryState::Retrying => 3,
                _ => continue,
            };
            let candidate = (rank, place, entry.seq);
            heads
                .entry(key.clone())
                .and_modify(|head| *head = (*head).min(candidate))
                .or_insert(candidate);
        }
        self.heads = heads
            .into_iter()
            .map(|(key, (_, _, seq))| (key, seq))
            .collect();
        for (state, due_ns, entry) in loaded.entries {
            match (state, due_ns) {
                (DeliveryState::Retrying, Some(due_ns)) => {
                    let wait = Duration::from_nanos(due_ns.saturating_sub(now_ns).max(0) as u64);
                    self.hold(entry, now + wait, due_ns);
                }
                (DeliveryState::Dead, _) => {
                    self.dead.insert(entry.seq, entry);
                }
                _ => self.enqueue(entry),
            }
        }
    }

    /// Makes a message wait: to be delivered, when it has no ordering key or
    /// heads its key's line, and otherwise at the back of the line.
    fn enqueue(&mut self, entry: Entry) {
        if let Some(key) = &entry.ordering_key {
            match self.heads.get(key) {
                Some(&head) if head != entry.seq => {
                    let line = self.lines.entry(key.clone()).or_default();
                    // A deferred message now due takes the place it kept.
                    let kept = line
                        .iter_mut()
                        .find(|slot| matches!(slot, Slot::Deferred(seq) if *seq == entry.seq));
                    match kept {
                        Some(slot) => *slot = Slot::Waiting(entry),
                        None => line.push_back(Slot::Waiting(entry)),
                    }
                    return;
                }
                Some(_) => {}
                None => {
                    self.heads.insert(key.clone(), entry.seq);
                }
            }
        }
        self.waiting.push_back(entry);
    }

    /// Holds a message until it is due. A head goes on heading its key's
    /// line; a deferred message keeps its place in the line meanwhile, and
    /// heads it if it is the first there.
    fn hold(&mut self, entry: Entry, due: Instant, due_ns: i64) {
        if let Some(key) = &entry.ordering_key {
            match self.heads.get(key) {
                Some(&head) if head != entry.seq => self
                    .lines
                    .entry(key.clone())
                    .or_default()
                    .push_back(Slot::Deferred(entry.seq)),
                Some(_) => {}
                None => {
                    self.heads.insert(key.clone(), entry.seq);
                }
            }
        }
        self.retrying.push(Retry { due, due_ns, entry });
    }

    /// The channel is done with `entry`: if it headed its key's line, the
    /// next in the line heads it, and waits to be delivered.
    fn advance(&mut self, entry: &Entry) {
        let Some(key) = &entry.ordering_key else {
            return;
        };
        if self.heads.get(key) != Some(&entry.seq) {
            return;
        }
        let next = self.lines.get_mut(key).and_then(VecDeque::pop_front);
        if self.lines.get(key).is_some_and(VecDeque::is_empty) {
            self.lines.remove(key);
        }
        match next {
            Some(Slot::Waiting(next)) => {
                self.heads.insert(key.clone(), next.seq);
                self.waiting.push_back(next);
            }
            // It heads the line, and is delivered once due.
            Some(Slot::Deferred(seq)) => {
                self.heads.insert(key.clone(), seq);
            }
            None => {
                self.heads.remove(key);
            }
        }
    }

    /// The messages waiting behind the heads of their keys' lines.
    fn behind(&self) -> impl Iterator<Item = &Entry> {
        self.lines.values().flat_map(waiting_in)
    }

    /// The messages waiting behind the heads of their keys' lines, each line
    /// in the order it is delivered in: a released dead letter behind those
    /// it was queued behind, though it was published before them. The lines
    /// are taken together oldest first, by the next of each.
    fn behind_in_order(&self) -> Vec<&Entry> {
        let mut lines: Vec<_> = self
            .lines
            .values()
            .map(|line| waiting_in(line).peekable())
            .collect();
        let mut next: BinaryHeap<Reverse<(u64, usize)>> = lines
            .iter_mut()
            .enumerate()
            .filter_map(|(i, line)| line.peek().map(|e| Reverse((e.seq, i))))
            .collect();
        let mut out = Vec::new();
        while let Some(Reverse((_, i))) = next.pop() {
            out.extend(lines[i].next());
            if let Some(e) = lines[i].peek() {
                next.push(Reverse((e.seq, i)));
            }
        }
        out
    }

    /// How many messages are waiting, in their lines or not.
    fn waiting_len(&self) -> usize {
        self.waiting.len() + self.behind().count()
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<ChannelEvent>) {
        loop {
            let next = self.next_deadline();
            tokio::select! {
                biased;
                ev = rx.recv() => {
                    match ev {
                        Some(ev) => self.handle(ev),
                        None => break,
                    }
                }
                _ = sleep_until_opt(next) => {}
            }
            self.process(Instant::now());
        }
    }

    fn emit(&self, event: Event) {
        if let Some(observer) = &self.observer {
            observer(event);
        }
    }

    fn change(&self, change: Change) {
        self.emit(Event::Changed {
            topic: self.key.topic.clone(),
            channel: Some(self.key.channel.clone()),
            change,
        });
    }

    fn handle(&mut self, ev: ChannelEvent) {
        match ev {
            ChannelEvent::Arrived { entry, due } => {
                self.newest = self.newest.max(entry.seq);
                match due {
                    Some((due, due_ns)) => self.hold(entry, due, due_ns),
                    None => self.enqueue(entry),
                }
            }
            ChannelEvent::AddConsumer {
                id,
                out,
                msg_timeout,
            } => {
                self.consumers.insert(
                    id,
                    Consumer {
                        out,
                        rdy: 0,
                        in_flight: 0,
                        msg_timeout,
                    },
                );
            }
            ChannelEvent::RemoveConsumer { id } => {
                self.consumers.remove(&id);
                let owned: Vec<u64> = self
                    .in_flight
                    .iter()
                    .filter(|(_, inf)| inf.consumer_id == id)
                    .map(|(seq, _)| *seq)
                    .collect();
                for seq in owned {
                    if let Some(inf) = self.in_flight.remove(&seq) {
                        self.in_flight_bytes -= u64::from(inf.entry.size);
                        self.settle(inf.entry, Outcome::Interrupted, Duration::ZERO);
                    }
                }
            }
            ChannelEvent::Rdy { id, count } => {
                if let Some(c) = self.consumers.get_mut(&id) {
                    c.rdy = count.clamp(0, MAX_RDY_COUNT);
                }
            }
            ChannelEvent::Fin { id, msg_id } => match self.take_in_flight(id, msg_id) {
                Some(entry) => self.settle(entry, Outcome::Acked, Duration::ZERO),
                None => self.send_error(id, E_FIN_FAILED),
            },
            ChannelEvent::Req { id, msg_id, delay } => match self.take_in_flight(id, msg_id) {
                Some(entry) => self.settle(entry, Outcome::Failed, delay),
                None => self.send_error(id, E_REQ_FAILED),
            },
            ChannelEvent::Touch { id, msg_id } => {
                let timeout = self.consumers.get(&id).map(|c| c.msg_timeout);
                let inf = msg_id.seq().and_then(|seq| self.in_flight.get_mut(&seq));
                match (inf, timeout) {
                    (Some(inf), Some(timeout)) if inf.consumer_id == id => {
                        inf.deadline = Instant::now() + timeout;
                    }
                    _ => self.send_error(id, E_TOUCH_FAILED),
                }
            }
            ChannelEvent::Configure(config) => self.config = config,
            ChannelEvent::TopicPaused(paused) => self.topic_paused = paused,
            ChannelEvent::Pause(paused) => {
                if self.paused != paused {
                    self.paused = paused;
                    self.writer.send(Write::Paused {
                        topic: self.key.topic.clone(),
                        channel: Some(self.key.channel.clone()),
                        paused,
                    });
                    self.change(if paused {
                        Change::Paused
                    } else {
                        Change::Resumed
                    });
                }
            }
            ChannelEvent::Summary(reply) => {
                let _ = reply.send(self.summary());
            }
            ChannelEvent::List {
                states,
                offset,
                limit,
                reply,
            } => {
                let _ = reply.send(self.list(&states, offset, limit));
            }
            ChannelEvent::Discard { pick, reply } => {
                let _ = reply.send(self.discard(&pick));
            }
            ChannelEvent::Release { pick, reply } => {
                let _ = reply.send(self.release(&pick));
            }
            ChannelEvent::Unreadable { seq, n, missing } => {
                let Some(inf) = self.take_attempt(seq, n) else {
                    return;
                };
                if let Some(c) = self.consumers.get_mut(&inf.consumer_id) {
                    c.in_flight -= 1;
                }
                self.in_flight_bytes -= u64::from(inf.entry.size);
                if missing {
                    // Nothing to deliver, and nothing to come back to.
                    tracing::warn!("nsq: message {} has no body; dropping it", format_id(seq));
                    self.tombstones.insert(seq);
                }
                // A store that failed is given a moment before it is asked
                // again.
                self.settle(inf.entry, Outcome::Interrupted, UNREADABLE_RETRY);
            }
            ChannelEvent::Gate(gate) => self.gate = gate,
            ChannelEvent::Excluded { seq, n } => {
                let Some(inf) = self.take_attempt(seq, n) else {
                    return;
                };
                if let Some(c) = self.consumers.get_mut(&inf.consumer_id) {
                    c.in_flight -= 1;
                }
                self.in_flight_bytes -= u64::from(inf.entry.size);
                // Never sent: its attempt is not counted, and it is gone.
                self.tombstones.insert(seq);
                self.settle(inf.entry, Outcome::Interrupted, Duration::ZERO);
                self.change(Change::Discarded(1));
            }
        }
    }

    /// Takes message `seq` out of flight if it is still in flight as
    /// attempt `n`: a result from the blocking pool may come after the
    /// attempt timed out or its consumer left, and the message was handed out
    /// again.
    fn take_attempt(&mut self, seq: u64, n: u32) -> Option<InFlight> {
        if self.in_flight.get(&seq)?.entry.n != n {
            return None;
        }
        self.in_flight.remove(&seq)
    }

    fn is_paused(&self) -> bool {
        self.paused || self.topic_paused
    }

    /// Makes due retries wait, times out overdue attempts, expires what is
    /// past its retention, then delivers as much as RDY and the in-flight
    /// budget allow.
    fn process(&mut self, now: Instant) {
        let now_ns = now_nanos();
        if self.retrying.iter().any(|r| r.due <= now) {
            let (due, later): (Vec<Retry>, Vec<Retry>) = std::mem::take(&mut self.retrying)
                .into_iter()
                .partition(|r| r.due <= now);
            self.retrying = later;
            let mut due: Vec<Entry> = due.into_iter().map(|r| r.entry).collect();
            due.sort_by_key(|e| e.seq);
            let seqs: Vec<u64> = due.iter().map(|e| e.seq).collect();
            self.write_states(&seqs, DeliveryState::Waiting, false, now_ns);
            // A head goes on being delivered; a deferred message waits in
            // the place it kept in its line.
            for entry in due {
                self.enqueue(entry);
            }
        }

        let expired: Vec<u64> = self
            .in_flight
            .iter()
            .filter(|(_, inf)| inf.deadline <= now)
            .map(|(seq, _)| *seq)
            .collect();
        for seq in expired {
            if let Some(inf) = self.in_flight.remove(&seq) {
                if let Some(c) = self.consumers.get_mut(&inf.consumer_id) {
                    c.in_flight -= 1;
                }
                self.in_flight_bytes -= u64::from(inf.entry.size);
                self.settle(inf.entry, Outcome::TimedOut, Duration::ZERO);
            }
        }

        if now >= self.next_expiry_check {
            self.next_expiry_check = now + EXPIRY_CHECK;
            self.expire(now_ns);
        }

        self.deliver(now);
        self.notice_waiting(now);
    }

    /// Tells the host the channel has messages to deliver and nobody to
    /// deliver them to: how a subscriber that isn't running gets started.
    fn notice_waiting(&mut self, now: Instant) {
        // Of a line only the head can be delivered, and so only it waits for
        // a consumer.
        if self.is_paused() || !self.consumers.is_empty() || self.waiting.is_empty() {
            return;
        }
        if self
            .last_waiting_notice
            .is_some_and(|at| now.duration_since(at) < WAITING_NOTICE_INTERVAL)
        {
            return;
        }
        self.last_waiting_notice = Some(now);
        self.emit(Event::Waiting {
            topic: self.key.topic.clone(),
            channel: self.key.channel.clone(),
        });
    }

    /// Hands waiting messages to consumers that have spare RDY capacity,
    /// rotating the starting consumer each pass for fair load-balancing.
    fn deliver(&mut self, now: Instant) {
        if self.is_paused() {
            return;
        }
        loop {
            let mut ids: Vec<ConsumerId> = self
                .consumers
                .iter()
                .filter(|(_, c)| c.in_flight < c.rdy)
                .map(|(id, _)| *id)
                .collect();
            if ids.is_empty() {
                return;
            }
            ids.sort_unstable();
            let start = (self.rr as usize) % ids.len();
            ids.rotate_left(start);
            self.rr = self.rr.wrapping_add(1);

            for id in ids {
                let Some(next) = self.waiting.front() else {
                    return;
                };
                let size = u64::from(next.size);
                if !self.in_flight.is_empty() && self.in_flight_bytes + size > IN_FLIGHT_BYTES {
                    return;
                }
                let entry = self.waiting.pop_front().expect("front was there");
                self.deliver_one(id, entry, now);
            }
        }
    }

    /// Hands `entry` to consumer `id`: its slot is taken now, and the body is
    /// read and sent to it from the blocking pool, so that the actor never
    /// waits on the store. A body that cannot be read comes back as
    /// [`ChannelEvent::Unreadable`].
    fn deliver_one(&mut self, id: ConsumerId, mut entry: Entry, now: Instant) {
        let Some(c) = self.consumers.get_mut(&id) else {
            self.waiting.push_front(entry);
            return;
        };
        // Attempts counts deliveries: 1 on first send, incrementing on each
        // redelivery, which is what the runtime uses to enforce retry limits.
        entry.attempts = entry.attempts.saturating_add(1);
        entry.n += 1;
        c.in_flight += 1;
        let deadline = now + c.msg_timeout;
        let out = c.out.clone();
        self.in_flight_bytes += u64::from(entry.size);
        self.writer.send(Write::AttemptStarted {
            key: self.key.clone(),
            entry: entry.clone(),
            at_ns: now_nanos(),
        });
        self.emit(Event::AttemptStarted {
            topic: self.key.topic.clone(),
            channel: self.key.channel.clone(),
            id: format_id(entry.seq),
            key: entry.key.as_deref().map(str::to_string),
            attempt: entry.attempts,
        });

        let (seq, n, timestamp, attempts) =
            (entry.seq, entry.n, entry.published_ns, entry.attempts);
        let store = self.store.clone();
        let mailbox = self.mailbox.clone();
        let gate = self.gate.clone();
        tokio::task::spawn_blocking(move || {
            let unreadable = match store.body(seq) {
                // However it came to be handed out (queued before its filter
                // changed, or failed or released since), a message the
                // channel's filter does not take is not sent.
                Ok(Some(body)) if gate.as_ref().is_some_and(|gate| !gate(&body)) => {
                    if let Some(mailbox) = mailbox.upgrade() {
                        let _ = mailbox.send(ChannelEvent::Excluded { seq, n });
                    }
                    return;
                }
                Ok(Some(body)) => {
                    // A consumer that has gone is told to the actor as it
                    // leaves, and its attempts are interrupted then.
                    let _ = out.send(Frame::Message(Message {
                        id: MsgId::from_counter(seq),
                        body,
                        timestamp,
                        attempts,
                    }));
                    return;
                }
                Ok(None) => true,
                Err(err) => {
                    tracing::warn!("nsq: could not read message {}: {err}", format_id(seq));
                    false
                }
            };
            if let Some(mailbox) = mailbox.upgrade() {
                let _ = mailbox.send(ChannelEvent::Unreadable {
                    seq,
                    n,
                    missing: unreadable,
                });
            }
        });
        self.in_flight.insert(
            seq,
            InFlight {
                consumer_id: id,
                deadline,
                entry,
            },
        );
    }

    /// Ends an attempt with `outcome` and puts the message where that leaves
    /// it: done, waiting, retrying after `delay`, dead, or discarded.
    fn settle(&mut self, mut entry: Entry, outcome: Outcome, delay: Duration) {
        let now_ns = now_nanos();
        // The attempt as its consumer was told it, whatever it now counts as.
        let attempt = entry.attempts;
        if outcome == Outcome::Interrupted {
            // Not the consumer's doing: it is not counted.
            entry.attempts = entry.attempts.saturating_sub(1);
        }
        let (next, due) = if self.tombstones.remove(&entry.seq) {
            (DeliveryState::Discarded, None)
        } else {
            match outcome {
                Outcome::Acked => (DeliveryState::Acked, None),
                Outcome::Interrupted if delay.is_zero() => (DeliveryState::Waiting, None),
                Outcome::Interrupted => (
                    DeliveryState::Retrying,
                    Some((Instant::now() + delay, now_ns + delay.as_nanos() as i64)),
                ),
                Outcome::Failed | Outcome::TimedOut if self.config.exhausted(entry.attempts) => {
                    (DeliveryState::Dead, None)
                }
                Outcome::Failed | Outcome::TimedOut if delay.is_zero() => {
                    (DeliveryState::Waiting, None)
                }
                Outcome::Failed | Outcome::TimedOut => (
                    DeliveryState::Retrying,
                    Some((Instant::now() + delay, now_ns + delay.as_nanos() as i64)),
                ),
            }
        };
        self.writer.send(Write::AttemptEnded {
            key: self.key.clone(),
            entry: entry.clone(),
            outcome,
            next,
            due_ns: due.map(|(_, ns)| ns),
            at_ns: now_ns,
        });
        self.emit(Event::AttemptEnded {
            topic: self.key.topic.clone(),
            channel: self.key.channel.clone(),
            id: format_id(entry.seq),
            key: entry.key.as_deref().map(str::to_string),
            attempt,
            outcome,
            next,
            due_unix_ns: due.map(|(_, ns)| ns),
        });
        // One that waits or retries goes on heading its line; one done with
        // lets the next in its line through.
        match (next, due) {
            (DeliveryState::Waiting, _) => self.enqueue(entry),
            (DeliveryState::Retrying, Some((due, due_ns))) => {
                self.retrying.push(Retry { due, due_ns, entry })
            }
            (DeliveryState::Dead, _) => {
                self.advance(&entry);
                self.dead.insert(entry.seq, entry);
            }
            _ => self.advance(&entry),
        }
    }

    /// Removes a message from the in-flight set if it belongs to `id`,
    /// returning it and freeing the consumer's slot.
    fn take_in_flight(&mut self, id: ConsumerId, msg_id: MsgId) -> Option<Entry> {
        let seq = msg_id.seq()?;
        match self.in_flight.get(&seq) {
            Some(inf) if inf.consumer_id == id => {
                let inf = self.in_flight.remove(&seq).expect("just found");
                if let Some(c) = self.consumers.get_mut(&id) {
                    c.in_flight -= 1;
                }
                self.in_flight_bytes -= u64::from(inf.entry.size);
                Some(inf.entry)
            }
            _ => None,
        }
    }

    /// Drops every queued message (in flight aside) published longer ago
    /// than the channel's retention.
    fn expire(&mut self, now_ns: i64) {
        let cutoff = now_ns.saturating_sub(self.config.retention.as_nanos() as i64);
        let gone = self.remove(|e, _| e.published_ns < cutoff);
        if !gone.is_empty() {
            self.write_states(&gone, DeliveryState::Expired, false, now_ns);
            self.change(Change::Expired(gone.len() as u64));
        }
    }

    /// Removes every queued message (in flight aside) that `gone` says of,
    /// given its state, returning their numbers. A key whose head goes
    /// moves on to the next in its line that stays.
    fn remove(&mut self, gone: impl Fn(&Entry, DeliveryState) -> bool) -> Vec<u64> {
        let mut removed: Vec<Entry> = Vec::new();
        let mut take = |e: &Entry, state| {
            let go = gone(e, state);
            if go {
                removed.push(e.clone());
            }
            !go
        };
        for line in self.lines.values_mut() {
            line.retain(|slot| match slot {
                Slot::Waiting(e) => take(e, DeliveryState::Waiting),
                Slot::Deferred(_) => true,
            });
        }
        self.waiting.retain(|e| take(e, DeliveryState::Waiting));
        self.retrying
            .retain(|r| take(&r.entry, DeliveryState::Retrying));
        self.dead.retain(|_, e| take(e, DeliveryState::Dead));
        // A deferred message removed gives up the place it kept.
        let gone: HashSet<u64> = removed.iter().map(|e| e.seq).collect();
        for line in self.lines.values_mut() {
            line.retain(|slot| !matches!(slot, Slot::Deferred(seq) if gone.contains(seq)));
        }
        self.lines.retain(|_, line| !line.is_empty());
        for entry in &removed {
            self.advance(entry);
        }
        removed.into_iter().map(|e| e.seq).collect()
    }

    fn discard(&mut self, pick: &Pick) -> u64 {
        let gone = self.remove(|e, state| pick.matches(e.seq, state));
        let doomed: Vec<u64> = self
            .in_flight
            .keys()
            .copied()
            .filter(|seq| pick.matches(*seq, DeliveryState::InFlight))
            .collect();
        let count = (gone.len() + doomed.len()) as u64;
        self.tombstones.extend(doomed);
        self.write_states(&gone, DeliveryState::Discarded, false, now_nanos());
        if count > 0 {
            self.change(Change::Discarded(count));
        }
        count
    }

    fn release(&mut self, pick: &Pick) -> u64 {
        let mut released: Vec<Entry> = Vec::new();
        let dead = std::mem::take(&mut self.dead);
        for (seq, entry) in dead {
            if pick.matches(seq, DeliveryState::Dead) {
                released.push(entry);
            } else {
                self.dead.insert(seq, entry);
            }
        }
        let dead_seqs: Vec<u64> = released.iter().map(|e| e.seq).collect();
        let mut retried_seqs: Vec<u64> = Vec::new();
        let retrying = std::mem::take(&mut self.retrying);
        for retry in retrying {
            if pick.matches(retry.entry.seq, DeliveryState::Retrying) {
                retried_seqs.push(retry.entry.seq);
                released.push(retry.entry);
            } else {
                self.retrying.push(retry);
            }
        }
        released.sort_by_key(|e| e.seq);
        let now_ns = now_nanos();
        self.write_states(&retried_seqs, DeliveryState::Waiting, true, now_ns);
        // The store keeps where a dead letter rejoins its line, so that a
        // broker opened again finds it there.
        if !dead_seqs.is_empty() {
            self.writer.send(Write::States {
                key: self.key.clone(),
                seqs: dead_seqs,
                state: DeliveryState::Waiting,
                reset_attempts: true,
                requeued_after: Some(self.newest),
                at_ns: now_ns,
            });
        }
        // A head retrying goes on heading its line, and a deferred message
        // waits in the place it kept; a dead letter, which its line moved on
        // from, joins the back of it.
        let count = released.len() as u64;
        for mut entry in released {
            entry.attempts = 0;
            self.enqueue(entry);
        }
        if count > 0 {
            self.change(Change::Released(count));
        }
        count
    }

    fn write_states(&self, seqs: &[u64], state: DeliveryState, reset_attempts: bool, now_ns: i64) {
        if seqs.is_empty() {
            return;
        }
        self.writer.send(Write::States {
            key: self.key.clone(),
            seqs: seqs.to_vec(),
            state,
            reset_attempts,
            requeued_after: None,
            at_ns: now_ns,
        });
    }

    fn summary(&self) -> ChannelSummary {
        let oldest = self
            .waiting
            .iter()
            .chain(self.retrying.iter().map(|r| &r.entry))
            .chain(self.dead.values())
            .chain(self.in_flight.values().map(|inf| &inf.entry))
            .chain(self.behind())
            .map(|e| e.published_ns)
            .min();
        ChannelSummary {
            topic: self.key.topic.clone(),
            channel: self.key.channel.clone(),
            paused: self.paused,
            topic_paused: self.topic_paused,
            consumers: self.consumers.len(),
            waiting: self.waiting_len() as u64,
            retrying: self.retrying.len() as u64,
            in_flight: self.in_flight.len() as u64,
            dead: self.dead.len() as u64,
            oldest_unix_ns: oldest,
            config: self.config,
        }
    }

    fn list(&self, states: &[DeliveryState], offset: usize, limit: usize) -> QueuePage {
        let wanted = |state: DeliveryState| states.is_empty() || states.contains(&state);
        let now = Instant::now();
        let now_ns = now_nanos();
        let queued = |e: &Entry, state, due_unix_ns, discarding| QueuedMessage {
            id: format_id(e.seq),
            key: e.key.as_deref().map(str::to_string),
            ordering_key: e.ordering_key.as_deref().map(str::to_string),
            state,
            attempts: e.attempts,
            published_unix_ns: e.published_ns,
            size: u64::from(e.size),
            due_unix_ns,
            discarding,
            preview: None,
        };
        let mut all: Vec<QueuedMessage> = Vec::new();
        if wanted(DeliveryState::InFlight) {
            let mut in_flight: Vec<&InFlight> = self.in_flight.values().collect();
            in_flight.sort_by_key(|inf| inf.entry.seq);
            all.extend(in_flight.into_iter().map(|inf| {
                let left = inf.deadline.saturating_duration_since(now).as_nanos() as i64;
                queued(
                    &inf.entry,
                    DeliveryState::InFlight,
                    Some(now_ns + left),
                    self.tombstones.contains(&inf.entry.seq),
                )
            }));
        }
        if wanted(DeliveryState::Waiting) {
            // What can be delivered, and then what waits behind a head.
            all.extend(
                self.waiting
                    .iter()
                    .chain(self.behind_in_order())
                    .map(|e| queued(e, DeliveryState::Waiting, None, false)),
            );
        }
        if wanted(DeliveryState::Retrying) {
            let mut retrying: Vec<&Retry> = self.retrying.iter().collect();
            retrying.sort_by_key(|r| (r.due, r.entry.seq));
            all.extend(
                retrying
                    .into_iter()
                    .map(|r| queued(&r.entry, DeliveryState::Retrying, Some(r.due_ns), false)),
            );
        }
        if wanted(DeliveryState::Dead) {
            all.extend(
                self.dead
                    .values()
                    .map(|e| queued(e, DeliveryState::Dead, None, false)),
            );
        }
        let total = all.len() as u64;
        QueuePage {
            messages: all.into_iter().skip(offset).take(limit).collect(),
            total,
        }
    }

    fn send_error(&self, id: ConsumerId, code: &str) {
        if let Some(c) = self.consumers.get(&id) {
            let _ = c.out.send(Frame::error(code));
        }
    }

    /// The earliest pending deadline (a retry falling due, an attempt timing
    /// out, the next expiry check), if any.
    fn next_deadline(&self) -> Option<Instant> {
        let retry = self.retrying.iter().map(|r| r.due).min();
        let in_flight = self.in_flight.values().map(|inf| inf.deadline).min();
        [retry, in_flight, Some(self.next_expiry_check)]
            .into_iter()
            .flatten()
            .min()
    }
}

/// The messages waiting in a line, in its order; a deferred message keeping
/// its place is not one of them.
fn waiting_in(line: &VecDeque<Slot>) -> impl Iterator<Item = &Entry> {
    line.iter().filter_map(|slot| match slot {
        Slot::Waiting(entry) => Some(entry),
        Slot::Deferred(_) => None,
    })
}

/// Sleeps until `deadline`, or forever if there is none.
async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending::<()>().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_retry_policy_says_when_a_failure_is_final() {
        let attempts = |max_attempts| ChannelConfig {
            max_attempts,
            ..Default::default()
        };
        assert!(!attempts(Some(3)).exhausted(2));
        assert!(attempts(Some(3)).exhausted(3));
        // One: the first failure is final.
        assert!(attempts(Some(1)).exhausted(1));
        // Forever.
        assert!(!attempts(None).exhausted(u16::MAX));
    }
}
