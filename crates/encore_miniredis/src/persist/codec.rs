//! How a key is laid out on disk.
//!
//! Each key is one record, under a disk key that starts with its database's,
//! so a database's keys are together and in order:
//!
//! ```text
//! 0x00  u32 BE number          key bytes    a database known by its number
//! 0x01  u32 BE length  name    key bytes    a database mounted by name
//! ```
//!
//! A mounted database is stored under its name, not the number it has on the
//! server: numbers are handed out as databases are mounted, and differ from
//! one server to the next (see [`Inner::mount`](crate::db::Inner::mount)).
//!
//! The record is the whole key — type, TTL and value — so writing a key back
//! is one put, whatever changed:
//!
//! ```text
//! u8   format version (1)
//! u8   type tag
//! u64  deadline, ms since the Unix epoch; u64::MAX for none
//! ...  value, by type
//! ```
//!
//! A deadline is kept as it is in memory, on the server's clock (see
//! [`Inner::now_ms`](crate::db::Inner::now_ms)), and a key or hash field read
//! back after it has passed is dropped: a key's TTL goes on elapsing while the
//! server is not running, as it would in Redis.
//!
//! Integers are little-endian; a string or byte string is a `u32` length and
//! its bytes; a collection is a `u32` count and its elements.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::db::RedisDB;
use crate::hll::HyperLogLog;
use crate::types::{
    KeyType, PendingEntry, SortedSet, Stream, StreamConsumer, StreamEntry, StreamGroup,
};

const FORMAT_VERSION: u8 = 1;
const NO_DEADLINE: u64 = u64::MAX;

const NUMBERED: u8 = 0x00;
const NAMED: u8 = 0x01;

/// A database, as the disk knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiskDb {
    /// One known by its number alone.
    Numbered(usize),
    /// One mounted by name.
    Named(String),
}

impl DiskDb {
    /// The start of the disk key of every key in the database.
    pub fn prefix(&self) -> Vec<u8> {
        match self {
            DiskDb::Numbered(idx) => {
                let mut out = vec![NUMBERED];
                out.extend_from_slice(&(*idx as u32).to_be_bytes());
                out
            }
            DiskDb::Named(name) => {
                let mut out = vec![NAMED];
                out.extend_from_slice(&(name.len() as u32).to_be_bytes());
                out.extend_from_slice(name.as_bytes());
                out
            }
        }
    }

    /// The start of the disk key of every key in a database known by number.
    pub fn numbered_prefix() -> Vec<u8> {
        vec![NUMBERED]
    }

    /// The disk key of `key` in the database.
    pub fn record_key(&self, key: &str) -> Vec<u8> {
        let mut out = self.prefix();
        out.extend_from_slice(key.as_bytes());
        out
    }
}

/// The database and key a disk key is of.
pub fn parse_record_key(raw: &[u8]) -> Result<(DiskDb, String), DecodeError> {
    let mut r = Reader(raw);
    let db = match r.u8()? {
        NUMBERED => DiskDb::Numbered(r.u32_be()? as usize),
        NAMED => {
            let len = r.u32_be()? as usize;
            let name = String::from_utf8(r.take(len)?.to_vec())
                .map_err(|_| DecodeError("database name is not valid UTF-8"))?;
            DiskDb::Named(name)
        }
        _ => return Err(DecodeError("unknown kind of database in record key")),
    };
    let key = String::from_utf8(r.0.to_vec())
        .map_err(|_| DecodeError("record key is not valid UTF-8"))?;
    Ok((db, key))
}

/// A key as it was when the snapshot was taken, to encode from once the
/// state is unlocked. Taking one costs a reference count per value, whatever
/// its size (see [`TrackedShared`](crate::tracked::TrackedShared)).
pub struct Snapshot {
    expiry: Option<i64>,
    value: Value,
}

enum Value {
    String(Arc<Vec<u8>>),
    Hash(
        Arc<HashMap<String, Vec<u8>>>,
        Option<Arc<HashMap<String, i64>>>,
    ),
    List(Arc<VecDeque<Vec<u8>>>),
    Set(Arc<HashSet<String>>),
    SortedSet(Arc<SortedSet>),
    Stream(Arc<Stream>),
    HyperLogLog(Arc<HyperLogLog>),
}

