//! The message store: where the broker keeps its messages, what each channel
//! has made of them, and their history, in one SQLite database.
//!
//! A message is stored once, whatever the number of channels it was published
//! to. Each channel has a *delivery* of it: the message's state on that
//! channel (waiting, retrying, in flight, dead, or finished one way or
//! another) and the attempts made so far. Every delivery attempt is a row of
//! its own, kept with the message. A channel actor holds the live delivery
//! state in memory and writes each change through to here, so a broker opened
//! on the same directory again finds every channel as it was left. A message
//! that was in flight when the broker went away is found waiting, its attempt
//! interrupted.
//!
//! A message may have an *ordering key*, which its channels deliver the
//! messages sharing it by in order. The key
//! is kept with the message; where each key's line stands is not, and is
//! worked out again from the deliveries when a channel is loaded. A line is
//! in the order its messages were published, but for a released dead letter,
//! which is queued behind what its channel had when it was released: that
//! delivery keeps the newest message the channel had then.
//!
//! A message whose channels have all finished with it is history. It is kept
//! until [`Store::gc`] finds it older or bulkier than the limits allow, or
//! [`Store::purge`] is asked to drop it.
//!
//! All methods are synchronous and serialized on one connection, and so are
//! called off the async runtime: from the blocking pool, or the store's
//! [`Writer`](super::writer::Writer), which makes the changes the channels
//! report. Nothing holds the connection for long: a write is a short
//! transaction, a body is at most
//! [`MAX_MESSAGE_SIZE`](super::MAX_MESSAGE_SIZE), and collecting history goes
//! a window and a batch at a time. A broker without a directory keeps the same
//! database in memory.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

#[cfg(test)]
use super::channel::ChannelKey;
use super::error::{Error, Result};
use super::writer::Write;
use super::{Describe, Description};

/// The file the store is kept in, under the broker's directory.
const DB_FILE: &str = "broker.db";

/// The schema's version, in SQLite's `user_version`. A store of a newer
/// version is refused rather than misread. A column added since that a
/// broker of the same version can do without (as one that knows nothing of
/// it does, its statements naming their columns) is added by [`COLUMNS`]
/// without a new version, so that an older broker can still open the store.
const SCHEMA_VERSION: i32 = 1;

/// Columns added to the schema since its version, each added to a store
/// that lacks it: `(table, column, definition)`.
const COLUMNS: &[(&str, &str, &str)] = &[
    ("messages", "ordering_key", "TEXT"),
    ("deliveries", "requeued_after", "INTEGER"),
];

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS topics (
    topic TEXT PRIMARY KEY,
    paused INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS channels (
    topic TEXT NOT NULL,
    channel TEXT NOT NULL,
    paused INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (topic, channel)
) WITHOUT ROWID;

-- One row per message published. `key` is the id the publisher gave it,
-- `preview` a look at what it carries and `ordering_key` the key its
-- channels deliver it in order by, when the host can read the body.
-- AUTOINCREMENT: an id is never reused, even once the newest message has been
-- collected.
CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    topic TEXT NOT NULL,
    key TEXT,
    preview TEXT,
    published_unix_ns INTEGER NOT NULL,
    size INTEGER NOT NULL,
    body BLOB NOT NULL,
    ordering_key TEXT
);
CREATE INDEX IF NOT EXISTS messages_topic ON messages (topic, id);
CREATE INDEX IF NOT EXISTS messages_key ON messages (key) WHERE key IS NOT NULL;

-- One row per message per channel it was published to. `state` is a
-- `DeliveryState`; `attempts` what the next delivery counts from.
-- `requeued_after`, for a dead letter released, is the newest message the
-- channel had then, which it is queued behind.
CREATE TABLE IF NOT EXISTS deliveries (
    topic TEXT NOT NULL,
    channel TEXT NOT NULL,
    message INTEGER NOT NULL,
    state INTEGER NOT NULL,
    attempts INTEGER NOT NULL,
    due_unix_ns INTEGER,
    updated_unix_ns INTEGER NOT NULL,
    requeued_after INTEGER,
    PRIMARY KEY (topic, channel, message)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS deliveries_message ON deliveries (message);

-- One row per delivery attempt. `n` counts a delivery's attempts from 1 and
-- is never reset; `attempt` is what the consumer was told, which a release
-- counts from zero again. `outcome` is an `Outcome`, unset while in flight.
CREATE TABLE IF NOT EXISTS attempts (
    topic TEXT NOT NULL,
    channel TEXT NOT NULL,
    message INTEGER NOT NULL,
    n INTEGER NOT NULL,
    attempt INTEGER NOT NULL,
    started_unix_ns INTEGER NOT NULL,
    ended_unix_ns INTEGER,
    outcome INTEGER,
    PRIMARY KEY (topic, channel, message, n)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS attempts_message ON attempts (message);
";

/// Where a message stands on one channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DeliveryState {
    /// Queued, to be delivered as soon as a consumer is ready.
    Waiting,
    /// Queued, held until a time: a failed attempt's backoff, or a deferred
    /// publish's delay.
    Retrying,
    /// With a consumer, which has not yet acked or failed it.
    InFlight,
    /// Failed as many times as the channel's retry policy allows, and kept
    /// apart until released or discarded.
    Dead,
    /// Processed: the consumer acked it.
    Acked,
    /// Deleted from the queue by request.
    Discarded,
    /// Queued for longer than the channel's retention, and dropped.
    Expired,
}

impl DeliveryState {
    /// Every state a message can be in while the channel is not done with it.
    pub const QUEUED: [DeliveryState; 4] = [
        DeliveryState::Waiting,
        DeliveryState::Retrying,
        DeliveryState::InFlight,
        DeliveryState::Dead,
    ];

    /// Whether the channel is still not done with the message.
    pub fn is_queued(self) -> bool {
        (self as i64) <= DeliveryState::Dead as i64
    }

    fn from_i64(v: i64) -> DeliveryState {
        match v {
            0 => DeliveryState::Waiting,
            1 => DeliveryState::Retrying,
            2 => DeliveryState::InFlight,
            3 => DeliveryState::Dead,
            4 => DeliveryState::Acked,
            5 => DeliveryState::Discarded,
            _ => DeliveryState::Expired,
        }
    }

    /// Its name, as shown to developers.
    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryState::Waiting => "waiting",
            DeliveryState::Retrying => "retrying",
            DeliveryState::InFlight => "in flight",
            DeliveryState::Dead => "dead",
            DeliveryState::Acked => "acked",
            DeliveryState::Discarded => "discarded",
            DeliveryState::Expired => "expired",
        }
    }
}

