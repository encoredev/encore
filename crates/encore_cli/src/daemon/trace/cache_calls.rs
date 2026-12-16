//! The calls an app's code makes on its caches, as the telemetry store keeps
//! them: one row per `encore.cache.operation` span, beside the span, so that
//! they can be listed — what was read and written, and whether it hit — without
//! decoding every span.
//!
//! A row is written as its span is stored and goes with its trace. What
//! request made a call, and which service, is the span's trace's and the
//! span's resource's: a call is read joined with them.

use encore_migrate::rusqlite::{Transaction, params};
use encore_telemetry::otlp::common::v1::any_value;
use encore_telemetry::otlp::items::{SpanId, SpanItem, TraceId};
use encore_telemetry::otlp::trace::v1::Span;

use super::{TraceStore, TraceStoreError};

/// How many calls a page holds when the caller does not say, and at most.
const DEFAULT_PAGE: u32 = 200;
const MAX_PAGE: u32 = 1000;

/// A cache call, as listed.
#[derive(Debug, Clone, PartialEq)]
pub struct CacheCallRow {
    /// Its place in everything the store holds; a cursor.
    pub seq: u64,
    pub trace_id: TraceId,
    pub span_id: SpanId,
    pub start_unix_nanos: u64,
    /// The declared name of the database the call was made on, as its span
    /// records it; empty if its runtime recorded none.
    pub database: String,
    /// As the runtime names it: "get", "set", "increment", …
    pub operation: String,
    /// As the client sent it, with its database's prefix; empty if the call
    /// named none, or its runtime recorded no keys. Of several, the first.
    pub key: String,
    /// Every key the call was made on, in order; empty as `key` is.
    pub keys: Vec<String>,
    /// "ok", "miss", "conflict" or "error".
    pub result: String,
    /// The service whose code made the call.
    pub service: String,
    /// The request it was made in, as its trace is named ("POST /orders"),
    /// and the route a gateway matched it to; empty while its trace has no
    /// root yet.
    pub request: String,
    pub route: String,
}

/// Which calls to list.
#[derive(Debug, Clone, Copy, Default)]
pub struct CacheCallQuery<'a> {
    /// Only those of this checkout and those of none; `None` for every one.
    pub workspace: Option<&'a str>,
    /// Only those stored after this cursor, oldest first; `None` for the
    /// newest, still oldest first.
    pub after: Option<u64>,
    /// At most this many; 0 for the default.
    pub limit: u32,
}

/// A cache call, as its span records it.
struct Call {
    database: String,
    operation: String,
    keys: Vec<String>,
    result: String,
}

/// The cache call `span` records; `None` for any other span.
fn cache_call(span: &Span) -> Option<Call> {
    let value = |key: &str| {
        span.attributes
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref()?.value.as_ref())
    };
    let text = |key: &str| match value(key)? {
        any_value::Value::StringValue(s) => Some(s.clone()),
        _ => None,
    };
    let operation = text(encore_telemetry::semconv::attr::ENCORE_CACHE_OPERATION)?;
    // An array of every key; a single string from runtimes that recorded only
    // the first; nothing from those that don't record keys.
    let keys = match value(encore_telemetry::semconv::attr::ENCORE_CACHE_KEY) {
        Some(any_value::Value::ArrayValue(array)) => array
            .values
            .iter()
            .filter_map(|v| match v.value.as_ref()? {
                any_value::Value::StringValue(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        Some(any_value::Value::StringValue(s)) => vec![s.clone()],
        _ => Vec::new(),
    };
    Some(Call {
        database: text(encore_telemetry::semconv::attr::ENCORE_CACHE_DATABASE).unwrap_or_default(),
        operation,
        keys,
        result: text(encore_telemetry::semconv::attr::ENCORE_CACHE_RESULT).unwrap_or_default(),
    })
}

/// Records `item`'s cache call, if it is a cache call's span.
pub(super) fn record(
    tx: &Transaction<'_>,
    item: &SpanItem,
    seq: u64,
    workspace: &str,
) -> Result<(), TraceStoreError> {
    let Some(call) = cache_call(&item.span) else {
        return Ok(());
    };
    let key = call.keys.first().cloned().unwrap_or_default();
    let keys = if call.keys.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&call.keys).unwrap_or_default()
    };
    tx.prepare_cached(
        "INSERT INTO cache_calls (trace_id, span_id, seq, workspace, start_unix_nanos,
                                  database, operation, key, keys, result)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (trace_id, span_id) DO NOTHING",
    )?
    .execute(params![
        item.trace_id.0.as_slice(),
        item.span_id.0.as_slice(),
        seq as i64,
        workspace,
        item.span.start_time_unix_nano as i64,
        call.database,
        call.operation,
        key,
        keys,
        call.result,
    ])?;
    Ok(())
}