impl Snapshot {
    /// A snapshot of `key` in `db` as it is, if it exists.
    pub fn take(db: &RedisDB, key: &str) -> Option<Self> {
        let value = match *db.keys.get(key)? {
            KeyType::String => Value::String(db.string_keys.share(key)?),
            KeyType::Hash => Value::Hash(db.hash_keys.share(key)?, db.share_field_expiries(key)),
            KeyType::List => Value::List(db.list_keys.share(key)?),
            KeyType::Set => Value::Set(db.set_keys.share(key)?),
            KeyType::SortedSet => Value::SortedSet(db.sorted_set_keys.share(key)?),
            KeyType::Stream => Value::Stream(db.stream_keys.share(key)?),
            KeyType::HyperLogLog => Value::HyperLogLog(db.hll_keys.share(key)?),
        };
        Some(Snapshot {
            expiry: db.expiry(key),
            value,
        })
    }

    /// The record of the key.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.u8(FORMAT_VERSION);
        w.u8(type_tag(self.key_type()));
        w.u64(self.expiry.map_or(NO_DEADLINE, deadline));

        match &self.value {
            Value::String(value) => w.bytes(value),
            Value::Hash(hash, field_expiries) => {
                w.len(hash.len());
                for (field, value) in hash.iter() {
                    w.str(field);
                    w.bytes(value);
                    let expiry = field_expiries.as_ref().and_then(|fields| fields.get(field));
                    w.u64(expiry.map_or(NO_DEADLINE, |&when| deadline(when)));
                }
            }
            Value::List(list) => {
                w.len(list.len());
                for item in list.iter() {
                    w.bytes(item);
                }
            }
            Value::Set(set) => {
                w.len(set.len());
                for member in set.iter() {
                    w.str(member);
                }
            }
            Value::SortedSet(ss) => {
                w.len(ss.scores.len());
                for (member, score) in &ss.scores {
                    w.str(member);
                    w.u64(score.to_bits());
                }
            }
            Value::Stream(stream) => encode_stream(&mut w, stream),
            Value::HyperLogLog(hll) => w.bytes(hll.registers()),
        }
        w.0
    }

    fn key_type(&self) -> KeyType {
        match self.value {
            Value::String(_) => KeyType::String,
            Value::Hash(..) => KeyType::Hash,
            Value::List(_) => KeyType::List,
            Value::Set(_) => KeyType::Set,
            Value::SortedSet(_) => KeyType::SortedSet,
            Value::Stream(_) => KeyType::Stream,
            Value::HyperLogLog(_) => KeyType::HyperLogLog,
        }
    }
}

fn encode_stream(w: &mut Writer, stream: &Stream) {
    w.str(&stream.last_allocated_id);
    w.len(stream.entries.len());
    for entry in &stream.entries {
        w.str(&entry.id);
        w.len(entry.values.len());
        for value in &entry.values {
            w.str(value);
        }
    }
    w.len(stream.groups.len());
    for (name, group) in &stream.groups {
        w.str(name);
        w.str(&group.last_id);
        w.u8(group.entries_read_known as u8);
        w.len(group.pending.len());
        for pending in &group.pending {
            w.str(&pending.id);
            w.str(&pending.consumer);
            w.u64(pending.delivery_count as u64);
            w.u64(unix_ms(pending.last_delivery));
        }
        w.len(group.consumers.len());
        for (name, consumer) in &group.consumers {
            w.str(name);
            w.u64(consumer.num_pending as u64);
            w.u64(unix_ms(consumer.last_seen));
            w.u64(unix_ms(consumer.last_success));
        }
    }
}

/// What reading a record found.
pub enum Decoded {
    /// The key, put into the database.
    Stored,
    /// Nothing: the key's TTL ran out while it was on disk.
    Expired,
}

