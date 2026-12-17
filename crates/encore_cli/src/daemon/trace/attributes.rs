//! The attributes the telemetry store's records carry: which keys a window's
//! log records, spans or metric series have, and how often each value.
//!
//! Attributes are kept in the encoded records, not in columns of their own,
//! so listing them decodes each record in the window. A value is text as
//! filters match it (see [`attribute_text`](super::attribute_text)).

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};

use encore_migrate::rusqlite::{Connection, params};
use encore_telemetry::otlp::common::v1::KeyValueList;
use encore_telemetry::otlp::metrics::v1::{ResourceMetrics, ScopeMetrics};
use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};
use prost::Message;

use super::metrics::{SCOPE_NAME, SCOPE_VERSION};
use super::{SERVICE_NAME, TraceStore, TraceStoreError, attribute_text};

/// How many keys a page holds when the query does not say.
const DEFAULT_KEYS: usize = 50;

/// How many values of one key a page holds when the query does not say.
const DEFAULT_VALUES: usize = 100;

/// A key with at most this many values has each in a listing of keys.
pub const ALL_VALUES_UP_TO: usize = 10;

/// How many values a listing of keys holds of a key with more than
/// [`ALL_VALUES_UP_TO`]: the most frequent.
pub const VALUES_PER_KEY: usize = 5;

/// The families of keys spans' attributes have as one key each, by family
/// and that key's name: a header each.
const FAMILIES: [(&str, &str); 2] = [
    ("http.request.header", "http.request.header.*"),
    ("http.response.header", "http.response.header.*"),
];

/// Which records' attributes to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Log records: their own attributes, their resource's, which names
    /// only their service as `service.name`, and their scope's name as
    /// `otel.scope.name`.
    Logs,
    /// Spans: their own, their instrumentation scope's and their resource's.
    /// Each of [`FAMILIES`] is one key, `{family}.*`, carried by the spans
    /// carrying any of its keys, its values those keys: in a listing of
    /// keys unless its prefix is in the family, and as the key asked for.
    Spans,
    /// Metric series: their points', their resource's, and their scope's
    /// name and version as `otel.scope.name` and `otel.scope.version`.
    Metrics,
}

/// The records [`TraceStore::list_attributes`] and
/// [`TraceStore::get_attribute`] read, and which page of what they carry.
#[derive(Debug, Clone)]
pub struct AttributeQuery {
    /// Only this checkout's records, and for spans those of none. `None`
    /// reads every checkout sharing the database.
    pub workspace: Option<String>,
    pub signal: Signal,
    /// With [`Signal::Metrics`]: only this metric's series.
    pub metric: Option<String>,
    /// Only keys starting with this; of one key, values.
    pub prefix: Option<String>,
    /// Only records at or after this time: a log record's time, a span's
    /// start, a series' points'.
    pub since_unix_nanos: u64,
    /// At most this many keys, or values of one key; 0 for
    /// [`DEFAULT_KEYS`], or [`DEFAULT_VALUES`].
    pub limit: usize,
    /// Only those after this: a previous page's `next`.
    pub after: Option<AttributeCursor>,
}

/// Where an attribute is: whose it is of the record carrying it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AttributeScope {
    Log,
    /// A metric point's.
    Point,
    Resource,
    /// The instrumentation scope's.
    Scope,
    Span,
}

impl AttributeScope {
    pub fn as_str(self) -> &'static str {
        match self {
            AttributeScope::Log => "log",
            AttributeScope::Point => "point",
            AttributeScope::Resource => "resource",
            AttributeScope::Scope => "scope",
            AttributeScope::Span => "span",
        }
    }
}

/// A key the records carry.
#[derive(Debug, Clone, PartialEq)]
pub struct AttributeKeyRow {
    pub key: String,
    /// Whose it is of the records carrying it, sorted by name.
    pub scopes: Vec<AttributeScope>,
    /// How many records carry it, in any scope.
    pub count: u64,
    /// How many values it has.
    pub distinct: u64,
    /// Its values with how many records carry each, the most frequent
    /// first, then by value; a family's keys (see [`Signal::Spans`]).
    pub values: Vec<(String, u64)>,
}

