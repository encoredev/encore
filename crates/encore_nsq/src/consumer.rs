//! A consumer: receives a topic's messages for a channel from every nsqd
//! that has them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::conn::Connection;
use crate::lookup::{LOOKUP_INTERVAL, Lookup};
use crate::protocol::{Command, Frame, MsgId};
use crate::{Backoff, InvalidName, Source, Task};

/// How often the messages in flight move on to other nsqds, when there are
/// more nsqds than may have one: so that each gets its turn.
const REDISTRIBUTE_INTERVAL: Duration = Duration::from_secs(5);

/// What to consume, and from where.
#[derive(Debug, Clone)]
pub struct ConsumerConfig {
    pub topic: String,
    pub channel: String,
    /// How many messages may be in flight at once, across every nsqd. With
    /// more nsqds than that, each gets its turn; each nsqd is told its share
    /// as it changes, so slightly more may arrive meanwhile.
    pub max_in_flight: u32,
    /// The nsqds, given or found through nsqlookupd, which is asked again
    /// every [`LOOKUP_INTERVAL`] for those that have the topic.
    pub sources: Vec<Source>,
}

/// A message received, to be finished, requeued or left to time out. The
/// answer goes to the nsqd it came from, on the connection it came on; once
/// that connection has ended, the nsqd delivers it again anyway.
#[derive(Debug)]
pub struct Message {
    pub id: MsgId,
    pub body: Bytes,
    /// When it was published, in nanoseconds since the Unix epoch.
    pub timestamp: i64,
    /// Its delivery attempt: 1 on the first delivery.
    pub attempts: u16,
    conn: mpsc::UnboundedSender<Command>,
}

impl Message {
    /// Handled: the nsqd forgets it.
    pub fn finish(self) {
        _ = self.conn.send(Command::Fin(self.id));
    }

    /// Not handled: the nsqd delivers it again after `delay`.
    pub fn requeue(self, delay: Duration) {
        _ = self.conn.send(Command::Req {
            id: self.id,
            delay_ms: delay.as_millis().try_into().unwrap_or(u64::MAX),
        });
    }

    /// Still being handled: its timeout starts over.
    pub fn touch(&self) {
        _ = self.conn.send(Command::Touch(self.id));
    }
}

/// Receives a topic's messages for a channel from every nsqd that has them.
/// It connects in the background, and again whenever a connection ends, for
/// as long as it is kept.
pub struct Consumer {
    messages: mpsc::UnboundedReceiver<Message>,
    closing: watch::Sender<bool>,
    task: Task,
}

impl std::fmt::Debug for Consumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Consumer").finish_non_exhaustive()
    }
}

impl Consumer {
    /// A consumer of `config`'s topic and channel, which must be names NSQ
    /// takes.
    pub fn new(config: ConsumerConfig) -> Result<Consumer, InvalidName> {
        InvalidName::check(&config.topic)?;
        InvalidName::check(&config.channel)?;
        let (tx, messages) = mpsc::unbounded_channel();
        let (closing, closed) = watch::channel(false);
        let shared = Arc::new(Shared {
            topic: config.topic,
            channel: config.channel,
            max_in_flight: config.max_in_flight.max(1),
            messages: tx,
            closed,
            slots: Mutex::new(Slots::default()),
        });
        let task = Task::spawn(run(shared, config.sources));
        Ok(Consumer {
            messages,
            closing,
            task,
        })
    }

    /// The next message, from whichever nsqd. `None` once it is closed.
    pub async fn next(&mut self) -> Option<Message> {
        self.messages.recv().await
    }

    /// Stops receiving: sends the answers to the messages received that are
    /// not yet sent, and closes the connections. A message not answered by
    /// now is delivered again, once its timeout runs out.
    pub async fn close(mut self) {
        self.closing.send_replace(true);
        self.messages.close();
        _ = (&mut self.task.0).await;
    }
}

/// What every connection of a consumer shares.
struct Shared {
    topic: String,
    channel: String,
    max_in_flight: u32,
    messages: mpsc::UnboundedSender<Message>,
    /// Becomes true once the consumer is closing.
    closed: watch::Receiver<bool>,
    slots: Mutex<Slots>,
}

/// The connections subscribed, each with its share of the messages in
/// flight.
#[derive(Default)]
struct Slots {
    next_id: u64,
    connected: BTreeMap<u64, Slot>,
    /// Which connection gets the first of the shares left over, after each
    /// has its equal share. Moves on every [`REDISTRIBUTE_INTERVAL`].
    offset: usize,
}

struct Slot {
    rdy: watch::Sender<u32>,
    max_rdy_count: u32,
}