/// Puts the key `key` that `record` holds into `db`, unless it expired by
/// `now`.
pub fn decode_into(
    db: &mut RedisDB,
    key: &str,
    record: &[u8],
    now: SystemTime,
) -> Result<Decoded, DecodeError> {
    let now = crate::db::unix_ms(now);
    let mut r = Reader(record);
    if r.u8()? != FORMAT_VERSION {
        return Err(DecodeError("unknown record format version"));
    }
    let key_type = key_type(r.u8()?)?;
    let expiry = match r.u64()? {
        NO_DEADLINE => None,
        ms => match unexpired(now, ms) {
            Some(when) => Some(when),
            None => return Ok(Decoded::Expired),
        },
    };

    match key_type {
        KeyType::String => {
            db.string_keys.insert(key.to_owned(), r.bytes()?);
        }
        KeyType::Hash => {
            let n = r.len()?;
            let mut hash = HashMap::with_capacity(n);
            let mut field_expiries = HashMap::new();
            for _ in 0..n {
                let field = r.str()?;
                let value = r.bytes()?;
                match r.u64()? {
                    NO_DEADLINE => {}
                    ms => match unexpired(now, ms) {
                        Some(when) => {
                            field_expiries.insert(field.clone(), when);
                        }
                        None => continue,
                    },
                }
                hash.insert(field, value);
            }
            if hash.is_empty() {
                return Ok(Decoded::Expired);
            }
            db.hash_keys.insert(key.to_owned(), hash);
            if !field_expiries.is_empty() {
                db.set_field_expiries(key, field_expiries);
            }
        }
        KeyType::List => {
            let n = r.len()?;
            let mut list = VecDeque::with_capacity(n);
            for _ in 0..n {
                list.push_back(r.bytes()?);
            }
            db.list_keys.insert(key.to_owned(), list);
        }
        KeyType::Set => {
            let n = r.len()?;
            let mut set = HashSet::with_capacity(n);
            for _ in 0..n {
                set.insert(r.str()?);
            }
            db.set_keys.insert(key.to_owned(), set);
        }
        KeyType::SortedSet => {
            let n = r.len()?;
            let mut ss = SortedSet::new();
            for _ in 0..n {
                let member = r.str()?;
                ss.scores.insert(member, f64::from_bits(r.u64()?));
            }
            db.sorted_set_keys.insert(key.to_owned(), ss);
        }
        KeyType::Stream => {
            db.stream_keys
                .insert(key.to_owned(), decode_stream(&mut r)?);
        }
        KeyType::HyperLogLog => {
            let hll = HyperLogLog::from_registers(r.bytes()?)
                .ok_or(DecodeError("HyperLogLog has the wrong number of registers"))?;
            db.hll_keys.insert(key.to_owned(), hll);
        }
    }
    if !r.0.is_empty() {
        return Err(DecodeError("record has bytes past its value"));
    }

    db.keys.insert(key.to_owned(), key_type);
    if let Some(when) = expiry {
        db.set_expiry(key, when);
    }
    Ok(Decoded::Stored)
}

fn decode_stream(r: &mut Reader) -> Result<Stream, DecodeError> {
    let last_allocated_id = r.str()?;
    let mut entries = Vec::with_capacity(r.peek_len()?);
    for _ in 0..r.len()? {
        let id = r.str()?;
        let mut values = Vec::new();
        for _ in 0..r.len()? {
            values.push(r.str()?);
        }
        entries.push(StreamEntry { id, values });
    }
    let mut groups = HashMap::new();
    for _ in 0..r.len()? {
        let name = r.str()?;
        let last_id = r.str()?;
        let entries_read_known = r.u8()? != 0;
        let mut pending = Vec::new();
        for _ in 0..r.len()? {
            pending.push(PendingEntry {
                id: r.str()?,
                consumer: r.str()?,
                delivery_count: r.u64()? as i64,
                last_delivery: from_unix_ms(r.u64()?),
            });
        }
        let mut consumers = HashMap::new();
        for _ in 0..r.len()? {
            let name = r.str()?;
            consumers.insert(
                name,
                StreamConsumer {
                    num_pending: r.u64()? as i64,
                    last_seen: from_unix_ms(r.u64()?),
                    last_success: from_unix_ms(r.u64()?),
                },
            );
        }
        groups.insert(
            name,
            StreamGroup {
                last_id,
                pending,
                consumers,
                entries_read_known,
            },
        );
    }
    Ok(Stream {
        entries,
        groups,
        last_allocated_id,
    })
}

/// A record that could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodeError(pub &'static str);

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for DecodeError {}

fn type_tag(key_type: KeyType) -> u8 {
    match key_type {
        KeyType::String => 0,
        KeyType::Hash => 1,
        KeyType::List => 2,
        KeyType::Set => 3,
        KeyType::SortedSet => 4,
        KeyType::Stream => 5,
        KeyType::HyperLogLog => 6,
    }
}