/// A page of keys: the most carried first, then by key; each with its values
/// as [`sample`] cuts them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AttributePage {
    pub keys: Vec<AttributeKeyRow>,
    /// Where the next page starts; `None` on the last.
    pub next: Option<AttributeCursor>,
}

/// A page of one key's values, in its row.
#[derive(Debug, Clone, PartialEq)]
pub struct ValuePage {
    pub key: AttributeKeyRow,
    /// Where the next page starts; `None` on the last.
    pub next: Option<AttributeCursor>,
}

/// A position in a page's order: by count, the most first, then by name (a
/// key's, or a value). Records stored since do not move it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeCursor {
    pub count: u64,
    pub name: String,
}

impl AttributeCursor {
    /// Whether what `count` records carry, named `name`, comes after it.
    fn precedes(&self, count: u64, name: &str) -> bool {
        count < self.count || (count == self.count && name > self.name.as_str())
    }
}

impl std::fmt::Display for AttributeCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.count, hex::encode(&self.name))
    }
}

/// A cursor that is not one [`AttributeCursor`] wrote.
#[derive(Debug, PartialEq, thiserror::Error)]
#[error("invalid attribute cursor {0:?}")]
pub struct InvalidAttributeCursor(String);

impl std::str::FromStr for AttributeCursor {
    type Err = InvalidAttributeCursor;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidAttributeCursor(s.to_string());
        let (count, name) = s.split_once('-').ok_or_else(invalid)?;
        let count = count.parse().map_err(|_| invalid())?;
        let name = hex::decode(name).map_err(|_| invalid())?;
        let name = String::from_utf8(name).map_err(|_| invalid())?;
        Ok(AttributeCursor { count, name })
    }
}

/// Cuts `values`, the most frequent first, to what a listing of keys holds:
/// each of at most [`ALL_VALUES_UP_TO`], or the first [`VALUES_PER_KEY`].
pub fn sample<T>(values: &mut Vec<T>) {
    if values.len() > ALL_VALUES_UP_TO {
        values.truncate(VALUES_PER_KEY);
    }
}

impl TraceStore {
    /// The page of keys `query` asks for, of the records in its window.
    pub fn list_attributes(
        &self,
        query: &AttributeQuery,
    ) -> Result<AttributePage, TraceStoreError> {
        let mut keys: Vec<(String, KeyTally)> = self.tally(query, None)?.into_iter().collect();
        keys.sort_by(|a, b| b.1.records.cmp(&a.1.records).then_with(|| a.0.cmp(&b.0)));
        let (keys, next) = paged(keys, query, DEFAULT_KEYS, |(key, t)| {
            (t.records, key.as_str())
        });
        let keys = keys
            .into_iter()
            .map(|(key, tally)| {
                let mut row = tally.row(key, "");
                sample(&mut row.values);
                row
            })
            .collect();
        Ok(AttributePage { keys, next })
    }

    /// `key` with the page of its values `query` asks for, of the records in
    /// its window; counting none when none carries it.
    pub fn get_attribute(
        &self,
        query: &AttributeQuery,
        key: &str,
    ) -> Result<ValuePage, TraceStoreError> {
        let tally = self
            .tally(query, Some(key))?
            .remove(key)
            .unwrap_or_default();
        let prefix = query.prefix.as_deref().unwrap_or_default();
        let mut row = tally.row(key.to_string(), prefix);
        let (values, next) = paged(row.values, query, DEFAULT_VALUES, |(value, count)| {
            (*count, value.as_str())
        });
        row.values = values;
        Ok(ValuePage { key: row, next })
    }

