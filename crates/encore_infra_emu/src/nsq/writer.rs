//! The store's writer: one thread that makes the changes the broker's
//! channels report, in the order they report them, so that no channel ever
//! waits on the store.
//!
//! A channel actor holds its channel's live state and only tells the store
//! what changed. The writer takes what has queued up — at most [`BATCH`]
//! changes — and commits it in one transaction, so a burst of deliveries costs
//! a few commits rather than one each. What a channel reports is therefore
//! written a moment later; a broker that goes away first loses at most that
//! moment, which can only make a message be delivered again. Whoever needs to
//! read what was reported asks for a [`flush`](Writer::flush) first.

use std::sync::Arc;
use std::sync::mpsc;

use tokio::sync::oneshot;

use super::channel::ChannelKey;
use super::store::{DeliveryState, Entry, Outcome, Store};

/// The most changes committed in one transaction, which bounds how long the
/// writer holds the store.
const BATCH: usize = 256;

/// A change to make in the store.
pub(crate) enum Write {
    /// A topic exists.
    Topic { topic: String },
    /// A channel exists.
    Channel(ChannelKey),
    /// A channel, or with no channel a topic, was paused or resumed.
    Paused {
        topic: String,
        channel: Option<String>,
        paused: bool,
    },
    /// A delivery attempt started; `entry` as the attempt has it.
    AttemptStarted {
        key: ChannelKey,
        entry: Entry,
        at_ns: i64,
    },
    /// A delivery attempt ended; `entry` as the delivery now has it.
    AttemptEnded {
        key: ChannelKey,
        entry: Entry,
        outcome: Outcome,
        next: DeliveryState,
        due_ns: Option<i64>,
        at_ns: i64,
    },
    /// Deliveries moved to `state` (a retry falling due, a discard, a
    /// release, an expiry).
    States {
        key: ChannelKey,
        seqs: Vec<u64>,
        state: DeliveryState,
        reset_attempts: bool,
        /// For dead letters released: the newest message the channel had,
        /// which they are queued behind.
        requeued_after: Option<u64>,
        at_ns: i64,
    },
}

enum Job {
    Write(Write),
    /// Answered once everything sent before it is committed.
    Flush(oneshot::Sender<()>),
}

/// A handle to a store's writer. The thread ends, having written all it was
/// sent, once every handle is dropped.
#[derive(Clone)]
pub(crate) struct Writer {
    tx: mpsc::Sender<Job>,
}

impl Writer {
    /// Starts the writer of `store`.
    pub(crate) fn spawn(store: Arc<Store>) -> Writer {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("nsq-store-writer".to_string())
            .spawn(move || run(&store, rx))
            .expect("start the message store's writer");
        Writer { tx }
    }

    /// Queues a change. Never blocks.
    pub(crate) fn send(&self, write: Write) {
        let _ = self.tx.send(Job::Write(write));
    }

    /// Waits until every change sent before is in the store.
    pub(crate) async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Job::Flush(tx)).is_ok() {
            let _ = rx.await;
        }
    }
}

fn run(store: &Store, rx: mpsc::Receiver<Job>) {
    while let Ok(first) = rx.recv() {
        let mut writes = Vec::new();
        let mut flushes = Vec::new();
        let mut next = Some(first);
        while let Some(job) = next {
            match job {
                Job::Write(write) => writes.push(write),
                Job::Flush(done) => flushes.push(done),
            }
            next = if writes.len() < BATCH {
                rx.try_recv().ok()
            } else {
                None
            };
        }
        if !writes.is_empty()
            && let Err(err) = store.apply(&writes)
        {
            tracing::warn!("nsq: could not record {} changes: {err}", writes.len());
        }
        for done in flushes {
            let _ = done.send(());
        }
    }
}