/// How a delivery attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// The consumer acked the message (`FIN`).
    Acked,
    /// The consumer failed it (`REQ`).
    Failed,
    /// The consumer neither acked nor failed it in time.
    TimedOut,
    /// The consumer went away first. An interrupted attempt is not counted
    /// against the retry policy.
    Interrupted,
}

impl Outcome {
    fn from_i64(v: i64) -> Option<Outcome> {
        Some(match v {
            1 => Outcome::Acked,
            2 => Outcome::Failed,
            3 => Outcome::TimedOut,
            4 => Outcome::Interrupted,
            _ => return None,
        })
    }

    fn as_i64(self) -> i64 {
        match self {
            Outcome::Acked => 1,
            Outcome::Failed => 2,
            Outcome::TimedOut => 3,
            Outcome::Interrupted => 4,
        }
    }

    /// Its name, as shown to developers.
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Acked => "acked",
            Outcome::Failed => "failed",
            Outcome::TimedOut => "timed out",
            Outcome::Interrupted => "interrupted",
        }
    }
}

/// A message's id as clients see it: the 16 hex digits of its number, which
/// is also its NSQ message id.
pub fn format_id(seq: u64) -> String {
    format!("{seq:016x}")
}

/// The number of a message id written by [`format_id`].
pub fn parse_id(id: &str) -> Option<u64> {
    (id.len() == 16)
        .then(|| u64::from_str_radix(id, 16).ok())
        .flatten()
}

/// What a channel actor keeps of a message it is not done with. The body
/// stays in the store until the message is delivered.
#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub seq: u64,
    pub key: Option<Arc<str>>,
    /// The key the channel delivers it in order by, if it has one.
    pub ordering_key: Option<Arc<str>>,
    pub published_ns: i64,
    pub size: u32,
    /// Attempts the consumer has been told of: the next delivery is this + 1.
    pub attempts: u16,
    /// Attempts recorded, interrupted and released ones included.
    pub n: u32,
}

/// A channel as stored: whether it is paused, and the messages it is not done
/// with, in the order they were queued, each with its state and, when
/// retrying, when it is due (Unix ns).
pub(crate) struct LoadedChannel {
    pub paused: bool,
    pub entries: Vec<(DeliveryState, Option<i64>, Entry)>,
    /// The newest message of the channel's that the entries are queued
    /// behind, themselves included.
    pub newest: u64,
    /// The messages found in flight, and so waiting again.
    pub interrupted: HashSet<u64>,
}

/// A stored message, as history lists it.
#[derive(Debug, Clone)]
pub struct MessageSummary {
    /// See [`format_id`].
    pub id: String,
    /// The id the publisher gave it, when the host can read one.
    pub key: Option<String>,
    /// What the host said of it.
    pub preview: Option<String>,
    /// The key its channels deliver it in order by, if it has one.
    pub ordering_key: Option<String>,
    pub topic: String,
    pub published_unix_ns: i64,
    pub size: u64,
    /// One for each channel it was published to, by channel name.
    pub deliveries: Vec<DeliveryRecord>,
}

/// A message's delivery on one channel.
#[derive(Debug, Clone)]
pub struct DeliveryRecord {
    pub channel: String,
    pub state: DeliveryState,
    /// The attempts the channel's consumer was told of.
    pub attempts: u16,
    /// When a retrying message is due (Unix ns).
    pub due_unix_ns: Option<i64>,
    pub updated_unix_ns: i64,
    /// Every attempt, oldest first. Only [`Store::message`] fills this in.
    pub attempt_log: Vec<AttemptRecord>,
}

/// One delivery attempt.
#[derive(Debug, Clone)]
pub struct AttemptRecord {
    /// Counts the delivery's attempts from 1, across releases.
    pub n: u32,
    /// The attempt number the consumer was told.
    pub attempt: u16,
    pub started_unix_ns: i64,
    pub ended_unix_ns: Option<i64>,
    /// Unset while the attempt is in flight.
    pub outcome: Option<Outcome>,
}

/// One stored message with its body and every attempt.
#[derive(Debug, Clone)]
pub struct MessageDetail {
    pub summary: MessageSummary,
    pub body: Bytes,
}

/// Which stored messages [`Store::history`] lists.
#[derive(Debug, Clone, Default)]
pub struct HistoryQuery {
    /// Only messages published to this topic.
    pub topic: Option<String>,
    /// Only messages published to this channel (of `topic`).
    pub channel: Option<String>,
    /// Only messages older than this one: what paging back passes.
    pub before: Option<String>,
    /// At most this many; 0 for 100.
    pub limit: usize,
}

/// How long a write waits for another connection to the same store to
/// finish its own.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The broker's database.
pub struct Store {
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

fn store_err(err: rusqlite::Error) -> Error {
    Error::Store(err.to_string())
}

impl Store {
    /// Opens the store kept in `dir`, creating it if need be. A store from
    /// before ordering keys were kept has the key of each message it is not
    /// done with read out of its body, as `describe` says it.
    pub fn open(dir: &Path, describe: Option<&Describe>) -> Result<Store> {
        std::fs::create_dir_all(dir)?;
        let conn = Connection::open(dir.join(DB_FILE)).map_err(store_err)?;
        // A broker reopened on the same directory can start while the one
        // before it still writes what it was sent; wait for it rather than
        // failing as locked. Every transaction here writes, so each takes
        // the write lock as it begins: one that read first could not take it
        // later, once the other had committed, and would fail without
        // waiting.
        conn.busy_timeout(BUSY_TIMEOUT).map_err(store_err)?;
        // A commit is safe from the process dying once written to the log;
        // only losing power can take it back, which a local broker accepts.
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(store_err)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(store_err)?;
        Self::init(conn, describe)
    }

    /// A store kept in memory, gone when dropped.
    pub fn in_memory() -> Result<Store> {
        Self::init(Connection::open_in_memory().map_err(store_err)?, None)
    }