fn key_type(tag: u8) -> Result<KeyType, DecodeError> {
    Ok(match tag {
        0 => KeyType::String,
        1 => KeyType::Hash,
        2 => KeyType::List,
        3 => KeyType::Set,
        4 => KeyType::SortedSet,
        5 => KeyType::Stream,
        6 => KeyType::HyperLogLog,
        _ => return Err(DecodeError("unknown key type")),
    })
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn from_unix_ms(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

/// The deadline `when`, in Unix milliseconds, as written. One before the
/// epoch has passed whenever it is read, as the epoch has.
fn deadline(when: i64) -> u64 {
    when.max(0) as u64
}

/// The deadline `ms`, if it has not passed by `now`. One past `i64::MAX`,
/// which a record from an older version can hold, never passes.
fn unexpired(now: i64, ms: u64) -> Option<i64> {
    let when = i64::try_from(ms).unwrap_or(i64::MAX);
    (when > now).then_some(when)
}

struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn len(&mut self, n: usize) {
        let n = u32::try_from(n).expect("a Redis value has fewer than 2^32 elements");
        self.0.extend_from_slice(&n.to_le_bytes());
    }

    fn bytes(&mut self, v: &[u8]) {
        self.len(v.len());
        self.0.extend_from_slice(v);
    }

    fn str(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], DecodeError> {
        if self.0.len() < n {
            return Err(DecodeError("record ends early"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn u32_be(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn len(&mut self) -> Result<usize, DecodeError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()) as usize)
    }

    /// The next length, without reading past it: to size a collection by.
    /// Capped by what the record could hold, so a corrupt one cannot make a
    /// huge allocation.
    fn peek_len(&self) -> Result<usize, DecodeError> {
        let n = Reader(self.0).len()?;
        Ok(n.min(self.0.len()))
    }

    fn bytes(&mut self) -> Result<Vec<u8>, DecodeError> {
        let n = self.len()?;
        Ok(self.take(n)?.to_vec())
    }

    fn str(&mut self) -> Result<String, DecodeError> {
        String::from_utf8(self.bytes()?).map_err(|_| DecodeError("string is not valid UTF-8"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(db: &RedisDB, key: &str) -> Option<Vec<u8>> {
        Snapshot::take(db, key).map(|snapshot| snapshot.encode())
    }

    #[test]
    fn a_snapshot_is_of_the_key_as_it_was() {
        let now = SystemTime::now();
        let mut db = RedisDB::new();
        db.list_rpush("l", &[b"a".to_vec()], now);
        let snapshot = Snapshot::take(&db, "l").unwrap();
        db.list_rpush("l", &[b"b".to_vec()], now);
        db.set_expiry("l", unix_ms(now) as i64 + 5_000);

        let mut out = RedisDB::new();
        decode_into(&mut out, "l", &snapshot.encode(), now).unwrap();
        assert_eq!(out.list_keys["l"], [b"a".to_vec()]);
        assert!(out.expiry("l").is_none());
    }

    #[test]
    fn a_deadline_past_i64_never_passes() {
        let now = crate::db::unix_ms(SystemTime::now());
        assert_eq!(unexpired(now, u64::MAX - 1), Some(i64::MAX));
        assert_eq!(unexpired(now, now as u64 - 1), None);
    }

    fn round_trip(db: &RedisDB, key: &str) -> RedisDB {
        let now = SystemTime::now();
        let record = encode(db, key).expect("key exists");
        let mut out = RedisDB::new();
        assert!(matches!(
            decode_into(&mut out, key, &record, now).unwrap(),
            Decoded::Stored
        ));
        out
    }

    #[test]
    fn every_type_round_trips() {
        let now = SystemTime::now();
        let mut db = RedisDB::new();
        db.string_set("s", b"value".to_vec(), now);
        db.hash_set("h", &[("f".into(), b"v".to_vec())], now);
        db.list_rpush("l", &[b"a".to_vec(), b"b".to_vec()], now);
        db.set_add("set", &["x".into(), "y".into()], now);
        db.sset_add("z", 1.5, "m", now);
        db.hll_add("hll", &["a", "b", "c"], now);
        let stream = db.stream_keys.entry("st".into()).or_default();
        stream.add("1-1", vec!["k".into(), "v".into()], 0).unwrap();
        stream.groups.insert(
            "g".into(),
            StreamGroup {
                last_id: "1-1".into(),
                pending: vec![PendingEntry {
                    id: "1-1".into(),
                    consumer: "c".into(),
                    delivery_count: 2,
                    last_delivery: from_unix_ms(1_000),
                }],
                consumers: HashMap::from([(
                    "c".into(),
                    StreamConsumer {
                        num_pending: 1,
                        last_seen: from_unix_ms(2_000),
                        last_success: from_unix_ms(3_000),
                    },
                )]),
                entries_read_known: true,
            },
        );
        db.keys.insert("st".into(), KeyType::Stream);

        assert_eq!(
            round_trip(&db, "s").string_get("s"),
            Some(&b"value".to_vec())
        );
        assert_eq!(
            round_trip(&db, "h").hash_get("h", "f"),
            Some(&b"v".to_vec())
        );
        assert_eq!(
            round_trip(&db, "l").list_keys["l"],
            [b"a".to_vec(), b"b".to_vec()]
        );
        assert_eq!(round_trip(&db, "set").set_members("set"), ["x", "y"]);
        assert_eq!(round_trip(&db, "z").sset_score("z", "m"), Some(1.5));
        assert_eq!(
            round_trip(&db, "hll").hll_keys["hll"].count(),
            db.hll_keys["hll"].count()
        );
        let st = round_trip(&db, "st");
        let (entries, group) = (
            &st.stream_keys["st"].entries,
            &st.stream_keys["st"].groups["g"],
        );
        assert_eq!(
            (entries[0].id.as_str(), &entries[0].values),
            ("1-1", &db.stream_keys["st"].entries[0].values)
        );
        assert_eq!(group.pending[0].delivery_count, 2);
        assert_eq!(group.consumers["c"].last_success, from_unix_ms(3_000));
        assert_eq!(
            st.stream_keys["st"].last_allocated_id,
            db.stream_keys["st"].last_allocated_id
        );
    }

    #[test]
    fn ttls_are_kept_as_deadlines() {
        let then = SystemTime::now();
        let then_ms = unix_ms(then) as i64;
        let mut db = RedisDB::new();
        db.hash_set(
            "h",
            &[
                ("short".into(), b"1".to_vec()),
                ("long".into(), b"2".to_vec()),
            ],
            then,
        );
        db.set_expiry("h", then_ms + 60_000);
        db.set_field_expiry("h", "short", then_ms + 5_000);
        let record = encode(&db, "h").unwrap();

        // Read back 10s later: the short field's TTL ran out while on disk,
        // and the key's deadline is where it was.
        let mut out = RedisDB::new();
        decode_into(&mut out, "h", &record, then + Duration::from_secs(10)).unwrap();
        assert_eq!(out.hash_fields("h"), ["long"]);
        assert_eq!(out.expiry("h"), Some(then_ms + 60_000));
        assert!(out.share_field_expiries("h").is_none());

        let mut out = RedisDB::new();
        let late = decode_into(&mut out, "h", &record, then + Duration::from_secs(61)).unwrap();
        assert!(matches!(late, Decoded::Expired));
        assert!(out.keys.is_empty());
    }

    #[test]
    fn record_keys_round_trip() {
        for db in [DiskDb::Numbered(3), DiskDb::Named("ledger".to_owned())] {
            let raw = db.record_key("user:1");
            assert!(raw.starts_with(&db.prefix()));
            assert_eq!(parse_record_key(&raw).unwrap(), (db, "user:1".to_owned()));
        }
    }

    #[test]
    fn a_databases_keys_are_together_and_no_others() {
        let numbered = |idx| DiskDb::Numbered(idx).record_key("z");
        assert!(numbered(0) < DiskDb::Numbered(1).record_key("a"));
        assert!(numbered(9).starts_with(&DiskDb::numbered_prefix()));

        // No name's prefix is the start of another's keys.
        let ab = DiskDb::Named("ab".to_owned());
        let a = DiskDb::Named("a".to_owned());
        assert!(!ab.record_key("x").starts_with(&a.prefix()));
        assert!(!a.record_key("bx").starts_with(&ab.prefix()));
        assert!(!a.record_key("x").starts_with(&DiskDb::numbered_prefix()));
    }

    #[test]
    fn a_truncated_record_is_an_error() {
        let now = SystemTime::now();
        let mut db = RedisDB::new();
        db.list_rpush("l", &[b"abc".to_vec()], now);
        let record = encode(&db, "l").unwrap();
        let err = decode_into(&mut RedisDB::new(), "l", &record[..record.len() - 1], now);
        assert_eq!(err.err(), Some(DecodeError("record ends early")));
    }
}