    /// What the records in `query`'s window carry, by key: `key`, or the keys
    /// starting with its prefix.
    fn tally(
        &self,
        query: &AttributeQuery,
        key: Option<&str>,
    ) -> Result<HashMap<String, KeyTally>, TraceStoreError> {
        let conn = self.reader();
        let mut tally = Tally {
            query,
            key,
            record: 0,
            keys: HashMap::new(),
        };
        match query.signal {
            Signal::Logs => log_attributes(&conn, query, &mut tally)?,
            Signal::Spans => span_attributes(&conn, query, &mut tally)?,
            Signal::Metrics => series_attributes(&conn, query, &mut tally)?,
        }
        Ok(tally.keys)
    }
}

/// The rows of `rows`, sorted as [`AttributeCursor`] orders them by `at`,
/// after `query`'s cursor, at most its limit (`default` for none); and where
/// the next page starts if any are left.
fn paged<T>(
    rows: Vec<T>,
    query: &AttributeQuery,
    default: usize,
    at: impl Fn(&T) -> (u64, &str),
) -> (Vec<T>, Option<AttributeCursor>) {
    let limit = match query.limit {
        0 => default,
        n => n,
    };
    let start = match &query.after {
        Some(after) => rows.partition_point(|row| {
            let (count, name) = at(row);
            !after.precedes(count, name)
        }),
        None => 0,
    };
    let mut rows: Vec<T> = rows.into_iter().skip(start).collect();
    let next = (rows.len() > limit).then(|| {
        let (count, name) = at(&rows[limit - 1]);
        AttributeCursor {
            count,
            name: name.to_string(),
        }
    });
    rows.truncate(limit);
    (rows, next)
}

/// How often the records carry one key.
#[derive(Debug, Default)]
struct KeyTally {
    scopes: BTreeSet<AttributeScope>,
    /// How many records carry it.
    records: u64,
    /// The last record counted.
    last: u64,
    /// By value: how many records carry it, and the last counted.
    values: HashMap<String, (u64, u64)>,
}

impl KeyTally {
    /// As a row of `key`, its values those starting with `prefix`, sorted.
    fn row(self, key: String, prefix: &str) -> AttributeKeyRow {
        let distinct = self.values.len() as u64;
        let mut values: Vec<(String, u64)> = self
            .values
            .into_iter()
            .filter(|(value, _)| value.starts_with(prefix))
            .map(|(value, (count, _))| (value, count))
            .collect();
        values.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        AttributeKeyRow {
            key,
            scopes: self.scopes.into_iter().collect(),
            count: self.records,
            distinct,
            values,
        }
    }
}

/// The keys records carry, each record counting a key, and each of its
/// values, once whichever scopes carry it.
struct Tally<'a> {
    query: &'a AttributeQuery,
    /// The one key counted; `None` for those starting with the prefix.
    key: Option<&'a str>,
    /// The record being counted, from 1.
    record: u64,
    keys: HashMap<String, KeyTally>,
}

impl Tally<'_> {
    /// Starts counting the next record.
    fn next(&mut self) {
        self.record += 1;
    }

    /// Counts `pairs`, the record's attributes of `scope`.
    fn add(&mut self, scope: AttributeScope, pairs: &[(String, String)]) {
        for (key, value) in pairs {
            let (name, value) = match self.family(key) {
                Some(family) => (family, key.as_str()),
                None => (key.as_str(), value.as_str()),
            };
            let wanted = match self.key {
                Some(wanted) => name == wanted,
                None => name.starts_with(self.query.prefix.as_deref().unwrap_or_default()),
            };
            if !wanted {
                continue;
            }
            let record = self.record;
            let tally = self.keys.entry(name.to_string()).or_default();
            tally.scopes.insert(scope);
            if tally.last != record {
                tally.last = record;
                tally.records += 1;
            }
            let counted = tally.values.entry(value.to_string()).or_insert((0, 0));
            if counted.1 != record {
                *counted = (counted.0 + 1, record);
            }
        }
    }

    /// The family key that stands for `key`, if one does: of spans, in a
    /// listing of keys whose prefix is not in its family, and as the key
    /// asked for.
    fn family(&self, key: &str) -> Option<&'static str> {
        if self.query.signal != Signal::Spans {
            return None;
        }
        let (family, name) = FAMILIES.into_iter().find(|(family, _)| {
            key.strip_prefix(family)
                .is_some_and(|rest| rest.starts_with('.'))
        })?;
        let stands = match self.key {
            Some(wanted) => wanted == name,
            None => !self
                .query
                .prefix
                .as_deref()
                .unwrap_or_default()
                .starts_with(family),
        };
        stands.then_some(name)
    }
}