    fn init(mut conn: Connection, describe: Option<&Describe>) -> Result<Store> {
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(store_err)?;
        if version > SCHEMA_VERSION {
            return Err(Error::Store(format!(
                "the store was written by a newer broker (schema {version}, this one knows {SCHEMA_VERSION})"
            )));
        }
        conn.execute_batch(SCHEMA).map_err(store_err)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_err)?;
        for (table, column, definition) in COLUMNS {
            let has: bool = tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
                    params![table, column],
                    |row| row.get(0),
                )
                .map_err(store_err)?;
            if !has {
                tx.execute_batch(&format!(
                    "ALTER TABLE {table} ADD COLUMN {column} {definition}"
                ))
                .map_err(store_err)?;
                if (*table, *column) == ("messages", "ordering_key")
                    && let Some(describe) = describe
                {
                    backfill_ordering_keys(&tx, describe).map_err(store_err)?;
                }
            }
        }
        tx.commit().map_err(store_err)?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(store_err)?;
        Ok(Store {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every topic stored, and whether it is paused.
    pub(crate) fn topics(&self) -> Result<Vec<(String, bool)>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT topic, paused FROM topics ORDER BY topic")
            .map_err(store_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get::<_, i64>(1)? != 0)))
            .map_err(store_err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(store_err)
    }

    /// Every channel stored, by topic.
    pub(crate) fn channels(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT topic, channel FROM channels ORDER BY topic, channel")
            .map_err(store_err)?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(store_err)?;
        rows.collect::<rusqlite::Result<_>>().map_err(store_err)
    }

    /// Records a channel. Its messages, if it has any, are read by
    /// [`load_channel`](Self::load_channel).
    #[cfg(test)]
    pub(crate) fn register_channel(&self, topic: &str, channel: &str) -> Result<()> {
        write_channel(&self.conn(), topic, channel).map_err(store_err)
    }

    /// Pauses or resumes a channel, or with no channel, the topic itself.
    #[cfg(test)]
    pub(crate) fn set_paused(
        &self,
        topic: &str,
        channel: Option<&str>,
        paused: bool,
    ) -> Result<()> {
        write_paused(&self.conn(), topic, channel, paused).map_err(store_err)
    }

