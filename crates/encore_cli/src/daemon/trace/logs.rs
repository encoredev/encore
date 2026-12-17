//! Log records in the telemetry store: the lines services logged and the
//! events the daemon observed, as OTLP `LogRecord`s.
//!
//! The store does not know what a record means — that is the hub's codec (see
//! [`crate::daemon::workspace::codec`]). It keeps the encoded record beside the
//! handful of columns queries filter on, numbers each one, and prunes by age
//! and by size.

use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use encore_migrate::rusqlite::{Row, params_from_iter, types::Value};
use encore_telemetry::otlp::common::v1::KeyValue;

use super::{TraceStore, TraceStoreError};

/// How long a log record is kept.
const KEEP_NANOS: u64 = 7 * 24 * 60 * 60 * 1_000_000_000;

/// How much the database may hold before the oldest log records go, whatever
/// their age. The file itself does not shrink: SQLite reuses the freed pages.
const KEEP_BYTES: u64 = 500 * 1024 * 1024;

/// Prune after this many appends.
const GC_EVERY_APPENDS: u64 = 512;

/// A log record to store.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NewLog {
    /// The checkout the record is from (its worktree name).
    pub workspace: String,
    pub time_unix_nanos: u64,
    /// The OTLP severity number; 0 when the record has none.
    pub severity: i32,
    /// What kind of daemon event this is (`encore.unit.state`); empty for a
    /// line a service logged.
    pub event_name: String,
    /// The service or unit the record concerns, or empty.
    pub service: String,
    pub trace_id: Option<Vec<u8>>,
    pub span_id: Option<Vec<u8>>,
    /// The entry the record belongs to (`req/4f2a91c0`), or empty.
    pub entry: String,
    /// The line, or a one-line summary of the event. What text search reads.
    pub body: String,
    /// A line's instrumentation scope name: its logger's; empty for none.
    pub scope: String,
    /// The encoded OTLP `LogRecord`.
    pub record: Vec<u8>,
}

/// A stored log record.
#[derive(Debug, Clone, PartialEq)]
pub struct LogRow {
    /// Its place in everything the app has done; a cursor.
    pub seq: u64,
    pub workspace: String,
    pub time_unix_nanos: u64,
    pub severity: i32,
    pub event_name: String,
    pub service: String,
    pub trace_id: Option<Vec<u8>>,
    pub span_id: Option<Vec<u8>>,
    pub entry: String,
    pub body: String,
    pub scope: String,
    pub record: Vec<u8>,
}

/// Which log records to read. Every filter that is set must hold.
#[derive(Debug, Clone, Default)]
pub struct LogQuery {
    /// Only records from this checkout. `None` reads every checkout sharing
    /// the database.
    pub workspace: Option<String>,
    /// Only records after this sequence number: what a follower passes.
    pub after: Option<u64>,
    /// Only records before this sequence number: what paging back passes.
    pub before: Option<u64>,
    /// Only records at or after this time.
    pub since_unix_nanos: Option<u64>,
    /// Only records of this entry.
    pub entry: Option<String>,
    /// Only records carrying this trace id, and the other records of the
    /// entries those are in: a request's end, which carries none.
    pub trace_id: Option<Vec<u8>>,
    /// Only records concerning this service.
    pub service: Option<String>,
    /// Only daemon events with one of these names.
    pub events: Vec<String>,
    /// Only lines services wrote (structured or not), no daemon events.
    pub lines_only: bool,
    /// Only records at least this severe (an OTLP severity number).
    pub min_severity: i32,
    /// Only records whose text contains this, whatever the case.
    pub text: Option<String>,
    /// Only records with each of these attributes, valued as text (see
    /// [`attribute_text`](super::attribute_text)): their own, their
    /// resource's, which names only their service as `service.name`, or
    /// their scope's name as `otel.scope.name`. Read by
    /// decoding each record, at most [`MAX_SCANNED`] of them.
    pub attributes: Vec<(String, String)>,
    /// At most this many; 0 for no limit.
    pub limit: u32,
    /// Newest first. Otherwise oldest first, the order to follow in.
    pub newest_first: bool,
}