impl Shared {
    /// A connection subscribed, which the broker lets have `max_rdy_count`
    /// in flight: its share of the messages in flight, as it changes.
    fn join(&self, max_rdy_count: u32) -> (u64, watch::Receiver<u32>) {
        let (rdy, share) = watch::channel(0);
        let mut slots = self.slots.lock().unwrap();
        let id = slots.next_id;
        slots.next_id += 1;
        slots.connected.insert(id, Slot { rdy, max_rdy_count });
        self.distribute(&mut slots);
        (id, share)
    }

    fn leave(&self, id: u64) {
        let mut slots = self.slots.lock().unwrap();
        slots.connected.remove(&id);
        self.distribute(&mut slots);
    }

    /// Moves the shares left over on to the next connections, when there
    /// are any.
    fn redistribute(&self) {
        let mut slots = self.slots.lock().unwrap();
        if slots.connected.len() > self.max_in_flight as usize {
            slots.offset = slots.offset.wrapping_add(1);
            self.distribute(&mut slots);
        }
    }

    /// Shares the messages in flight equally among the connections, those
    /// left over going one each to the connections from the offset on.
    fn distribute(&self, slots: &mut Slots) {
        let n = slots.connected.len();
        if n == 0 {
            return;
        }
        let max = self.max_in_flight as usize;
        let (each, left) = (max / n, max % n);
        let offset = slots.offset % n;
        for (i, slot) in slots.connected.values().enumerate() {
            let extra = usize::from((i + n - offset) % n < left);
            let share = u32::try_from(each + extra).unwrap_or(u32::MAX);
            slot.rdy.send_if_modified(|rdy| {
                let share = share.min(slot.max_rdy_count);
                let changed = *rdy != share;
                *rdy = share;
                changed
            });
        }
    }
}

/// Consumes from every nsqd given, and from those nsqlookupd knows of that
/// have the topic, until the consumer is closed or dropped.
async fn run(shared: Arc<Shared>, sources: Vec<Source>) {
    let mut given = Vec::new();
    let mut lookupds = Vec::new();
    for source in sources {
        match source {
            Source::Nsqd(addr) => given.push(addr),
            Source::Lookupd(url) => lookupds.push(url),
        }
    }

    let mut tasks: Vec<Task> = given
        .iter()
        .map(|addr| Task::spawn(consume(shared.clone(), addr.clone(), None)))
        .collect();

    // The nsqds nsqlookupd last listed, and the connection to each.
    let (listed_tx, listed) = watch::channel(Arc::new(HashSet::<String>::new()));
    let mut found: HashMap<String, Task> = HashMap::new();
    let lookup = Lookup::new();
    let mut next_lookup = Instant::now();

    let mut redistribute = tokio::time::interval(REDISTRIBUTE_INTERVAL);
    redistribute.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut closed = shared.closed.clone();
    loop {
        tokio::select! {
            _ = closing(&mut closed) => break,
            _ = redistribute.tick() => shared.redistribute(),
            _ = tokio::time::sleep_until(next_lookup), if !lookupds.is_empty() => {
                next_lookup = Instant::now() + LOOKUP_INTERVAL;
                let Some(listing) = lookup.listing(&lookupds, Some(&shared.topic)).await else {
                    continue;
                };
                // One connection to each nsqd: one given is not found again.
                let mut nsqds: HashSet<String> = listing
                    .nsqds
                    .into_iter()
                    .filter(|addr| !given.contains(addr))
                    .collect();
                // An nsqlookupd did not answer: those listed before stay.
                if !listing.complete {
                    nsqds.extend(listed_tx.borrow().iter().cloned());
                }
                listed_tx.send_replace(Arc::new(nsqds.clone()));
                found.retain(|_, task| !task.0.is_finished());
                for addr in nsqds {
                    found.entry(addr.clone()).or_insert_with(|| {
                        Task::spawn(consume(shared.clone(), addr, Some(listed.clone())))
                    });
                }
            }
        }
    }

    // Closing: each connection sends what it has left, and ends.
    tasks.extend(found.into_values());
    for task in &mut tasks {
        _ = (&mut task.0).await;
    }
}