impl TraceStore {
    /// The cache calls `query` asks for, oldest first.
    pub fn cache_calls(
        &self,
        query: &CacheCallQuery<'_>,
    ) -> Result<Vec<CacheCallRow>, TraceStoreError> {
        let limit = match query.limit {
            0 => DEFAULT_PAGE,
            n => n.min(MAX_PAGE),
        };
        let conn = self.reader();
        // Seek past the cursor and read in page order. Sequences start at
        // one, so zero includes every call on the newest page.
        let order = if query.after.is_some() { "ASC" } else { "DESC" };
        // SQLite can merge two ordered scans of cache_calls_workspace_seq
        // and stop at the limit. An IN list sorts all matching calls. A
        // query for the empty workspace must only read its calls once.
        let source = if query.workspace.is_some() {
            "(SELECT * FROM cache_calls WHERE workspace = ?1
              UNION ALL
              SELECT * FROM cache_calls WHERE workspace = '' AND ?1 <> '')"
        } else {
            "cache_calls"
        };
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT c.seq, c.trace_id, c.span_id, c.start_unix_nanos, c.operation, c.key,
                    c.result, COALESCE(r.service_name, ''),
                    COALESCE(t.root_name, ''), COALESCE(t.route, ''), c.keys,
                    c.database
             FROM {source} c
             LEFT JOIN spans s ON s.trace_id = c.trace_id AND s.span_id = c.span_id
             LEFT JOIN resources r ON r.id = s.resource_id
             LEFT JOIN trace_summaries t ON t.trace_id = c.trace_id
             WHERE c.seq > ?2
             ORDER BY c.seq {order}
             LIMIT ?3"
        ))?;
        let rows = stmt.query_map(
            params![
                query.workspace,
                query.after.unwrap_or_default() as i64,
                limit
            ],
            |row| {
                let trace_id: Vec<u8> = row.get(1)?;
                let span_id: Vec<u8> = row.get(2)?;
                Ok((
                    trace_id,
                    span_id,
                    CacheCallRow {
                        seq: row.get::<_, i64>(0)? as u64,
                        trace_id: TraceId([0; 16]),
                        span_id: SpanId([0; 8]),
                        start_unix_nanos: row.get::<_, i64>(3)? as u64,
                        database: row.get(11)?,
                        operation: row.get(4)?,
                        key: row.get(5)?,
                        keys: {
                            let keys: String = row.get(10)?;
                            serde_json::from_str(&keys).unwrap_or_default()
                        },
                        result: row.get(6)?,
                        service: row.get(7)?,
                        request: row.get(8)?,
                        route: row.get(9)?,
                    },
                ))
            },
        )?;
        let mut calls = Vec::new();
        for row in rows {
            let (trace_id, span_id, mut call) = row?;
            let (Some(trace_id), Some(span_id)) =
                (TraceId::from_slice(&trace_id), SpanId::from_slice(&span_id))
            else {
                continue;
            };
            call.trace_id = trace_id;
            call.span_id = span_id;
            calls.push(call);
        }
        // The newest page was read backwards. Return every page oldest first.
        if query.after.is_none() {
            calls.reverse();
        }
        Ok(calls)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use encore_telemetry::otlp::common::v1::{AnyValue, KeyValue};
    use encore_telemetry::otlp::items::{Item, Origin};
    use encore_telemetry::otlp::resource::v1::Resource;
    use encore_telemetry::otlp::trace::v1::span::SpanKind;

    use super::*;

    fn origin(service: &str) -> Arc<Origin> {
        Arc::new(Origin::new(
            Some(Resource {
                attributes: vec![attr("service.name", service)],
                ..Default::default()
            }),
            String::new(),
            None,
            String::new(),
        ))
    }

    fn attr(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.into())),
            }),
        }
    }

    /// A span of trace `trace`: its root, a request, without `parent`.
    fn span(
        origin: &Arc<Origin>,
        trace: u8,
        id: u8,
        parent: u8,
        name: &str,
        attrs: Vec<KeyValue>,
    ) -> Item {
        let span = Span {
            trace_id: vec![trace; 16],
            span_id: vec![id; 8],
            parent_span_id: if parent == 0 {
                Vec::new()
            } else {
                vec![parent; 8]
            },
            name: name.into(),
            kind: if parent == 0 {
                SpanKind::Server
            } else {
                SpanKind::Client
            } as i32,
            start_time_unix_nano: 100 + id as u64,
            end_time_unix_nano: 200,
            attributes: attrs,
            ..Default::default()
        };
        Item::Span(SpanItem::new(origin.clone(), span).expect("valid ids"))
    }

    fn call(origin: &Arc<Origin>, trace: u8, id: u8, op: &str, key: &str, result: &str) -> Item {
        span(
            origin,
            trace,
            id,
            1,
            op,
            vec![
                attr(encore_telemetry::semconv::attr::ENCORE_CACHE_OPERATION, op),
                attr(encore_telemetry::semconv::attr::ENCORE_CACHE_KEY, key),
                attr(encore_telemetry::semconv::attr::ENCORE_CACHE_RESULT, result),
            ],
        )
    }

    /// `encore.cache.key` as runtimes record it now: every key, as an array.
    fn keys_attr(keys: &[&str]) -> KeyValue {
        use encore_telemetry::otlp::common::v1::ArrayValue;
        KeyValue {
            key: encore_telemetry::semconv::attr::ENCORE_CACHE_KEY.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::ArrayValue(ArrayValue {
                    values: keys
                        .iter()
                        .map(|k| AnyValue {
                            value: Some(any_value::Value::StringValue(k.to_string())),
                        })
                        .collect(),
                })),
            }),
        }
    }

    fn ops(calls: &[CacheCallRow]) -> Vec<(&str, &str, &str)> {
        calls
            .iter()
            .map(|c| (c.operation.as_str(), c.key.as_str(), c.result.as_str()))
            .collect()
    }

    #[tokio::test]
    async fn a_cache_call_is_listed_with_its_request() {
        let store = TraceStore::in_memory().await.unwrap();
        let orders = origin("orders");
        store
            .insert_for(
                "main",
                &[
                    span(&orders, 1, 1, 0, "POST /orders", vec![]),
                    call(&orders, 1, 2, "get", "sessions/cart/1", "miss"),
                    call(&orders, 1, 3, "set", "sessions/cart/1", "ok"),
                    // Not a cache call.
                    span(&orders, 1, 4, 1, "SELECT orders", vec![]),
                ],
            )
            .unwrap();

        let calls = store
            .cache_calls(&CacheCallQuery {
                workspace: Some("main"),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            ops(&calls),
            [
                ("get", "sessions/cart/1", "miss"),
                ("set", "sessions/cart/1", "ok")
            ]
        );
        assert_eq!(calls[0].service, "orders");
        assert_eq!(calls[0].request, "POST /orders");
        assert_eq!(calls[0].trace_id, TraceId([1; 16]));
        assert_eq!(calls[0].span_id, SpanId([2; 8]));
        // Another checkout's are not this one's.
        assert!(
            store
                .cache_calls(&CacheCallQuery {
                    workspace: Some("other"),
                    ..Default::default()
                })
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn calls_are_read_on_from_a_cursor() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let items: Vec<Item> = (2..7)
            .map(|id| call(&users, 1, id, "get", &format!("k{id}"), "hit"))
            .collect();
        store.insert(&items).unwrap();

        // The newest, oldest first.
        let newest = store
            .cache_calls(&CacheCallQuery {
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        let keys: Vec<&str> = newest.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["k5", "k6"]);

        // What follows a cursor, oldest first.
        let first = store
            .cache_calls(&CacheCallQuery {
                after: Some(0),
                limit: 2,
                ..Default::default()
            })
            .unwrap();
        let keys: Vec<&str> = first.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["k2", "k3"]);
        let rest = store
            .cache_calls(&CacheCallQuery {
                after: Some(first[1].seq),
                ..Default::default()
            })
            .unwrap();
        let keys: Vec<&str> = rest.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["k4", "k5", "k6"]);
    }

    #[tokio::test]
    async fn pages_count_only_calls_visible_to_the_workspace() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        for (id, workspace) in [
            (2, "main"),
            (3, ""),
            (4, "other"),
            (5, "main"),
            (6, "other"),
        ] {
            store
                .insert_for(
                    workspace,
                    &[call(&users, 1, id, "get", &format!("k{id}"), "hit")],
                )
                .unwrap();
        }
        let page = |after| {
            store
                .cache_calls(&CacheCallQuery {
                    workspace: Some("main"),
                    after,
                    limit: 2,
                })
                .unwrap()
        };
        let first = page(Some(0));
        assert_eq!(ops(&first), [("get", "k2", "hit"), ("get", "k3", "hit")]);
        let newest = page(None);
        assert_eq!(ops(&newest), [("get", "k3", "hit"), ("get", "k5", "hit")]);
        assert_eq!(page(Some(first[1].seq)), newest[1..]);
        assert!(page(Some(newest[1].seq)).is_empty());

        let unscoped = store
            .cache_calls(&CacheCallQuery {
                workspace: Some(""),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ops(&unscoped), [("get", "k3", "hit")]);
    }

    #[tokio::test]
    async fn a_call_goes_with_its_trace() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        store
            .insert_for(
                "main",
                &[
                    span(&users, 1, 1, 0, "GET /users", vec![]),
                    call(&users, 1, 2, "get", "k", "hit"),
                ],
            )
            .unwrap();
        store.clear("main").unwrap();
        assert!(
            store
                .cache_calls(&CacheCallQuery::default())
                .unwrap()
                .is_empty()
        );
    }

    /// A call on several keys keeps every one, the first also as its key; a
    /// runtime that records one key as a string, or none, still lists.
    #[tokio::test]
    async fn every_key_of_a_call_is_kept() {
        let store = TraceStore::in_memory().await.unwrap();
        let orders = origin("orders");
        let multi = span(
            &orders,
            1,
            2,
            1,
            "multi get",
            vec![
                attr(
                    encore_telemetry::semconv::attr::ENCORE_CACHE_OPERATION,
                    "multi get",
                ),
                keys_attr(&["sessions/a", "sessions/b"]),
                attr(encore_telemetry::semconv::attr::ENCORE_CACHE_RESULT, "ok"),
            ],
        );
        let unkeyed = span(
            &orders,
            1,
            4,
            1,
            "get",
            vec![
                attr(
                    encore_telemetry::semconv::attr::ENCORE_CACHE_OPERATION,
                    "get",
                ),
                attr(encore_telemetry::semconv::attr::ENCORE_CACHE_RESULT, "miss"),
            ],
        );
        store
            .insert_for(
                "main",
                &[
                    span(&orders, 1, 1, 0, "GET /carts", vec![]),
                    multi,
                    call(&orders, 1, 3, "get", "sessions/c", "ok"),
                    unkeyed,
                ],
            )
            .unwrap();

        let calls = store
            .cache_calls(&CacheCallQuery {
                workspace: Some("main"),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(calls[0].key, "sessions/a");
        assert_eq!(calls[0].keys, ["sessions/a", "sessions/b"]);
        assert_eq!(calls[1].key, "sessions/c");
        assert_eq!(calls[1].keys, ["sessions/c"]);
        assert_eq!(calls[2].key, "");
        assert!(calls[2].keys.is_empty());
    }

    /// A call is listed with the database its span records, keyless or not;
    /// one whose runtime recorded none, with none.
    #[tokio::test]
    async fn a_call_keeps_its_database() {
        let store = TraceStore::in_memory().await.unwrap();
        let orders = origin("orders");
        let scan = span(
            &orders,
            1,
            2,
            1,
            "scan sessions",
            vec![
                attr(
                    encore_telemetry::semconv::attr::ENCORE_CACHE_DATABASE,
                    "sessions",
                ),
                attr(
                    encore_telemetry::semconv::attr::ENCORE_CACHE_OPERATION,
                    "scan",
                ),
                attr(encore_telemetry::semconv::attr::ENCORE_CACHE_RESULT, "ok"),
            ],
        );
        store
            .insert_for(
                "main",
                &[
                    span(&orders, 1, 1, 0, "GET /carts", vec![]),
                    scan,
                    call(&orders, 1, 3, "get", "sessions/c", "ok"),
                ],
            )
            .unwrap();

        let calls = store
            .cache_calls(&CacheCallQuery {
                workspace: Some("main"),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(calls[0].database, "sessions");
        assert_eq!(calls[0].operation, "scan");
        assert!(calls[0].keys.is_empty());
        assert_eq!(calls[1].database, "");
    }
}