    /// Reads a channel back: whether it is paused, and the messages it is not
    /// done with, in the order they were queued: as they were published, a
    /// released dead letter behind what the channel had when it was
    /// released, and those released together as they were published. A
    /// message found in flight was cut off by the broker going away: its
    /// attempt is recorded as interrupted, not counted, and the message is
    /// waiting again.
    pub(crate) fn load_channel(
        &self,
        topic: &str,
        channel: &str,
        now_ns: i64,
    ) -> Result<LoadedChannel> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_err)?;
        let interrupted = {
            let mut stmt = tx
                .prepare(
                    "SELECT message FROM deliveries
                     WHERE topic = ?1 AND channel = ?2 AND state = ?3",
                )
                .map_err(store_err)?;
            let rows = stmt
                .query_map(
                    params![topic, channel, DeliveryState::InFlight as i64],
                    |row| Ok(row.get::<_, i64>(0)? as u64),
                )
                .map_err(store_err)?;
            rows.collect::<rusqlite::Result<HashSet<u64>>>()
                .map_err(store_err)?
        };
        tx.execute(
            "UPDATE attempts SET ended_unix_ns = ?3, outcome = ?4
             WHERE topic = ?1 AND channel = ?2 AND outcome IS NULL",
            params![topic, channel, now_ns, Outcome::Interrupted.as_i64()],
        )
        .map_err(store_err)?;
        tx.execute(
            "UPDATE deliveries SET state = ?3, attempts = MAX(attempts - 1, 0), updated_unix_ns = ?4
             WHERE topic = ?1 AND channel = ?2 AND state = ?5",
            params![
                topic,
                channel,
                DeliveryState::Waiting as i64,
                now_ns,
                DeliveryState::InFlight as i64
            ],
        )
        .map_err(store_err)?;
        let paused = tx
            .query_row(
                "SELECT paused FROM channels WHERE topic = ?1 AND channel = ?2",
                params![topic, channel],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(store_err)?
            .unwrap_or(0)
            != 0;
        let entries = {
            let mut stmt = tx
                .prepare(
                    "SELECT d.message, d.state, d.attempts, d.due_unix_ns, m.key,
                            m.published_unix_ns, m.size,
                            (SELECT COALESCE(MAX(n), 0) FROM attempts a
                             WHERE a.topic = d.topic AND a.channel = d.channel AND a.message = d.message),
                            m.ordering_key, d.requeued_after
                     FROM deliveries d JOIN messages m ON m.id = d.message
                     WHERE d.topic = ?1 AND d.channel = ?2 AND d.state <= ?3
                     ORDER BY COALESCE(d.requeued_after, d.message), d.requeued_after IS NOT NULL,
                              d.updated_unix_ns, d.message",
                )
                .map_err(store_err)?;
            let rows = stmt
                .query_map(params![topic, channel, DeliveryState::Dead as i64], |row| {
                    let entry = Entry {
                        seq: row.get::<_, i64>(0)? as u64,
                        key: row.get::<_, Option<String>>(4)?.map(Arc::from),
                        ordering_key: row.get::<_, Option<String>>(8)?.map(Arc::from),
                        published_ns: row.get(5)?,
                        size: row.get::<_, i64>(6)? as u32,
                        attempts: row.get::<_, i64>(2)? as u16,
                        n: row.get::<_, i64>(7)? as u32,
                    };
                    let requeued_after = row.get::<_, Option<i64>>(9)?.unwrap_or(0) as u64;
                    Ok((
                        (
                            DeliveryState::from_i64(row.get(1)?),
                            row.get::<_, Option<i64>>(3)?,
                            entry,
                        ),
                        requeued_after,
                    ))
                })
                .map_err(store_err)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(store_err)?
        };
        tx.commit().map_err(store_err)?;
        let newest = entries
            .iter()
            .map(|((_, _, entry), requeued_after)| entry.seq.max(*requeued_after))
            .max()
            .unwrap_or(0);
        Ok(LoadedChannel {
            paused,
            entries: entries.into_iter().map(|(entry, _)| entry).collect(),
            newest,
            interrupted,
        })
    }

    /// Stores messages published to `topic`, with a delivery of each on every
    /// one of `channels`: waiting, or when `due_ns` is set, held until then.
    /// Returns each message's number, in the order given. All or none are
    /// stored.
    #[cfg(test)]
    pub(crate) fn insert(
        &self,
        topic: &str,
        channels: &[String],
        messages: &[(Description, Bytes)],
        published_ns: i64,
        due_ns: Option<i64>,
    ) -> Result<Vec<u64>> {
        let routes = vec![channels.to_vec(); messages.len()];
        self.insert_routed(topic, &routes, messages, published_ns, due_ns)
    }

    /// Stores messages published to `topic`, with a delivery of each on the
    /// channels its route in `routes` names: waiting, or when `due_ns` is set,
    /// held until then. Returns each message's number, in the order given.
    /// All or none are stored.
    pub(crate) fn insert_routed(
        &self,
        topic: &str,
        routes: &[Vec<String>],
        messages: &[(Description, Bytes)],
        published_ns: i64,
        due_ns: Option<i64>,
    ) -> Result<Vec<u64>> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_err)?;
        let mut seqs = Vec::with_capacity(messages.len());
        {
            let mut insert_message = tx
                .prepare_cached(
                    "INSERT INTO messages (topic, key, preview, published_unix_ns, size, body, ordering_key)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                )
                .map_err(store_err)?;
            let mut insert_delivery = tx
                .prepare_cached(
                    "INSERT INTO deliveries (topic, channel, message, state, attempts, due_unix_ns, updated_unix_ns)
                     VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
                )
                .map_err(store_err)?;
            let state = if due_ns.is_some() {
                DeliveryState::Retrying
            } else {
                DeliveryState::Waiting
            };
            for ((description, body), channels) in messages.iter().zip(routes) {
                insert_message
                    .execute(params![
                        topic,
                        description.key,
                        description.preview,
                        published_ns,
                        body.len() as i64,
                        body.as_ref(),
                        description.ordering_key
                    ])
                    .map_err(store_err)?;
                let seq = tx.last_insert_rowid();
                for channel in channels {
                    insert_delivery
                        .execute(params![
                            topic,
                            channel,
                            seq,
                            state as i64,
                            due_ns,
                            published_ns
                        ])
                        .map_err(store_err)?;
                }
                seqs.push(seq as u64);
            }
        }
        tx.commit().map_err(store_err)?;
        Ok(seqs)
    }

    /// A message's body, if it is still stored.
    pub(crate) fn body(&self, seq: u64) -> Result<Option<Bytes>> {
        self.conn()
            .query_row(
                "SELECT body FROM messages WHERE id = ?1",
                params![seq as i64],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
            .map(|body| body.map(Bytes::from))
            .map_err(store_err)
    }

    /// Records an attempt starting: the delivery is in flight, and the
    /// attempt has a row of its own. `entry` is as the attempt has it, its
    /// counts already advanced.
    #[cfg(test)]
    pub(crate) fn start_attempt(
        &self,
        topic: &str,
        channel: &str,
        entry: &Entry,
        now_ns: i64,
    ) -> Result<()> {
        let key = ChannelKey::new(topic, channel);
        self.apply(&[Write::AttemptStarted {
            key,
            entry: entry.clone(),
            at_ns: now_ns,
        }])
    }

    /// Moves deliveries to `state`, all in one go: a retry falling due, a
    /// discard, a release (with `reset_attempts`), an expiry.
    #[cfg(test)]
    pub(crate) fn set_states(
        &self,
        topic: &str,
        channel: &str,
        seqs: &[u64],
        state: DeliveryState,
        reset_attempts: bool,
        now_ns: i64,
    ) -> Result<()> {
        self.apply(&[Write::States {
            key: ChannelKey::new(topic, channel),
            seqs: seqs.to_vec(),
            state,
            reset_attempts,
            requeued_after: None,
            at_ns: now_ns,
        }])
    }

    /// Makes `writes`, in order, in one transaction: what the
    /// [`Writer`](super::writer::Writer) commits.
    pub(crate) fn apply(&self, writes: &[Write]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(store_err)?;
        for write in writes {
            apply_one(&tx, write).map_err(store_err)?;
        }
        tx.commit().map_err(store_err)
    }

    /// Holds the store for `how_long`, as a long collection would: what a
    /// test needs to show that nothing else waits on it.
    #[cfg(test)]
    pub(crate) fn hold(&self, how_long: std::time::Duration) {
        let _conn = self.conn();
        std::thread::sleep(how_long);
    }

    /// The number of the message with this id: its own (see [`format_id`]),
    /// or the one its publisher gave it.
    pub fn resolve(&self, id: &str) -> Result<Option<u64>> {
        let conn = self.conn();
        if let Some(seq) = parse_id(id) {
            let found = conn
                .query_row(
                    "SELECT id FROM messages WHERE id = ?1",
                    params![seq as i64],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(store_err)?;
            if found.is_some() {
                return Ok(Some(seq));
            }
        }
        conn.query_row(
            "SELECT id FROM messages WHERE key = ?1 ORDER BY id DESC LIMIT 1",
            params![id],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map(|seq| seq.map(|s| s as u64))
        .map_err(store_err)
    }

    /// Stored messages, newest first.
    pub fn history(&self, query: &HistoryQuery) -> Result<Vec<MessageSummary>> {
        let limit = if query.limit == 0 { 100 } else { query.limit };
        let before = match &query.before {
            Some(id) => self.resolve(id)?.unwrap_or(0) as i64,
            None => i64::MAX,
        };
        let conn = self.conn();
        let mut summaries: Vec<MessageSummary> = {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT m.id, m.key, m.topic, m.published_unix_ns, m.size, m.preview, m.ordering_key
                     FROM messages m
                     WHERE m.id < ?1
                       AND (?2 IS NULL OR m.topic = ?2)
                       AND (?3 IS NULL OR EXISTS (
                            SELECT 1 FROM deliveries d
                            WHERE d.topic = m.topic AND d.channel = ?3 AND d.message = m.id))
                     ORDER BY m.id DESC LIMIT ?4",
                )
                .map_err(store_err)?;
            let rows = stmt
                .query_map(
                    params![before, query.topic, query.channel, limit as i64],
                    summary_row,
                )
                .map_err(store_err)?;
            rows.collect::<rusqlite::Result<_>>().map_err(store_err)?
        };
        let mut deliveries = delivery_rows(&conn, &summaries)?;
        for summary in &mut summaries {
            let seq = parse_id(&summary.id).unwrap_or_default();
            summary.deliveries = deliveries.remove(&seq).unwrap_or_default();
        }
        Ok(summaries)
    }

    /// One stored message: its body, and every attempt on every channel.
    pub fn message(&self, id: &str) -> Result<Option<MessageDetail>> {
        let Some(seq) = self.resolve(id)? else {
            return Ok(None);
        };
        let conn = self.conn();
        let found = conn
            .query_row(
                "SELECT id, key, topic, published_unix_ns, size, preview, ordering_key, body
                 FROM messages WHERE id = ?1",
                params![seq as i64],
                |row| Ok((summary_row(row)?, row.get::<_, Vec<u8>>(7)?)),
            )
            .optional()
            .map_err(store_err)?;
        let Some((mut summary, body)) = found else {
            return Ok(None);
        };
        let mut deliveries = delivery_rows(&conn, std::slice::from_ref(&summary))?;
        summary.deliveries = deliveries.remove(&seq).unwrap_or_default();
        let mut stmt = conn
            .prepare_cached(
                "SELECT channel, n, attempt, started_unix_ns, ended_unix_ns, outcome
                 FROM attempts WHERE message = ?1 ORDER BY channel, n",
            )
            .map_err(store_err)?;
        let rows = stmt
            .query_map(params![seq as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    AttemptRecord {
                        n: row.get::<_, i64>(1)? as u32,
                        attempt: row.get::<_, i64>(2)? as u16,
                        started_unix_ns: row.get(3)?,
                        ended_unix_ns: row.get(4)?,
                        outcome: row.get::<_, Option<i64>>(5)?.and_then(Outcome::from_i64),
                    },
                ))
            })
            .map_err(store_err)?;
        for row in rows {
            let (channel, attempt) = row.map_err(store_err)?;
            if let Some(delivery) = summary.deliveries.iter_mut().find(|d| d.channel == channel) {
                delivery.attempt_log.push(attempt);
            }
        }
        Ok(Some(MessageDetail {
            summary,
            body: Bytes::from(body),
        }))
    }

    /// What the host said of each of these messages, when it said anything.
    pub(crate) fn previews(&self, seqs: &[u64]) -> Result<HashMap<u64, String>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare_cached("SELECT preview FROM messages WHERE id = ?1")
            .map_err(store_err)?;
        let mut out = HashMap::new();
        for seq in seqs {
            let preview = stmt
                .query_row(params![*seq as i64], |row| row.get::<_, Option<String>>(0))
                .optional()
                .map_err(store_err)?
                .flatten();
            if let Some(preview) = preview {
                out.insert(*seq, preview);
            }
        }
        Ok(out)
    }

    /// Drops history: the messages every channel is done with, of `topic` or
    /// of every topic. Returns how many were dropped.
    ///
    /// Like [`gc`](Self::gc), it goes through the messages a window at a
    /// time, and deletes in batches, letting go of the store in between: what
    /// the channels report is never held up for long, however much history
    /// there is.
    pub fn purge(&self, topic: Option<&str>) -> Result<u64> {
        let mut dropped = 0;
        let mut after = 0;
        while let Some(window) = self.window(after, topic, None)? {
            after = window.last;
            let ids: Vec<i64> = window
                .rows
                .iter()
                .filter(|r| r.finished)
                .map(|r| r.id)
                .collect();
            dropped += self.delete_messages(&ids)?;
        }
        Ok(dropped)
    }

    /// Drops the history older than `keep_ns` (by when its last delivery
    /// finished), and then the oldest of the rest until the bodies kept add up
    /// to at most `max_bytes`. Returns how many messages were dropped.
    pub(crate) fn gc(&self, now_ns: i64, keep_ns: i64, max_bytes: u64) -> Result<u64> {
        let cutoff = now_ns.saturating_sub(keep_ns);
        let mut dropped = 0;
        let mut kept_bytes = 0u64;
        let mut after = 0;
        while let Some(window) = self.window(after, None, Some(cutoff))? {
            after = window.last;
            let mut old = Vec::new();
            for row in window.rows.iter().filter(|r| r.finished) {
                if row.old {
                    old.push(row.id);
                } else {
                    kept_bytes += row.size;
                }
            }
            dropped += self.delete_messages(&old)?;
        }

        // Then the oldest of what is left, until it fits.
        let mut excess = kept_bytes.saturating_sub(max_bytes);
        let mut after = 0;
        while excess > 0 {
            let Some(window) = self.window(after, None, None)? else {
                break;
            };
            after = window.last;
            let mut over = Vec::new();
            for row in window.rows.iter().filter(|r| r.finished) {
                if excess == 0 {
                    break;
                }
                over.push(row.id);
                excess = excess.saturating_sub(row.size);
            }
            dropped += self.delete_messages(&over)?;
        }
        Ok(dropped)
    }

    /// The next [`WINDOW`] messages after `after`, oldest first, each with
    /// whether every channel is done with it (and, given a `topic`, whether
    /// it is that topic's), and whether it was last touched before `cutoff`.
    /// `None` past the last message.
    fn window(
        &self,
        after: i64,
        topic: Option<&str>,
        cutoff: Option<i64>,
    ) -> Result<Option<Window>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare_cached(
                "SELECT m.id, m.size,
                        (?2 IS NULL OR m.topic = ?2)
                        AND NOT EXISTS (SELECT 1 FROM deliveries d
                                        WHERE d.message = m.id AND d.state <= ?4),
                        ?3 IS NOT NULL AND COALESCE(
                            (SELECT MAX(d.updated_unix_ns) FROM deliveries d WHERE d.message = m.id),
                            m.published_unix_ns) < ?3
                 FROM messages m WHERE m.id > ?1 ORDER BY m.id LIMIT ?5",
            )
            .map_err(store_err)?;
        let rows = stmt
            .query_map(
                params![
                    after,
                    topic,
                    cutoff,
                    DeliveryState::Dead as i64,
                    WINDOW as i64
                ],
                |row| {
                    Ok(WindowRow {
                        id: row.get(0)?,
                        size: row.get::<_, i64>(1)? as u64,
                        finished: row.get(2)?,
                        old: row.get(3)?,
                    })
                },
            )
            .map_err(store_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(store_err)?;
        Ok(rows
            .last()
            .map(|last| last.id)
            .map(|last| Window { last, rows }))
    }

    /// Deletes messages with their deliveries and attempts, [`DELETE_BATCH`]
    /// at a time, each batch a transaction of its own.
    fn delete_messages(&self, ids: &[i64]) -> Result<u64> {
        for batch in ids.chunks(DELETE_BATCH) {
            let batch = serde_json::to_string(batch).map_err(|e| Error::Store(e.to_string()))?;
            let mut conn = self.conn();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(store_err)?;
            for sql in [
                "DELETE FROM attempts WHERE message IN (SELECT value FROM json_each(?1))",
                "DELETE FROM deliveries WHERE message IN (SELECT value FROM json_each(?1))",
                "DELETE FROM messages WHERE id IN (SELECT value FROM json_each(?1))",
            ] {
                tx.prepare_cached(sql)
                    .and_then(|mut stmt| stmt.execute(params![batch]))
                    .map_err(store_err)?;
            }
            tx.commit().map_err(store_err)?;
        }
        Ok(ids.len() as u64)
    }
}