/// Consumes from the nsqd at `addr`, connecting again whenever the
/// connection ends, until the consumer is closed. One nsqlookupd found, as
/// `listed` says, only for as long as it is listed.
async fn consume(
    shared: Arc<Shared>,
    addr: String,
    listed: Option<watch::Receiver<Arc<HashSet<String>>>>,
) {
    let mut backoff = Backoff::new();
    // Whether it has said it is not connected, and not yet that it is.
    let mut warned = false;
    let mut closed = shared.closed.clone();
    loop {
        let opened = tokio::select! {
            opened = subscribe(&shared, &addr) => opened,
            _ = closing(&mut closed) => return,
        };
        let lasted = match opened {
            Ok(conn) => {
                if warned {
                    tracing::info!("connected to the NSQ broker at {addr} again");
                }
                let started = Instant::now();
                let Some(reason) = serve(&shared, conn).await else {
                    return;
                };
                tracing::warn!(
                    "lost the connection to the NSQ broker at {addr}, connecting again: {reason}"
                );
                warned = true;
                Some(started.elapsed())
            }
            Err(reason) => {
                if !warned {
                    tracing::warn!(
                        "cannot subscribe to {}/{} at the NSQ broker at {addr}, trying again: {reason}",
                        shared.topic,
                        shared.channel,
                    );
                    warned = true;
                } else {
                    tracing::debug!("cannot connect to the NSQ broker at {addr}: {reason}");
                }
                None
            }
        };
        if listed
            .as_ref()
            .is_some_and(|listed| !listed.borrow().contains(&addr))
        {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff.after(lasted)) => {}
            _ = closing(&mut closed) => return,
        }
    }
}

/// Once the consumer is closing, or gone.
async fn closing(closed: &mut watch::Receiver<bool>) {
    _ = closed.wait_for(|closed| *closed).await;
}

/// Connects to the nsqd at `addr` and subscribes.
async fn subscribe(shared: &Shared, addr: &str) -> Result<Connection, String> {
    let mut conn = Connection::open(addr).await?;
    let answer = conn
        .request(&Command::Sub {
            topic: shared.topic.clone(),
            channel: shared.channel.clone(),
        })
        .await
        .map_err(|e| format!("subscribing failed: {e}"))?;
    if answer.as_ref() != b"OK" {
        return Err(format!(
            "subscribing failed: the broker answered {:?}",
            String::from_utf8_lossy(&answer)
        ));
    }
    Ok(conn)
}

/// Receives messages on `conn`, and sends their answers, until the
/// connection ends: why it did. `None` once the consumer is closed or
/// dropped.
async fn serve(shared: &Shared, mut conn: Connection) -> Option<String> {
    let (answers_tx, mut answers) = mpsc::unbounded_channel();
    let (id, mut share) = shared.join(conn.max_rdy_count);
    struct Leave<'a>(&'a Shared, u64);
    impl Drop for Leave<'_> {
        fn drop(&mut self) {
            self.0.leave(self.1);
        }
    }
    let _leave = Leave(shared, id);

    let mut closed = shared.closed.clone();
    conn.queue(&Command::Rdy(i64::from(*share.borrow_and_update())));
    if let Err(reason) = conn.flush().await {
        return Some(reason);
    }
    loop {
        tokio::select! {
            frame = conn.recv() => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(reason) => return Some(reason),
                };
                if conn.heartbeat(&frame) {
                    if let Err(reason) = conn.flush().await {
                        return Some(reason);
                    }
                    continue;
                }
                match frame {
                    Frame::Message(msg) => {
                        let msg = Message {
                            id: msg.id,
                            body: msg.body,
                            timestamp: msg.timestamp,
                            attempts: msg.attempts,
                            conn: answers_tx.clone(),
                        };
                        // The consumer is gone: the broker delivers it again.
                        if shared.messages.send(msg).is_err() {
                            return None;
                        }
                    }
                    // An answer it failed: logged, as the connection goes
                    // on, or the broker ends it.
                    Frame::Error(err) => tracing::warn!(
                        "the NSQ broker answered {}/{} with an error: {}",
                        shared.topic,
                        shared.channel,
                        String::from_utf8_lossy(&err),
                    ),
                    Frame::Response(_) => {}
                }
            }
            Some(answer) = answers.recv() => {
                conn.queue(&answer);
                while let Ok(answer) = answers.try_recv() {
                    conn.queue(&answer);
                }
                if let Err(reason) = conn.flush().await {
                    return Some(reason);
                }
            }
            Ok(()) = share.changed() => {
                conn.queue(&Command::Rdy(i64::from(*share.borrow_and_update())));
                if let Err(reason) = conn.flush().await {
                    return Some(reason);
                }
            }
            _ = closing(&mut closed) => {
                // The answers given by now go out: those to come are to a
                // connection that has ended.
                drop(answers_tx);
                while let Ok(answer) = answers.try_recv() {
                    conn.queue(&answer);
                }
                conn.queue(&Command::Cls);
                _ = conn.flush().await;
                return None;
            }
        }
    }
}