/// What [`TraceStore::scan_logs`] read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogScan {
    pub rows: Vec<LogRow>,
    /// The last record read when an attribute filter stopped at
    /// [`MAX_SCANNED`] records: where to read on from.
    pub cut: Option<u64>,
}

/// How many records a query with an attribute filter reads at most (fewer
/// in tests, to reach it).
pub const MAX_SCANNED: usize = if cfg!(test) { 50 } else { 100_000 };

/// Batch sizes for attribute searches. Even a single-result query gets
/// room for a few misses before another trip to SQLite.
const MIN_SCAN_PAGE: u32 = 16;
const SCAN_PAGE: u32 = 500;

/// The event name of raw output, which a query for lines includes although it
/// is stored as an event.
pub(crate) const OUTPUT_EVENT: &str = "encore.output";

/// Now, in nanoseconds since the Unix epoch.
pub(crate) fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default()
}

impl TraceStore {
    /// Stores log records, numbering them in order. Returns the last number
    /// used, or the current cursor when there was nothing to store.
    pub fn append_logs(&self, rows: &[NewLog]) -> Result<u64, TraceStoreError> {
        if rows.is_empty() {
            return Ok(self.cursor());
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let first = self.take_seq(&tx, rows.len() as u64)?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO logs (seq, workspace, time_unix_nanos, severity, event_name,
                                   service, trace_id, span_id, entry, body, record, scope)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?;
            for (i, row) in rows.iter().enumerate() {
                stmt.execute(encore_migrate::rusqlite::params![
                    (first + i as u64) as i64,
                    row.workspace,
                    row.time_unix_nanos as i64,
                    row.severity,
                    row.event_name,
                    row.service,
                    row.trace_id,
                    row.span_id,
                    row.entry,
                    row.body,
                    row.record,
                    row.scope,
                ])?;
            }
        }
        tx.commit()?;
        self.publish();
        drop(conn);

        if self
            .inner
            .batches
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(GC_EVERY_APPENDS)
        {
            self.gc_logs()?;
        }
        Ok(first + rows.len() as u64 - 1)
    }

    /// Reads the log records that match `query`.
    pub fn query_logs(&self, query: &LogQuery) -> Result<Vec<LogRow>, TraceStoreError> {
        Ok(self.scan_logs(query)?.rows)
    }

    /// Reads the log records that match `query`, and where an attribute
    /// filter stopped reading if it stopped early.
    pub fn scan_logs(&self, query: &LogQuery) -> Result<LogScan, TraceStoreError> {
        if query.attributes.is_empty() {
            return Ok(LogScan {
                rows: self.select_logs(query)?,
                cut: None,
            });
        }
        let mut page = LogQuery {
            attributes: Vec::new(),
            // Avoid copying a full page when the first few rows match.
            limit: match query.limit {
                0 => SCAN_PAGE,
                limit => limit.clamp(MIN_SCAN_PAGE, SCAN_PAGE),
            },
            ..query.clone()
        };
        let mut scan = LogScan::default();
        let mut scanned = 0;
        loop {
            let rows = self.select_logs(&page)?;
            let read = rows.len();
            for row in rows {
                scanned += 1;
                let seq = row.seq;
                if has_attributes(&row, &query.attributes) {
                    scan.rows.push(row);
                    if query.limit > 0 && scan.rows.len() >= query.limit as usize {
                        return Ok(scan);
                    }
                }
                if scanned >= MAX_SCANNED {
                    scan.cut = Some(seq);
                    return Ok(scan);
                }
                match query.newest_first {
                    true => page.before = Some(seq),
                    false => page.after = Some(seq),
                }
            }
            if read < page.limit as usize {
                return Ok(scan);
            }
            // Double the batch for sparse matches, up to the usual page
            // size. Release the reader before decoding each batch.
            page.limit = (page.limit * 2)
                .min(SCAN_PAGE)
                .min((MAX_SCANNED - scanned) as u32);
        }
    }