/// How many messages [`Store::gc`] and [`Store::purge`] look at while
/// holding the store.
const WINDOW: usize = 1024;
/// How many messages one transaction deletes.
const DELETE_BATCH: usize = 256;

/// A window of messages, as [`Store::window`] reads it.
struct Window {
    /// The last message's number: where the next window starts.
    last: i64,
    rows: Vec<WindowRow>,
}

struct WindowRow {
    id: i64,
    size: u64,
    finished: bool,
    old: bool,
}

fn write_topic(conn: &Connection, topic: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("INSERT OR IGNORE INTO topics (topic) VALUES (?1)")?
        .execute(params![topic])
        .map(drop)
}

fn write_channel(conn: &Connection, topic: &str, channel: &str) -> rusqlite::Result<()> {
    conn.prepare_cached("INSERT OR IGNORE INTO channels (topic, channel) VALUES (?1, ?2)")?
        .execute(params![topic, channel])
        .map(drop)
}

fn write_paused(
    conn: &Connection,
    topic: &str,
    channel: Option<&str>,
    paused: bool,
) -> rusqlite::Result<()> {
    match channel {
        Some(channel) => conn
            .prepare_cached(
                "INSERT INTO channels (topic, channel, paused) VALUES (?1, ?2, ?3)
                 ON CONFLICT (topic, channel) DO UPDATE SET paused = excluded.paused",
            )?
            .execute(params![topic, channel, paused as i64]),
        None => conn
            .prepare_cached(
                "INSERT INTO topics (topic, paused) VALUES (?1, ?2)
                 ON CONFLICT (topic) DO UPDATE SET paused = excluded.paused",
            )?
            .execute(params![topic, paused as i64]),
    }
    .map(drop)
}