/// Counts the attributes of the log records in `query`'s window.
fn log_attributes(
    conn: &Connection,
    query: &AttributeQuery,
    tally: &mut Tally<'_>,
) -> Result<(), TraceStoreError> {
    let mut stmt = conn.prepare(
        "SELECT service, record, scope FROM logs
         WHERE (?1 IS NULL OR workspace = ?1) AND time_unix_nanos >= ?2",
    )?;
    let rows = stmt.query_map(
        params![query.workspace, query.since_unix_nanos as i64],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, String>(2)?,
            ))
        },
    )?;
    for row in rows {
        let (service, record, scope) = row?;
        tally.next();
        if !service.is_empty() {
            tally.add(AttributeScope::Resource, &[(SERVICE_NAME.into(), service)]);
        }
        if !scope.is_empty() {
            tally.add(AttributeScope::Scope, &[(SCOPE_NAME.into(), scope)]);
        }
        tally.add(
            AttributeScope::Log,
            &super::attribute_text(&super::logs::record_attributes(&record)),
        );
    }
    Ok(())
}

/// Counts the attributes of the spans that start in `query`'s window.
fn span_attributes(
    conn: &Connection,
    query: &AttributeQuery,
    tally: &mut Tally<'_>,
) -> Result<(), TraceStoreError> {
    let mut stmt = conn.prepare(
        "SELECT s.span, r.id, r.resource, r.scope
         FROM spans s JOIN resources r ON r.id = s.resource_id
         WHERE (?1 IS NULL OR s.workspace = ?1 OR s.workspace = '')
           AND s.start_unix_nanos >= ?2",
    )?;
    let rows = stmt.query_map(
        params![query.workspace, query.since_unix_nanos as i64],
        |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            ))
        },
    )?;
    // Each resource row's attributes and its scope's, decoded once.
    type Origin = (Vec<(String, String)>, Vec<(String, String)>);
    let mut origins: HashMap<i64, Origin> = HashMap::new();
    for row in rows {
        let (span, id, resource, scope) = row?;
        if let Entry::Vacant(entry) = origins.entry(id) {
            let resource = ResourceSpans::decode(resource.as_slice())?.resource;
            let scope = ScopeSpans::decode(scope.as_slice())?.scope;
            let origin = (
                attribute_text(resource.as_ref().map_or(&[], |r| &r.attributes)),
                attribute_text(scope.as_ref().map_or(&[], |s| &s.attributes)),
            );
            entry.insert(origin);
        }
        let (resource, scope) = &origins[&id];
        let span = Span::decode(span.as_slice())?;
        tally.next();
        tally.add(AttributeScope::Resource, resource);
        tally.add(AttributeScope::Scope, scope);
        tally.add(AttributeScope::Span, &attribute_text(&span.attributes));
    }
    Ok(())
}