    /// Reads the log records that match `query` but for its attributes.
    fn select_logs(&self, query: &LogQuery) -> Result<Vec<LogRow>, TraceStoreError> {
        let (sql, args) = select_sql(query);
        let conn = self.reader();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(args), log_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The oldest log record still kept, or `None` when there are none. A
    /// cursor older than this has lost what came between.
    pub fn first_log_seq(&self) -> Result<Option<u64>, TraceStoreError> {
        let conn = self.reader();
        let first: Option<i64> =
            conn.query_row("SELECT MIN(seq) FROM logs", [], |row| row.get(0))?;
        Ok(first.map(|seq| seq as u64))
    }

    /// Discards the checkout `workspace`'s log records, traces, with their
    /// payload events and cache calls, and metric points. Another checkout that
    /// shares the infra namespace shares the database, and keeps its own; so do traces of no checkout,
    /// stored before traces were told apart, which nobody can say are this
    /// one's. The sequence is left where it is: a cursor taken before still
    /// means "everything after here".
    pub fn clear(&self, workspace: &str) -> Result<(), TraceStoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM logs WHERE workspace = ?1", [workspace])?;
        tx.execute(
            "DELETE FROM spans WHERE trace_id IN
                 (SELECT trace_id FROM trace_summaries WHERE workspace = ?1)",
            [workspace],
        )?;
        tx.execute(
            "DELETE FROM payload_events WHERE trace_id IN
                 (SELECT trace_id FROM trace_summaries WHERE workspace = ?1)",
            [workspace],
        )?;
        tx.execute(
            "DELETE FROM cache_calls WHERE trace_id IN
                 (SELECT trace_id FROM trace_summaries WHERE workspace = ?1)",
            [workspace],
        )?;
        tx.execute(
            "DELETE FROM trace_summaries WHERE workspace = ?1",
            [workspace],
        )?;
        tx.execute(
            "DELETE FROM metric_exemplars WHERE point_id IN
                 (SELECT p.id FROM metric_points p JOIN metrics m ON m.id = p.metric_id
                  WHERE m.workspace = ?1)",
            [workspace],
        )?;
        tx.execute(
            "DELETE FROM metric_points WHERE metric_id IN
                 (SELECT id FROM metrics WHERE workspace = ?1)",
            [workspace],
        )?;
        tx.execute(
            "DELETE FROM metric_series WHERE metric_id IN
                 (SELECT id FROM metrics WHERE workspace = ?1)",
            [workspace],
        )?;
        tx.execute("DELETE FROM metrics WHERE workspace = ?1", [workspace])?;
        // What described only spans and payload events that are gone.
        super::delete_unused_resources(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Deletes log records past their age, and the oldest tenth of them while
    /// the database is over its size.
    pub fn gc_logs(&self) -> Result<(), TraceStoreError> {
        let conn = self.conn();
        let cutoff = now_nanos().saturating_sub(KEEP_NANOS);
        conn.execute(
            "DELETE FROM logs WHERE time_unix_nanos < ?1",
            encore_migrate::rusqlite::params![cutoff as i64],
        )?;
        let pragma = |name: &str| -> Result<u64, TraceStoreError> {
            let value: i64 = conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))?;
            Ok(value as u64)
        };
        let used =
            pragma("page_count")?.saturating_sub(pragma("freelist_count")?) * pragma("page_size")?;
        if used > KEEP_BYTES {
            conn.execute(
                "DELETE FROM logs
                 WHERE seq < (SELECT MIN(seq) + (MAX(seq) - MIN(seq)) / 10 + 1 FROM logs)",
                [],
            )?;
        }
        Ok(())
    }
}