fn apply_one(conn: &Connection, write: &Write) -> rusqlite::Result<()> {
    match write {
        Write::Topic { topic } => write_topic(conn, topic),
        Write::Channel(key) => write_channel(conn, &key.topic, &key.channel),
        Write::Paused {
            topic,
            channel,
            paused,
        } => write_paused(conn, topic, channel.as_deref(), *paused),
        Write::AttemptStarted { key, entry, at_ns } => {
            conn.prepare_cached(
                "UPDATE deliveries SET state = ?4, attempts = ?5, due_unix_ns = NULL, updated_unix_ns = ?6
                 WHERE topic = ?1 AND channel = ?2 AND message = ?3",
            )?
            .execute(params![
                key.topic,
                key.channel,
                entry.seq as i64,
                DeliveryState::InFlight as i64,
                entry.attempts as i64,
                at_ns
            ])?;
            conn.prepare_cached(
                "INSERT OR REPLACE INTO attempts (topic, channel, message, n, attempt, started_unix_ns)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                key.topic,
                key.channel,
                entry.seq as i64,
                entry.n as i64,
                entry.attempts as i64,
                at_ns
            ])
            .map(drop)
        }
        Write::AttemptEnded {
            key,
            entry,
            outcome,
            next,
            due_ns,
            at_ns,
        } => {
            conn.prepare_cached(
                "UPDATE attempts SET ended_unix_ns = ?5, outcome = ?6
                 WHERE topic = ?1 AND channel = ?2 AND message = ?3 AND n = ?4",
            )?
            .execute(params![
                key.topic,
                key.channel,
                entry.seq as i64,
                entry.n as i64,
                at_ns,
                outcome.as_i64()
            ])?;
            conn.prepare_cached(
                "UPDATE deliveries SET state = ?4, attempts = ?5, due_unix_ns = ?6, updated_unix_ns = ?7
                 WHERE topic = ?1 AND channel = ?2 AND message = ?3",
            )?
            .execute(params![
                key.topic,
                key.channel,
                entry.seq as i64,
                *next as i64,
                entry.attempts as i64,
                due_ns,
                at_ns
            ])
            .map(drop)
        }
        Write::States {
            key,
            seqs,
            state,
            reset_attempts,
            requeued_after,
            at_ns,
        } => {
            let mut stmt = conn.prepare_cached(
                "UPDATE deliveries
                 SET state = ?4, due_unix_ns = NULL, updated_unix_ns = ?5,
                     attempts = CASE WHEN ?6 THEN 0 ELSE attempts END,
                     requeued_after = COALESCE(?7, requeued_after)
                 WHERE topic = ?1 AND channel = ?2 AND message = ?3",
            )?;
            for seq in seqs {
                stmt.execute(params![
                    key.topic,
                    key.channel,
                    *seq as i64,
                    *state as i64,
                    at_ns,
                    reset_attempts,
                    requeued_after.map(|seq| seq as i64)
                ])?;
            }
            Ok(())
        }
    }
}

/// Reads the ordering key of each message a channel is not done with out of
/// its body, as `describe` says it: for a store from before the key was kept,
/// to which a publisher may already have sent it. What its channels are done
/// with is left as it is, its order no longer mattering.
fn backfill_ordering_keys(conn: &Connection, describe: &Describe) -> rusqlite::Result<()> {
    let mut keys: Vec<(i64, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, body FROM messages m
             WHERE EXISTS (SELECT 1 FROM deliveries d WHERE d.message = m.id AND d.state <= ?1)",
        )?;
        let mut rows = stmt.query(params![DeliveryState::Dead as i64])?;
        while let Some(row) = rows.next()? {
            let body: Vec<u8> = row.get(1)?;
            if let Some(key) = describe(&body).ordering_key {
                keys.push((row.get(0)?, key));
            }
        }
    }
    let mut stmt = conn.prepare("UPDATE messages SET ordering_key = ?2 WHERE id = ?1")?;
    for (id, key) in keys {
        stmt.execute(params![id, key])?;
    }
    Ok(())
}