/// Counts the attributes of the metric series with points in `query`'s
/// window, of its metric if it names one.
fn series_attributes(
    conn: &Connection,
    query: &AttributeQuery,
    tally: &mut Tally<'_>,
) -> Result<(), TraceStoreError> {
    let mut stmt = conn.prepare(
        "SELECT m.id, m.resource, m.scope, s.attributes
         FROM metric_series s JOIN metrics m ON m.id = s.metric_id
         WHERE (?1 IS NULL OR m.workspace = ?1)
           AND (?2 IS NULL OR m.name = ?2)
           AND EXISTS (SELECT 1 FROM metric_points p
                       WHERE p.metric_id = s.metric_id AND p.attributes = s.attributes
                         AND p.time_unix_nanos >= ?3)",
    )?;
    let rows = stmt.query_map(
        params![query.workspace, query.metric, query.since_unix_nanos as i64],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, Vec<u8>>(3)?,
            ))
        },
    )?;
    type Stream = (Vec<(String, String)>, Vec<(String, String)>);
    let mut streams: HashMap<i64, Stream> = HashMap::new();
    for row in rows {
        let (id, resource, scope, attributes) = row?;
        if let Entry::Vacant(entry) = streams.entry(id) {
            let resource = ResourceMetrics::decode(resource.as_slice())?.resource;
            let scope = ScopeMetrics::decode(scope.as_slice())?.scope;
            let scope = scope.map_or_else(Vec::new, |scope| {
                [(SCOPE_NAME, scope.name), (SCOPE_VERSION, scope.version)]
                    .into_iter()
                    .filter(|(_, value)| !value.is_empty())
                    .map(|(key, value)| (key.to_string(), value))
                    .collect()
            });
            let stream = (
                attribute_text(resource.as_ref().map_or(&[], |r| &r.attributes)),
                scope,
            );
            entry.insert(stream);
        }
        let (resource, scope) = &streams[&id];
        let points = KeyValueList::decode(attributes.as_slice())?;
        tally.next();
        tally.add(AttributeScope::Resource, resource);
        tally.add(AttributeScope::Scope, scope);
        tally.add(AttributeScope::Point, &attribute_text(&points.values));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use encore_telemetry::otlp::collector::metrics::v1::ExportMetricsServiceRequest;
    use encore_telemetry::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
    use encore_telemetry::otlp::items::{Item, Origin, SpanItem};
    use encore_telemetry::otlp::logs::v1::LogRecord;
    use encore_telemetry::otlp::metrics::v1::{
        Gauge, Metric, NumberDataPoint, metric, number_data_point,
    };
    use encore_telemetry::otlp::resource::v1::Resource;

    use super::*;
    use crate::daemon::trace::NewLog;
    use crate::daemon::trace::logs::now_nanos;

    fn kv(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.into())),
            }),
        }
    }

    fn kvs(pairs: &[(&str, &str)]) -> Vec<KeyValue> {
        pairs.iter().map(|(k, v)| kv(k, v)).collect()
    }

    fn line(workspace: &str, service: &str, attributes: &[(&str, &str)]) -> NewLog {
        NewLog {
            workspace: workspace.into(),
            time_unix_nanos: now_nanos(),
            service: service.into(),
            record: LogRecord {
                attributes: kvs(attributes),
                ..Default::default()
            }
            .encode_to_vec(),
            ..Default::default()
        }
    }

    fn query(signal: Signal) -> AttributeQuery {
        AttributeQuery {
            workspace: Some("default".into()),
            signal,
            metric: None,
            prefix: None,
            since_unix_nanos: 0,
            limit: 0,
            after: None,
        }
    }

    /// `row` as `scopes key count/distinct: value×count, …`.
    fn row_shown(row: &AttributeKeyRow) -> String {
        let scopes: Vec<&str> = row.scopes.iter().map(|s| s.as_str()).collect();
        let values: Vec<String> = row.values.iter().map(|(v, n)| format!("{v}×{n}")).collect();
        format!(
            "{} {} {}/{}: {}",
            scopes.join("+"),
            row.key,
            row.count,
            row.distinct,
            values.join(", ")
        )
    }

    /// `page`'s keys as [`row_shown`] writes them.
    fn shown(page: &AttributePage) -> Vec<String> {
        page.keys.iter().map(row_shown).collect()
    }

    #[tokio::test]
    async fn a_logs_attributes_are_its_records_and_its_services() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .append_logs(&[
                line("default", "orders", &[("order.id", "7"), ("tier", "gold")]),
                line("default", "orders", &[("order.id", "8")]),
                line("default", "users", &[("order.id", "7")]),
                // Another checkout's.
                line("feature", "users", &[("secret", "x")]),
                // Before the window.
                NewLog {
                    time_unix_nanos: now_nanos() - 120_000_000_000,
                    ..line("default", "users", &[("old", "x")])
                },
            ])
            .unwrap();
        let since = now_nanos() - 60_000_000_000;
        let page = store
            .list_attributes(&AttributeQuery {
                since_unix_nanos: since,
                ..query(Signal::Logs)
            })
            .unwrap();
        assert_eq!(
            shown(&page),
            [
                "log order.id 3/2: 7×2, 8×1",
                "resource service.name 3/2: orders×2, users×1",
                "log tier 1/1: gold×1",
            ]
        );
        assert_eq!(page.next, None);

        // Keys by a prefix.
        let page = store
            .list_attributes(&AttributeQuery {
                prefix: Some("o".into()),
                ..query(Signal::Logs)
            })
            .unwrap();
        assert_eq!(
            shown(&page),
            ["log order.id 3/2: 7×2, 8×1", "log old 1/1: x×1"]
        );

        // One key, its values by a prefix.
        let page = store
            .get_attribute(
                &AttributeQuery {
                    prefix: Some("8".into()),
                    ..query(Signal::Logs)
                },
                "order.id",
            )
            .unwrap();
        assert_eq!(row_shown(&page.key), "log order.id 3/2: 8×1");
        assert_eq!(page.next, None);

        // A key none carries.
        let page = store.get_attribute(&query(Signal::Logs), "nope").unwrap();
        assert_eq!(row_shown(&page.key), " nope 0/0: ");
    }

    #[tokio::test]
    async fn a_lines_logger_is_its_scopes_name() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .append_logs(&[
                NewLog {
                    scope: "billing".into(),
                    ..line("default", "", &[])
                },
                line("default", "", &[]),
            ])
            .unwrap();
        let page = store.list_attributes(&query(Signal::Logs)).unwrap();
        assert_eq!(shown(&page), ["scope otel.scope.name 1/1: billing×1"]);
    }

    #[tokio::test]
    async fn a_key_in_several_scopes_is_one_counting_each_record_once() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .append_logs(&[
                // Its service as its own attribute too: one record, one value.
                line("default", "orders", &[("service.name", "orders")]),
                line("default", "orders", &[("service.name", "users")]),
                line("default", "", &[("service.name", "users")]),
            ])
            .unwrap();
        let page = store.list_attributes(&query(Signal::Logs)).unwrap();
        assert_eq!(
            shown(&page),
            ["log+resource service.name 3/2: orders×2, users×2"]
        );
    }

    #[tokio::test]
    async fn a_key_has_each_of_ten_values_or_the_five_most_frequent() {
        let store = TraceStore::in_memory().await.unwrap();
        let mut rows = Vec::new();
        for i in 0..10 {
            rows.push(line("default", "", &[("ten", &i.to_string())]));
        }
        for i in 0..11 {
            for _ in 0..=i {
                rows.push(line("default", "", &[("eleven", &format!("{i:02}"))]));
            }
        }
        store.append_logs(&rows).unwrap();
        let page = store.list_attributes(&query(Signal::Logs)).unwrap();
        let eleven = &page.keys[0];
        assert_eq!((eleven.key.as_str(), eleven.distinct), ("eleven", 11));
        let values: Vec<&str> = eleven.values.iter().map(|(v, _)| v.as_str()).collect();
        assert_eq!(values, ["10", "09", "08", "07", "06"]);
        let ten = &page.keys[1];
        assert_eq!((ten.key.as_str(), ten.distinct), ("ten", 10));
        assert_eq!(ten.values.len(), 10);
        // Of one key, each.
        let page = store.get_attribute(&query(Signal::Logs), "eleven").unwrap();
        assert_eq!(page.key.values.len(), 11);
    }

    #[tokio::test]
    async fn every_record_in_the_window_is_read() {
        let store = TraceStore::in_memory().await.unwrap();
        let rows: Vec<NewLog> = (0..1_000)
            .map(|_| line("default", "", &[("k", "v")]))
            .collect();
        store.append_logs(&rows).unwrap();
        let page = store.list_attributes(&query(Signal::Logs)).unwrap();
        assert_eq!(shown(&page), ["log k 1000/1: v×1000"]);
    }

    #[tokio::test]
    async fn keys_and_values_come_a_page_at_a_time() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .append_logs(&[
                line("default", "", &[("a", "1"), ("b", "1"), ("c", "1")]),
                line("default", "", &[("a", "2"), ("c", "2")]),
                line("default", "", &[("c", "3"), ("d", "3")]),
            ])
            .unwrap();
        let mut keys = Vec::new();
        let mut after = None;
        loop {
            let page = store
                .list_attributes(&AttributeQuery {
                    limit: 1,
                    after: after.clone(),
                    ..query(Signal::Logs)
                })
                .unwrap();
            assert_eq!(page.keys.len(), 1);
            keys.push(page.keys[0].key.clone());
            // A cursor reads as it is written.
            after = page.next.map(|next| next.to_string().parse().unwrap());
            if after.is_none() {
                break;
            }
        }
        assert_eq!(keys, ["c", "a", "b", "d"]);

        let page = store
            .get_attribute(
                &AttributeQuery {
                    limit: 2,
                    ..query(Signal::Logs)
                },
                "c",
            )
            .unwrap();
        assert_eq!(row_shown(&page.key), "log c 3/3: 1×1, 2×1");
        let page = store
            .get_attribute(
                &AttributeQuery {
                    limit: 2,
                    after: page.next,
                    ..query(Signal::Logs)
                },
                "c",
            )
            .unwrap();
        assert_eq!(row_shown(&page.key), "log c 3/3: 3×1");
        assert_eq!(page.next, None);
    }

    #[test]
    fn a_cursor_not_written_is_invalid() {
        for s in ["", "3", "x-61", "3-zz", "3-ff"] {
            assert!(s.parse::<AttributeCursor>().is_err(), "{s}");
        }
        let cursor = AttributeCursor {
            count: 3,
            name: "a-b".into(),
        };
        assert_eq!(cursor.to_string().parse(), Ok(cursor));
    }

    #[tokio::test]
    async fn a_spans_attributes_are_its_own_its_scopes_and_its_resources() {
        let store = TraceStore::in_memory().await.unwrap();
        let origin = Arc::new(Origin::new(
            Some(Resource {
                attributes: kvs(&[("service.name", "orders")]),
                ..Default::default()
            }),
            String::new(),
            Some(InstrumentationScope {
                name: "shop".into(),
                attributes: kvs(&[("tier", "front")]),
                ..Default::default()
            }),
            String::new(),
        ));
        let span = |id: u8, route: &str| {
            let span = encore_telemetry::otlp::trace::v1::Span {
                trace_id: vec![1; 16],
                span_id: vec![id; 8],
                parent_span_id: if id == 1 { Vec::new() } else { vec![1; 8] },
                name: "span".into(),
                start_time_unix_nano: now_nanos(),
                end_time_unix_nano: now_nanos() + 1,
                attributes: kvs(&[("http.route", route)]),
                ..Default::default()
            };
            Item::Span(SpanItem::new(origin.clone(), span).unwrap())
        };
        store
            .insert_for("default", &[span(1, "/orders"), span(2, "/charge")])
            .unwrap();
        let page = store.list_attributes(&query(Signal::Spans)).unwrap();
        assert_eq!(
            shown(&page),
            [
                "span http.route 2/2: /charge×1, /orders×1",
                "resource service.name 2/1: orders×2",
                "scope tier 2/1: front×2",
            ]
        );
    }

    #[tokio::test]
    async fn a_spans_headers_are_one_key_unless_asked_for() {
        let store = TraceStore::in_memory().await.unwrap();
        let origin = Arc::new(Origin::new(None, String::new(), None, String::new()));
        let span = |id: u8, attributes: &[(&str, &str)]| {
            let span = encore_telemetry::otlp::trace::v1::Span {
                trace_id: vec![1; 16],
                span_id: vec![id; 8],
                name: "span".into(),
                start_time_unix_nano: now_nanos(),
                end_time_unix_nano: now_nanos() + 1,
                attributes: kvs(attributes),
                ..Default::default()
            };
            Item::Span(SpanItem::new(origin.clone(), span).unwrap())
        };
        store
            .insert_for(
                "default",
                &[
                    span(
                        1,
                        &[
                            ("http.request.header.accept", "*/*"),
                            ("http.request.header.host", "a"),
                            ("http.response.header.server", "x"),
                        ],
                    ),
                    span(2, &[("http.request.header.accept", "*/*")]),
                    span(3, &[("http.route", "/a")]),
                ],
            )
            .unwrap();
        // Each family once, counted by the spans carrying any, its keys as
        // its values.
        let page = store.list_attributes(&query(Signal::Spans)).unwrap();
        assert_eq!(
            shown(&page),
            [
                "span http.request.header.* 2/2: http.request.header.accept×2, \
                 http.request.header.host×1",
                "span http.response.header.* 1/1: http.response.header.server×1",
                "span http.route 1/1: /a×1",
            ]
        );
        let family = store
            .get_attribute(&query(Signal::Spans), "http.request.header.*")
            .unwrap();
        assert_eq!(row_shown(&family.key), shown(&page)[0]);
        // Asked for by prefix or key: each key.
        let page = store
            .list_attributes(&AttributeQuery {
                prefix: Some("http.request.header".into()),
                ..query(Signal::Spans)
            })
            .unwrap();
        assert_eq!(
            shown(&page),
            [
                "span http.request.header.accept 2/1: */*×2",
                "span http.request.header.host 1/1: a×1",
            ]
        );
        let page = store
            .get_attribute(&query(Signal::Spans), "http.response.header.server")
            .unwrap();
        assert_eq!(
            row_shown(&page.key),
            "span http.response.header.server 1/1: x×1"
        );
    }

    #[tokio::test]
    async fn a_series_attributes_are_its_points_its_scopes_and_its_resources() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let gauge = |name: &str, points: &[&[(&str, &str)]]| Metric {
            name: name.into(),
            data: Some(metric::Data::Gauge(Gauge {
                data_points: points
                    .iter()
                    .map(|attributes| NumberDataPoint {
                        attributes: kvs(attributes),
                        time_unix_nano: now,
                        value: Some(number_data_point::Value::AsDouble(1.0)),
                        ..Default::default()
                    })
                    .collect(),
            })),
            ..Default::default()
        };
        let request = ExportMetricsServiceRequest {
            resource_metrics: vec![encore_telemetry::otlp::metrics::v1::ResourceMetrics {
                resource: Some(Resource {
                    attributes: kvs(&[("service.name", "orders")]),
                    ..Default::default()
                }),
                scope_metrics: vec![encore_telemetry::otlp::metrics::v1::ScopeMetrics {
                    scope: Some(InstrumentationScope {
                        name: "shop".into(),
                        ..Default::default()
                    }),
                    metrics: vec![
                        gauge("depth", &[&[("queue", "a")], &[("queue", "b")]]),
                        gauge("lag", &[&[("partition", "0")]]),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        store.insert_metrics("default", &request).unwrap();
        let page = store
            .list_attributes(&AttributeQuery {
                metric: Some("depth".into()),
                ..query(Signal::Metrics)
            })
            .unwrap();
        assert_eq!(
            shown(&page),
            [
                "scope otel.scope.name 2/1: shop×2",
                "point queue 2/2: a×1, b×1",
                "resource service.name 2/1: orders×2",
            ]
        );
        let all = store.list_attributes(&query(Signal::Metrics)).unwrap();
        assert!(shown(&all).contains(&"point partition 1/1: 0×1".to_string()));
        // Points before the window are no series of it.
        let later = store
            .list_attributes(&AttributeQuery {
                since_unix_nanos: now + 1,
                ..query(Signal::Metrics)
            })
            .unwrap();
        assert!(later.keys.is_empty());
    }
}