/// The statement reading the log records that match `query` but for its
/// attributes, and its arguments.
fn select_sql(query: &LogQuery) -> (String, Vec<Value>) {
    let mut sql = String::from(
        "SELECT seq, workspace, time_unix_nanos, severity, event_name, service, trace_id,
                span_id, entry, body, record, scope
         FROM logs WHERE 1",
    );
    let mut args: Vec<Value> = Vec::new();
    let mut arg = |sql: &mut String, clause: &str, value: Value| {
        args.push(value);
        sql.push_str(&format!(
            " AND {}",
            clause.replace('?', &format!("?{}", args.len()))
        ));
    };
    if let Some(workspace) = &query.workspace {
        arg(&mut sql, "workspace = ?", Value::Text(workspace.clone()));
    }
    if let Some(after) = query.after {
        arg(&mut sql, "seq > ?", Value::Integer(after as i64));
    }
    if let Some(before) = query.before {
        arg(&mut sql, "seq < ?", Value::Integer(before as i64));
    }
    if let Some(since) = query.since_unix_nanos {
        arg(
            &mut sql,
            "time_unix_nanos >= ?",
            Value::Integer(since as i64),
        );
    }
    if let Some(entry) = &query.entry {
        // SQLite needs the partial index predicate spelled out. A bound
        // parameter alone doesn't establish that the entry is nonempty.
        // Keep reads after a cursor on the sequence key: a live request's
        // tail is usually just the last few rows.
        if !entry.is_empty() && query.after.unwrap_or(0) == 0 {
            sql.push_str(" AND entry != ''");
        }
        arg(&mut sql, "entry = ?", Value::Text(entry.clone()));
    }
    if let Some(trace_id) = &query.trace_id {
        // Each side of the OR is read through its index: `entry != ''` is
        // the condition of `logs_entry`.
        arg(
            &mut sql,
            "(trace_id = ? OR (entry != '' AND entry IN (
                 SELECT t.entry FROM logs t WHERE t.trace_id = ? AND t.entry != ''
             )))",
            Value::Blob(trace_id.clone()),
        );
    }
    if let Some(service) = &query.service {
        arg(&mut sql, "service = ?", Value::Text(service.clone()));
    }
    if query.min_severity > 0 {
        arg(
            &mut sql,
            "severity >= ?",
            Value::Integer(query.min_severity as i64),
        );
    }
    if let Some(text) = &query.text {
        arg(
            &mut sql,
            "instr(lower(body), lower(?)) > 0",
            Value::Text(text.clone()),
        );
    }
    if query.lines_only {
        arg(
            &mut sql,
            "event_name IN ('', ?)",
            Value::Text(OUTPUT_EVENT.to_string()),
        );
    }
    if !query.events.is_empty() {
        // A single event can use logs_event in sequence order. For several
        // names that index would require sorting the combined results.
        // Leave entry and trace lookups on their more specific indexes.
        if let [event] = query.events.as_slice()
            && !event.is_empty()
            && query.entry.is_none()
            && query.trace_id.is_none()
        {
            sql.push_str(" AND event_name != ''");
        }
        let marks: Vec<String> = query
            .events
            .iter()
            .map(|name| {
                args.push(Value::Text(name.clone()));
                format!("?{}", args.len())
            })
            .collect();
        sql.push_str(&format!(" AND event_name IN ({})", marks.join(", ")));
    }
    sql.push_str(if query.newest_first {
        " ORDER BY seq DESC"
    } else {
        " ORDER BY seq"
    });
    if query.limit > 0 {
        sql.push_str(&format!(" LIMIT {}", query.limit));
    }
    (sql, args)
}

/// Whether `row` has each of `wanted` (see [`line_has`]). A record that does
/// not decode has none of its own.
fn has_attributes(row: &LogRow, wanted: &[(String, String)]) -> bool {
    let own = record_attributes(&row.record);
    wanted
        .iter()
        .all(|(key, value)| line_has(&row.service, &row.scope, &own, key, value))
}

/// Whether a line of `service`, logged in `scope`, whose record's attributes
/// are `own`, has the attribute `key` valued `value`: one of `own`, its
/// service as `service.name`, or its scope's name as `otel.scope.name`.
pub(super) fn line_has(
    service: &str,
    scope: &str,
    own: &[KeyValue],
    key: &str,
    value: &str,
) -> bool {
    let is = |field: &str| !field.is_empty() && field == value;
    (key == super::SERVICE_NAME && is(service))
        || (key == super::metrics::SCOPE_NAME && is(scope))
        || own.iter().filter(|kv| kv.key == key).any(|kv| {
            kv.value
                .as_ref()
                .map(super::metrics::text)
                .unwrap_or_default()
                == value
        })
}