fn summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MessageSummary> {
    Ok(MessageSummary {
        id: format_id(row.get::<_, i64>(0)? as u64),
        key: row.get(1)?,
        topic: row.get(2)?,
        published_unix_ns: row.get(3)?,
        size: row.get::<_, i64>(4)? as u64,
        preview: row.get(5)?,
        ordering_key: row.get(6)?,
        deliveries: Vec::new(),
    })
}

/// The deliveries of the given messages, by message number.
fn delivery_rows(
    conn: &Connection,
    summaries: &[MessageSummary],
) -> Result<HashMap<u64, Vec<DeliveryRecord>>> {
    let mut out: HashMap<u64, Vec<DeliveryRecord>> = HashMap::new();
    let mut stmt = conn
        .prepare_cached(
            "SELECT channel, state, attempts, due_unix_ns, updated_unix_ns
             FROM deliveries WHERE message = ?1 ORDER BY channel",
        )
        .map_err(store_err)?;
    for summary in summaries {
        let seq = parse_id(&summary.id).unwrap_or_default();
        let rows = stmt
            .query_map(params![seq as i64], |row| {
                Ok(DeliveryRecord {
                    channel: row.get(0)?,
                    state: DeliveryState::from_i64(row.get(1)?),
                    attempts: row.get::<_, i64>(2)? as u16,
                    due_unix_ns: row.get(3)?,
                    updated_unix_ns: row.get(4)?,
                    attempt_log: Vec::new(),
                })
            })
            .map_err(store_err)?;
        out.insert(
            seq,
            rows.collect::<rusqlite::Result<_>>().map_err(store_err)?,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: i64 = 1_000_000_000;

    fn channels(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_message_is_stored_once_and_delivered_on_each_channel() {
        let store = Store::in_memory().unwrap();
        let seqs = store
            .insert(
                "orders",
                &channels(&["billing", "email"]),
                &[(
                    Description {
                        key: Some("k1".into()),
                        ..Default::default()
                    },
                    Bytes::from_static(b"{}"),
                )],
                SEC,
                None,
            )
            .unwrap();
        assert_eq!(seqs, [1]);
        for channel in ["billing", "email"] {
            let loaded = store.load_channel("orders", channel, SEC).unwrap();
            assert_eq!(loaded.entries.len(), 1);
            assert_eq!(loaded.entries[0].0, DeliveryState::Waiting);
            assert_eq!(loaded.entries[0].2.key.as_deref(), Some("k1"));
        }
        assert_eq!(store.resolve("k1").unwrap(), Some(1));
        assert_eq!(store.resolve(&format_id(1)).unwrap(), Some(1));
        assert_eq!(store.body(1).unwrap().as_deref(), Some(b"{}".as_slice()));
    }

    #[test]
    fn a_message_left_in_flight_is_waiting_again_its_attempt_interrupted() {
        let store = Store::in_memory().unwrap();
        store
            .insert(
                "t",
                &channels(&["c"]),
                &[(Description::default(), Bytes::from_static(b"x"))],
                SEC,
                None,
            )
            .unwrap();
        let mut entry = store.load_channel("t", "c", SEC).unwrap().entries[0]
            .2
            .clone();
        entry.attempts = 1;
        entry.n = 1;
        store.start_attempt("t", "c", &entry, 2 * SEC).unwrap();

        let loaded = store.load_channel("t", "c", 3 * SEC).unwrap();
        let (state, _, entry) = &loaded.entries[0];
        assert_eq!(*state, DeliveryState::Waiting);
        assert_eq!(entry.attempts, 0, "an interrupted attempt is not counted");
        assert_eq!(entry.n, 1, "but it is recorded");
        let detail = store.message(&format_id(1)).unwrap().unwrap();
        let attempt = &detail.summary.deliveries[0].attempt_log[0];
        assert_eq!(attempt.outcome, Some(Outcome::Interrupted));
        assert_eq!(attempt.ended_unix_ns, Some(3 * SEC));
    }

    #[test]
    fn history_lists_newest_first_and_pages_back() {
        let store = Store::in_memory().unwrap();
        for topic in ["a", "b", "a"] {
            store
                .insert(
                    topic,
                    &channels(&["c"]),
                    &[(Description::default(), Bytes::from_static(b"x"))],
                    SEC,
                    None,
                )
                .unwrap();
        }
        let all = store.history(&HistoryQuery::default()).unwrap();
        let ids: Vec<&str> = all.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, [format_id(3), format_id(2), format_id(1)]);

        let only_a = store
            .history(&HistoryQuery {
                topic: Some("a".into()),
                before: Some(format_id(3)),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(only_a.len(), 1);
        assert_eq!(only_a[0].id, format_id(1));
        assert_eq!(only_a[0].deliveries[0].state, DeliveryState::Waiting);
    }

    #[test]
    fn gc_drops_old_and_excess_history_and_never_what_is_queued() {
        let store = Store::in_memory().unwrap();
        let body = Bytes::from(vec![0u8; 100]);
        let seqs = store
            .insert(
                "t",
                &channels(&["c"]),
                &[
                    (Description::default(), body.clone()),
                    (Description::default(), body.clone()),
                    (Description::default(), body.clone()),
                    (Description::default(), body),
                ],
                SEC,
                None,
            )
            .unwrap();
        // 1 acked long ago, 2 and 3 acked recently, 4 still waiting.
        store
            .set_states("t", "c", &seqs[..1], DeliveryState::Acked, false, SEC)
            .unwrap();
        store
            .set_states(
                "t",
                "c",
                &seqs[1..3],
                DeliveryState::Acked,
                false,
                100 * SEC,
            )
            .unwrap();

        // Older than 50s goes; and of the rest, only 100 bytes may stay.
        assert_eq!(store.gc(101 * SEC, 50 * SEC, 100).unwrap(), 2);
        let left: Vec<String> = store
            .history(&HistoryQuery::default())
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(left, [format_id(4), format_id(3)]);

        assert_eq!(store.purge(None).unwrap(), 1, "the waiting message stays");
        assert_eq!(store.history(&HistoryQuery::default()).unwrap().len(), 1);
    }

    #[test]
    fn purge_and_gc_go_through_any_amount_of_history_in_batches() {
        let store = Store::in_memory().unwrap();
        // More than a few windows' and batches' worth, half of it queued.
        let messages: Vec<(Description, Bytes)> = (0..3000)
            .map(|_| (Description::default(), Bytes::from_static(b"x")))
            .collect();
        let seqs = store
            .insert("t", &channels(&["c"]), &messages, SEC, None)
            .unwrap();
        let finished: Vec<u64> = seqs.iter().copied().filter(|s| s % 2 == 0).collect();
        store
            .set_states("t", "c", &finished, DeliveryState::Acked, false, SEC)
            .unwrap();

        // Too big by 500 bytes: the 500 oldest finished go.
        assert_eq!(store.gc(2 * SEC, 100 * SEC, 1000).unwrap(), 500);
        // Old enough: the rest of the finished go, and nothing queued.
        assert_eq!(store.gc(200 * SEC, 100 * SEC, u64::MAX).unwrap(), 1000);
        assert_eq!(store.purge(None).unwrap(), 0);
        let left = store.load_channel("t", "c", 300 * SEC).unwrap().entries;
        assert_eq!(left.len(), 1500);
        assert!(left.iter().all(|(_, _, e)| e.seq % 2 == 1));
    }

    #[test]
    fn a_message_keeps_its_ordering_key_and_a_channel_says_what_was_in_flight() {
        let store = Store::in_memory().unwrap();
        let keyed = |key: Option<&str>| Description {
            ordering_key: key.map(str::to_string),
            ..Default::default()
        };
        store
            .insert(
                "t",
                &channels(&["c"]),
                &[
                    (keyed(Some("a")), Bytes::from_static(b"x")),
                    (keyed(None), Bytes::from_static(b"y")),
                ],
                SEC,
                None,
            )
            .unwrap();
        let mut entry = store.load_channel("t", "c", SEC).unwrap().entries[0]
            .2
            .clone();
        entry.attempts = 1;
        entry.n = 1;
        store.start_attempt("t", "c", &entry, 2 * SEC).unwrap();

        let loaded = store.load_channel("t", "c", 3 * SEC).unwrap();
        let keys: Vec<Option<&str>> = loaded
            .entries
            .iter()
            .map(|(_, _, e)| e.ordering_key.as_deref())
            .collect();
        assert_eq!(keys, [Some("a"), None]);
        assert_eq!(loaded.interrupted, HashSet::from([1]));
        let history = store.history(&HistoryQuery::default()).unwrap();
        assert_eq!(history[1].ordering_key.as_deref(), Some("a"));
        let detail = store.message(&format_id(1)).unwrap().unwrap();
        assert_eq!(detail.summary.ordering_key.as_deref(), Some("a"));
        assert_eq!(detail.body.as_ref(), b"x");
    }

    #[test]
    fn a_store_from_before_ordering_keys_is_opened_and_its_queued_messages_get_their_keys() {
        let dir = tempfile::tempdir().unwrap();
        {
            // The messages and deliveries tables as they were: a message
            // published with an ordering key that the store did not keep,
            // one acked, and one without a key.
            let conn = Connection::open(dir.path().join(DB_FILE)).unwrap();
            conn.execute_batch(
                "CREATE TABLE messages (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     topic TEXT NOT NULL,
                     key TEXT,
                     preview TEXT,
                     published_unix_ns INTEGER NOT NULL,
                     size INTEGER NOT NULL,
                     body BLOB NOT NULL
                 );
                 CREATE TABLE deliveries (
                     topic TEXT NOT NULL,
                     channel TEXT NOT NULL,
                     message INTEGER NOT NULL,
                     state INTEGER NOT NULL,
                     attempts INTEGER NOT NULL,
                     due_unix_ns INTEGER,
                     updated_unix_ns INTEGER NOT NULL,
                     PRIMARY KEY (topic, channel, message)
                 ) WITHOUT ROWID;
                 INSERT INTO messages (topic, published_unix_ns, size, body)
                     VALUES ('t', 1, 5, CAST('a:old' AS BLOB)),
                            ('t', 1, 6, CAST('b:done' AS BLOB)),
                            ('t', 1, 1, x'78');
                 INSERT INTO deliveries (topic, channel, message, state, attempts, updated_unix_ns)
                     VALUES ('t', 'c', 1, 0, 1, 1), ('t', 'c', 2, 4, 1, 1), ('t', 'c', 3, 0, 0, 1);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
        }
        // Its key read out of each body, as a host says it: `key:payload`.
        let describe: Describe = Arc::new(|body: &[u8]| Description {
            ordering_key: std::str::from_utf8(body)
                .ok()
                .and_then(|b| b.split_once(':'))
                .map(|(key, _)| key.to_string()),
            ..Default::default()
        });
        let store = Store::open(dir.path(), Some(&describe)).unwrap();
        let key = |seq| {
            store
                .message(&format_id(seq))
                .unwrap()
                .unwrap()
                .summary
                .ordering_key
        };
        // Of what the channels are not done with; the rest is history.
        assert_eq!(key(1).as_deref(), Some("a"));
        assert_eq!(key(2), None);
        assert_eq!(key(3), None);
        store
            .insert(
                "t",
                &channels(&["c"]),
                &[(
                    Description {
                        ordering_key: Some("a".into()),
                        ..Default::default()
                    },
                    Bytes::from_static(b"x"),
                )],
                SEC,
                None,
            )
            .unwrap();
        let loaded = store.load_channel("t", "c", SEC).unwrap();
        let keys: Vec<_> = loaded
            .entries
            .iter()
            .map(|(_, _, e)| (e.seq, e.ordering_key.as_deref()))
            .collect();
        assert_eq!(keys, [(1, Some("a")), (3, None), (4, Some("a"))]);
        drop(store);
        // Opened again, it has the column already.
        Store::open(dir.path(), None).unwrap();
    }

    #[test]
    fn a_store_on_disk_is_found_as_it_was_left() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::open(dir.path(), None).unwrap();
            store.register_channel("t", "c").unwrap();
            store.set_paused("t", Some("c"), true).unwrap();
            store
                .insert(
                    "t",
                    &channels(&["c"]),
                    &[(Description::default(), Bytes::from_static(b"x"))],
                    SEC,
                    None,
                )
                .unwrap();
        }
        let store = Store::open(dir.path(), None).unwrap();
        assert_eq!(
            store.channels().unwrap(),
            [("t".to_string(), "c".to_string())]
        );
        let loaded = store.load_channel("t", "c", SEC).unwrap();
        assert!(loaded.paused);
        assert_eq!(loaded.entries.len(), 1);
    }
}