/// Decode the record once, leaving the values in their native form until
/// a key matches. An undecodable record has no attributes of its own.
pub(super) fn record_attributes(record: &[u8]) -> Vec<KeyValue> {
    use prost::Message as _;
    encore_telemetry::otlp::logs::v1::LogRecord::decode(record)
        .map(|record| record.attributes)
        .unwrap_or_default()
}

fn log_row(row: &Row<'_>) -> encore_migrate::rusqlite::Result<LogRow> {
    Ok(LogRow {
        seq: row.get::<_, i64>(0)? as u64,
        workspace: row.get(1)?,
        time_unix_nanos: row.get::<_, i64>(2)? as u64,
        severity: row.get(3)?,
        event_name: row.get(4)?,
        service: row.get(5)?,
        trace_id: row.get(6)?,
        span_id: row.get(7)?,
        entry: row.get(8)?,
        body: row.get(9)?,
        scope: row.get(11)?,
        record: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_telemetry::otlp::common::v1::{AnyValue, KeyValue, any_value};

    fn line(service: &str, body: &str) -> NewLog {
        NewLog {
            time_unix_nanos: now_nanos(),
            severity: 9,
            service: service.into(),
            body: body.into(),
            record: body.as_bytes().to_vec(),
            ..Default::default()
        }
    }

    fn event(name: &str, entry: &str) -> NewLog {
        NewLog {
            time_unix_nanos: now_nanos(),
            event_name: name.into(),
            entry: entry.into(),
            ..Default::default()
        }
    }

    fn bodies(rows: &[LogRow]) -> Vec<&str> {
        rows.iter().map(|r| r.body.as_str()).collect()
    }

    #[tokio::test]
    async fn records_are_numbered_in_the_order_they_are_stored() {
        let store = TraceStore::in_memory().await.unwrap();
        assert_eq!(store.cursor(), 0);
        let last = store
            .append_logs(&[line("users", "one"), line("users", "two")])
            .unwrap();
        assert_eq!(last, 2);
        assert_eq!(store.cursor(), 2);
        let last = store.append_logs(&[line("orders", "three")]).unwrap();
        assert_eq!(last, 3);

        let all = store.query_logs(&LogQuery::default()).unwrap();
        assert_eq!(bodies(&all), ["one", "two", "three"]);
        assert_eq!(all.iter().map(|r| r.seq).collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[tokio::test]
    async fn a_cursor_picks_up_where_it_left_off() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .append_logs(&[line("a", "one"), line("a", "two")])
            .unwrap();
        let cursor = store.cursor();
        store.append_logs(&[line("a", "three")]).unwrap();

        let after = store
            .query_logs(&LogQuery {
                after: Some(cursor),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(bodies(&after), ["three"]);

        // Paging back from a cursor reads the newest first.
        let before = store
            .query_logs(&LogQuery {
                before: Some(cursor + 1),
                newest_first: true,
                limit: 1,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(bodies(&before), ["two"]);
    }

    #[tokio::test]
    async fn filters_narrow_what_is_read() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .append_logs(&[
                line("users", "Signed In"),
                NewLog {
                    severity: 17,
                    trace_id: Some(vec![7; 16]),
                    ..line("orders", "charge failed")
                },
                event("encore.request.start", "req/07070707"),
                NewLog {
                    body: "listening".into(),
                    service: "orders".into(),
                    ..event(OUTPUT_EVENT, "")
                },
            ])
            .unwrap();

        let q = |query: LogQuery| store.query_logs(&query).unwrap();
        let by_service = q(LogQuery {
            service: Some("orders".into()),
            ..Default::default()
        });
        assert_eq!(bodies(&by_service), ["charge failed", "listening"]);

        let errors = q(LogQuery {
            min_severity: 17,
            ..Default::default()
        });
        assert_eq!(bodies(&errors), ["charge failed"]);

        let by_trace = q(LogQuery {
            trace_id: Some(vec![7; 16]),
            ..Default::default()
        });
        assert_eq!(bodies(&by_trace), ["charge failed"]);

        let by_entry = q(LogQuery {
            entry: Some("req/07070707".into()),
            ..Default::default()
        });
        assert_eq!(by_entry.len(), 1);
        assert_eq!(by_entry[0].event_name, "encore.request.start");

        // Text search ignores case.
        let by_text = q(LogQuery {
            text: Some("signed in".into()),
            ..Default::default()
        });
        assert_eq!(bodies(&by_text), ["Signed In"]);

        // Raw output is a line too, though it is stored as an event.
        let lines = q(LogQuery {
            lines_only: true,
            ..Default::default()
        });
        assert_eq!(bodies(&lines), ["Signed In", "charge failed", "listening"]);

        let events = q(LogQuery {
            events: vec!["encore.request.start".into()],
            ..Default::default()
        });
        assert_eq!(events.len(), 1);

        // Empty values match records outside the partial indexes.
        let ungrouped = q(LogQuery {
            entry: Some(String::new()),
            ..Default::default()
        });
        assert_eq!(
            bodies(&ungrouped),
            ["Signed In", "charge failed", "listening"]
        );
        let lines = q(LogQuery {
            events: vec![String::new()],
            ..Default::default()
        });
        assert_eq!(bodies(&lines), ["Signed In", "charge failed"]);
    }

    #[tokio::test]
    async fn a_trace_picks_its_records_and_the_rest_of_their_entries() {
        let store = TraceStore::in_memory().await.unwrap();
        let traced = |record: NewLog| NewLog {
            trace_id: Some(vec![7; 16]),
            ..record
        };
        store
            .append_logs(&[
                traced(event("encore.request.start", "req/07070707")),
                traced(NewLog {
                    entry: "req/07070707".into(),
                    ..line("orders", "charging")
                }),
                // An end names no trace.
                event("encore.request.end", "req/07070707"),
                event("encore.request.start", "req/08080808"),
                line("orders", "idle"),
            ])
            .unwrap();
        let by_trace = store
            .query_logs(&LogQuery {
                trace_id: Some(vec![7; 16]),
                ..Default::default()
            })
            .unwrap();
        let picked: Vec<_> = by_trace
            .iter()
            .map(|r| (r.event_name.as_str(), r.body.as_str()))
            .collect();
        assert_eq!(
            picked,
            [
                ("encore.request.start", ""),
                ("", "charging"),
                ("encore.request.end", "")
            ]
        );
    }

    fn query_plan(store: &TraceStore, query: &LogQuery) -> Vec<String> {
        let (sql, args) = select_sql(query);
        let conn = store.reader();
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map(params_from_iter(args), |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[tokio::test]
    async fn entries_and_single_events_use_their_partial_indexes_in_order() {
        let store = TraceStore::in_memory().await.unwrap();
        for newest_first in [false, true] {
            let mut query = LogQuery {
                workspace: Some("main".into()),
                newest_first,
                limit: 1,
                ..Default::default()
            };
            let check = |query: &LogQuery, index: &str| {
                let plan = query_plan(&store, query);
                assert!(plan.iter().any(|step| step.contains(index)), "{plan:#?}");
                assert!(
                    !plan.iter().any(|step| step.contains("TEMP B-TREE")),
                    "{plan:#?}"
                );
            };
            query.entry = Some("job/42".into());
            check(&query, "logs_entry");

            query.entry = None;
            query.events.push("encore.run.start".into());
            check(&query, "logs_event");
        }
    }

    #[tokio::test]
    async fn a_trace_is_read_through_its_indexes() {
        let store = TraceStore::in_memory().await.unwrap();
        for newest_first in [false, true] {
            let mut query = LogQuery {
                trace_id: Some(vec![7; 16]),
                newest_first,
                limit: 10,
                ..Default::default()
            };
            for events in [vec![], vec!["encore.request.start".into()]] {
                query.events = events;
                let plan = query_plan(&store, &query);
                assert!(
                    !plan
                        .iter()
                        .any(|step| step.starts_with("SCAN") || step.contains("logs_event")),
                    "{newest_first}: {plan:#?}"
                );
            }
        }
    }

    /// A line whose record has `attributes`.
    fn attributed(service: &str, body: &str, attributes: Vec<(&str, AnyValue)>) -> NewLog {
        use prost::Message as _;
        let record = encore_telemetry::otlp::logs::v1::LogRecord {
            attributes: attributes
                .into_iter()
                .map(|(key, value)| KeyValue {
                    key: key.into(),
                    value: Some(value),
                })
                .collect(),
            ..Default::default()
        };
        NewLog {
            record: record.encode_to_vec(),
            ..line(service, body)
        }
    }

    fn string(s: &str) -> AnyValue {
        AnyValue {
            value: Some(any_value::Value::StringValue(s.into())),
        }
    }

    #[tokio::test]
    async fn attributes_pick_records_by_their_own_and_their_services() {
        let store = TraceStore::in_memory().await.unwrap();
        let int = AnyValue {
            value: Some(any_value::Value::IntValue(2)),
        };
        store
            .append_logs(&[
                attributed("orders", "paid", vec![("order.id", string("7"))]),
                attributed("orders", "retried", vec![("attempt", int)]),
                attributed("users", "signed in", vec![("order.id", string("7"))]),
                // A record that does not decode has none.
                line("orders", "undecodable"),
            ])
            .unwrap();
        let q = |attributes: &[(&str, &str)], newest_first, limit| -> Vec<String> {
            let query = LogQuery {
                attributes: attributes
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                newest_first,
                limit,
                ..Default::default()
            };
            let rows = store.query_logs(&query).unwrap();
            rows.into_iter().map(|r| r.body).collect()
        };
        assert_eq!(q(&[("order.id", "7")], false, 0), ["paid", "signed in"]);
        assert!(q(&[("order.id", "8")], false, 0).is_empty(), "exact");
        // Anything but a string is valued as JSON.
        assert_eq!(q(&[("attempt", "2")], false, 0), ["retried"]);
        // A record's resource names its service.
        assert_eq!(
            q(&[("order.id", "7"), ("service.name", "orders")], false, 0),
            ["paid"]
        );
        assert_eq!(q(&[("order.id", "7")], true, 1), ["signed in"]);
    }

    #[tokio::test]
    async fn attribute_matches_cross_pages_in_both_directions() {
        let store = TraceStore::in_memory().await.unwrap();
        let step = MIN_SCAN_PAGE as usize + 1;
        let mut rows = vec![line("users", "other"); 2 * step + 1];
        for (i, body) in ["first", "middle", "last"].into_iter().enumerate() {
            rows[i * step] = attributed(
                "users",
                body,
                vec![("k", string("other")), ("k", string("wanted"))],
            );
        }
        store.append_logs(&rows).unwrap();

        for (newest_first, expected) in [(false, ["first", "middle"]), (true, ["last", "middle"])] {
            let query = LogQuery {
                newest_first,
                limit: 2,
                attributes: vec![
                    ("k".into(), "wanted".into()),
                    ("service.name".into(), "users".into()),
                ],
                ..Default::default()
            };
            let scan = store.scan_logs(&query).unwrap();
            assert_eq!(bodies(&scan.rows), expected);
            assert_eq!(scan.cut, None);
        }
    }

    #[tokio::test]
    async fn a_lines_logger_is_its_scopes_name() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .append_logs(&[
                NewLog {
                    scope: "users".into(),
                    ..line("orders", "named")
                },
                line("orders", "unnamed"),
            ])
            .unwrap();
        let named = store
            .query_logs(&LogQuery {
                attributes: vec![("otel.scope.name".into(), "users".into())],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(bodies(&named), ["named"]);
        assert_eq!(named[0].scope, "users");
    }

    #[tokio::test]
    async fn an_attribute_filter_stops_reading_where_it_says() {
        let store = TraceStore::in_memory().await.unwrap();
        let mut rows: Vec<NewLog> = (0..MAX_SCANNED + 10)
            .map(|i| line("a", &format!("line {i}")))
            .collect();
        rows.push(attributed("a", "found", vec![("k", string("v"))]));
        store.append_logs(&rows).unwrap();
        let query = LogQuery {
            attributes: vec![("k".into(), "v".into())],
            limit: 1,
            ..Default::default()
        };
        let scan = store.scan_logs(&query).unwrap();
        assert!(scan.rows.is_empty());
        assert_eq!(scan.cut, Some(MAX_SCANNED as u64));
        // Read on from where it stopped.
        let scan = store
            .scan_logs(&LogQuery {
                after: scan.cut,
                ..query
            })
            .unwrap();
        assert_eq!(scan.cut, None);
        assert_eq!(scan.rows.len(), 1);
        assert_eq!(scan.rows[0].body, "found");
    }

    #[tokio::test]
    async fn checkouts_sharing_a_database_read_their_own_records() {
        let store = TraceStore::in_memory().await.unwrap();
        let from = |workspace: &str, body: &str| NewLog {
            workspace: workspace.into(),
            ..line("a", body)
        };
        store
            .append_logs(&[from("default", "one"), from("feature", "two")])
            .unwrap();
        let own = store
            .query_logs(&LogQuery {
                workspace: Some("feature".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(bodies(&own), ["two"]);
        assert_eq!(store.query_logs(&LogQuery::default()).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn spans_and_logs_count_on_one_sequence() {
        use encore_telemetry::otlp::items::{Item, Origin, SpanItem};
        use encore_telemetry::otlp::trace::v1::Span;
        use std::sync::Arc;

        let store = TraceStore::in_memory().await.unwrap();
        store.append_logs(&[line("a", "one")]).unwrap();
        let origin = Arc::new(Origin::new(None, String::new(), None, String::new()));
        let span = Span {
            trace_id: vec![1; 16],
            span_id: vec![1; 8],
            name: "root".into(),
            start_time_unix_nano: 1,
            end_time_unix_nano: 2,
            ..Default::default()
        };
        store
            .insert(&[Item::Span(SpanItem::new(origin, span).unwrap())])
            .unwrap();
        assert_eq!(store.cursor(), 2);
        // The next log continues after the span.
        assert_eq!(store.append_logs(&[line("a", "two")]).unwrap(), 3);
    }

    #[tokio::test]
    async fn two_handles_on_one_file_are_one_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traces.db");
        let a = TraceStore::open(&path).await.unwrap();
        let b = TraceStore::open(&path).await.unwrap();
        let mut follower = b.subscribe();

        a.append_logs(&[line("a", "one")]).unwrap();
        // What one handle writes, a follower of the other hears of…
        assert!(follower.has_changed().unwrap());
        assert_eq!(*follower.borrow_and_update(), 1);
        // …and the other counts on from.
        assert_eq!(b.append_logs(&[line("a", "two")]).unwrap(), 2);
        assert_eq!(a.query_logs(&LogQuery::default()).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn the_counter_survives_losing_its_newest_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traces.db");
        {
            let store = TraceStore::open(&path).await.unwrap();
            store
                .append_logs(&[line("a", "one"), line("a", "two")])
                .unwrap();
            store.conn().execute("DELETE FROM logs", []).unwrap();
        }
        // Reopened with nothing left to count from, it does not start over.
        let store = TraceStore::open(&path).await.unwrap();
        assert_eq!(store.cursor(), 2);
        assert_eq!(store.append_logs(&[line("a", "three")]).unwrap(), 3);
    }

    #[tokio::test]
    async fn old_records_are_pruned() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .append_logs(&[
                NewLog {
                    time_unix_nanos: now_nanos() - KEEP_NANOS - 1_000_000_000,
                    ..line("a", "ancient")
                },
                line("a", "recent"),
            ])
            .unwrap();
        store.gc_logs().unwrap();
        let left = store.query_logs(&LogQuery::default()).unwrap();
        assert_eq!(bodies(&left), ["recent"]);
        assert_eq!(store.first_log_seq().unwrap(), Some(2));
    }
}
