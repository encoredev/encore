//! What the explorer reads of a local ClickHouse server: ad-hoc queries,
//! the tables of a database, and recent and running queries. All as the
//! superuser.

use std::time::Instant;

use encore_clickhouse::{Request, Value};

use super::Server;

/// The most rows a query returns unless asked for another limit.
pub const DEFAULT_MAX_ROWS: usize = 1000;

/// The most rows a query returns, whatever it is asked for: the daemon holds
/// them all before it answers.
pub const MAX_ROWS: usize = 10_000;

/// The most bytes of cells, as JSON, a query returns: past them, its rows are
/// cut short as past [`MAX_ROWS`]. A row is returned whole, so the last may
/// go over; one that is larger than this as the server sends it fails the
/// query.
pub const MAX_BYTES: usize = 16 << 20;

/// The most finished queries [`queries`] lists, whatever it is asked for.
pub const MAX_QUERIES: usize = 1000;

/// A result column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    /// Its ClickHouse type, as the server names it.
    pub type_name: String,
}

/// The result of a query.
#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    pub columns: Vec<Column>,
    /// Each row's cells, as JSON ([`Value::to_display_json`]).
    pub rows: Vec<Vec<serde_json::Value>>,
    /// Whether there were more rows than were returned.
    pub truncated: bool,
    pub query_id: String,
    pub read_rows: u64,
    pub read_bytes: u64,
    pub written_rows: u64,
    pub elapsed_ms: u64,
}

/// Runs `sql` against `database`, binding each of `params` as text
/// (`{name:Type}` in the SQL), and returns at most `max_rows` of its rows,
/// and no more than [`MAX_ROWS`] or [`MAX_BYTES`] allow.
/// `read_only` has the server refuse writes (`readonly = 2`).
pub async fn query(
    server: &Server,
    database: &str,
    sql: &str,
    params: &[(String, String)],
    read_only: bool,
    max_rows: usize,
) -> Result<QueryResult, encore_clickhouse::Error> {
    let mut req = Request::new(sql).database(database);
    for (name, text) in params {
        req.params.push((name.clone(), text.clone().into_bytes()));
    }
    if read_only {
        req = req.setting("readonly", "2");
    }
    let started = Instant::now();
    let mut rows = server.client().query(req).await?;
    rows.max_row_bytes(MAX_BYTES);
    let columns = rows
        .columns()
        .iter()
        .map(|c| Column {
            name: c.name.clone(),
            type_name: c.type_name.clone(),
        })
        .collect();
    let max_rows = max_rows.min(MAX_ROWS);
    let mut out = Vec::new();
    let mut bytes = 0;
    let mut truncated = false;
    while let Some(row) = rows.next().await? {
        if out.len() >= max_rows || bytes >= MAX_BYTES {
            truncated = true;
            break;
        }
        let cells: Vec<serde_json::Value> = row.iter().map(Value::to_display_json).collect();
        bytes += cells.iter().map(json_len).sum::<usize>();
        out.push(cells);
    }
    let summary = rows.summary().clone();
    // Dropping the rows ends the query if it is still sending them.
    drop(rows);
    Ok(QueryResult {
        columns,
        rows: out,
        truncated,
        query_id: summary.query_id,
        read_rows: summary.read_rows,
        read_bytes: summary.read_bytes,
        written_rows: summary.written_rows,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// How long `value` is as JSON.
fn json_len(value: &serde_json::Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

/// A table of a database.
#[derive(Debug, Clone, Default)]
pub struct Table {
    pub name: String,
    pub engine: String,
    pub sorting_key: String,
    pub primary_key: String,
    pub partition_key: String,
    pub ttl: String,
    pub total_rows: Option<u64>,
    pub bytes_on_disk: u64,
    pub compressed_bytes: u64,
    pub uncompressed_bytes: u64,
    pub parts: u64,
    pub comment: String,
    pub create_table_query: String,
    pub columns: Vec<TableColumn>,
}

/// A column of a table.
#[derive(Debug, Clone, Default)]
pub struct TableColumn {
    pub name: String,
    pub type_name: String,
    /// `DEFAULT`, `MATERIALIZED`, `ALIAS`, `EPHEMERAL`, or empty.
    pub default_kind: String,
    pub default_expression: String,
    pub codec: String,
    pub comment: String,
    pub in_sorting_key: bool,
    pub in_primary_key: bool,
    pub in_partition_key: bool,
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        v => v.display_text(),
    }
}

fn num(v: &Value) -> Option<u64> {
    match v {
        Value::UInt(n) => Some(*n),
        Value::Int(n) => u64::try_from(*n).ok(),
        _ => None,
    }
}

/// The tables of `database`, with their columns; only `only` when it is
/// given.
pub async fn tables(
    server: &Server,
    database: &str,
    only: Option<&str>,
) -> Result<Vec<Table>, encore_clickhouse::Error> {
    let client = server.client();
    let db = Value::String(database.as_bytes().to_vec());
    let filter = match only {
        Some(_) => " AND name = {table:String}",
        None => "",
    };
    let table_param = Value::String(only.unwrap_or_default().as_bytes().to_vec());
    let sql = format!(
        "SELECT name, engine, sorting_key, primary_key, partition_key, \
         extract(engine_full, 'TTL (.*?)(?: SETTINGS |$)') AS ttl, \
         total_rows, comment, create_table_query \
         FROM system.tables WHERE database = {{db:String}}{filter} ORDER BY name"
    );
    let rows = client
        .query(
            super::internal(sql)
                .param("db", &db)
                .param("table", &table_param),
        )
        .await?
        .collect()
        .await?;
    let mut tables: Vec<Table> = rows
        .iter()
        .map(|r| Table {
            name: text(&r[0]),
            engine: text(&r[1]),
            sorting_key: text(&r[2]),
            primary_key: text(&r[3]),
            partition_key: text(&r[4]),
            ttl: text(&r[5]),
            total_rows: num(&r[6]),
            comment: text(&r[7]),
            create_table_query: text(&r[8]),
            ..Default::default()
        })
        .collect();

    let parts = client
        .query(
            super::internal(
                "SELECT table, count(), sum(bytes_on_disk), sum(data_compressed_bytes), \
                 sum(data_uncompressed_bytes) FROM system.parts \
                 WHERE database = {db:String} AND active GROUP BY table",
            )
            .param("db", &db),
        )
        .await?
        .collect()
        .await?;
    for row in parts {
        if let Some(table) = tables.iter_mut().find(|t| t.name == text(&row[0])) {
            table.parts = num(&row[1]).unwrap_or_default();
            table.bytes_on_disk = num(&row[2]).unwrap_or_default();
            table.compressed_bytes = num(&row[3]).unwrap_or_default();
            table.uncompressed_bytes = num(&row[4]).unwrap_or_default();
        }
    }

    let columns = client
        .query(
            super::internal(format!(
                "SELECT table, name, type, default_kind, default_expression, \
                 compression_codec, comment, is_in_sorting_key, is_in_primary_key, \
                 is_in_partition_key FROM system.columns WHERE database = {{db:String}}{} \
                 ORDER BY table, position",
                match only {
                    Some(_) => " AND table = {table:String}",
                    None => "",
                }
            ))
            .param("db", &db)
            .param("table", &table_param),
        )
        .await?
        .collect()
        .await?;
    let flag = |v: &Value| matches!(v, Value::UInt(1) | Value::Int(1) | Value::Bool(true));
    for row in columns {
        if let Some(table) = tables.iter_mut().find(|t| t.name == text(&row[0])) {
            table.columns.push(TableColumn {
                name: text(&row[1]),
                type_name: text(&row[2]),
                default_kind: text(&row[3]),
                default_expression: text(&row[4]),
                codec: text(&row[5]),
                comment: text(&row[6]),
                in_sorting_key: flag(&row[7]),
                in_primary_key: flag(&row[8]),
                in_partition_key: flag(&row[9]),
            });
        }
    }
    Ok(tables)
}

fn internal_comment() -> Value {
    Value::String(super::INTERNAL_COMMENT.as_bytes().to_vec())
}

/// A query the server ran recently, or is running.
#[derive(Debug, Clone, Default)]
pub struct QueryInfo {
    pub query_id: String,
    pub query: String,
    pub user: String,
    /// `QueryFinish`, `ExceptionBeforeStart`, `ExceptionWhileProcessing`,
    /// or `Running`.
    pub state: String,
    /// When it started, in milliseconds since the Unix epoch.
    pub started_unix_ms: u64,
    pub duration_ms: u64,
    pub read_rows: u64,
    pub read_bytes: u64,
    pub written_rows: u64,
    pub result_rows: u64,
    pub memory_usage: u64,
    pub exception: String,
}

/// The queries that ran on `database` (every database when empty), newest
/// first, at most `limit` of them and no more than [`MAX_QUERIES`], after the
/// ones running now, of which no more than [`MAX_QUERIES`] either.
pub async fn queries(
    server: &Server,
    database: &str,
    limit: usize,
) -> Result<Vec<QueryInfo>, encore_clickhouse::Error> {
    let client = server.client();
    let db = Value::String(database.as_bytes().to_vec());
    let running = client
        .query(
            super::internal(
                "SELECT query_id, query, user, toUInt64(toUnixTimestamp64Milli(now64(3)) - \
                 elapsed * 1000), toUInt64(elapsed * 1000), read_rows, read_bytes, \
                 written_rows, memory_usage FROM system.processes \
                 WHERE ({db:String} = '' OR current_database = {db:String}) \
                 AND query_id != queryID() AND Settings['log_comment'] != {internal:String} \
                 ORDER BY elapsed DESC LIMIT {limit:UInt64}",
            )
            .param("db", &db)
            .param("limit", &Value::UInt(MAX_QUERIES as u64))
            .param("internal", &internal_comment()),
        )
        .await?
        .collect()
        .await?;
    let mut out: Vec<QueryInfo> = running
        .iter()
        .map(|r| QueryInfo {
            query_id: text(&r[0]),
            query: text(&r[1]),
            user: text(&r[2]),
            state: "Running".to_string(),
            started_unix_ms: num(&r[3]).unwrap_or_default(),
            duration_ms: num(&r[4]).unwrap_or_default(),
            read_rows: num(&r[5]).unwrap_or_default(),
            read_bytes: num(&r[6]).unwrap_or_default(),
            written_rows: num(&r[7]).unwrap_or_default(),
            memory_usage: num(&r[8]).unwrap_or_default(),
            ..Default::default()
        })
        .collect();

    // What ran is in the log once it is flushed: flush it, so the query
    // just made shows.
    let _ = client
        .exec(super::internal("SYSTEM FLUSH LOGS query_log"))
        .await;
    let recent = client
        .query(
            super::internal(
                "SELECT query_id, query, user, toString(type), \
                 toUInt64(toUnixTimestamp64Milli(query_start_time_microseconds)), \
                 query_duration_ms, read_rows, read_bytes, written_rows, result_rows, \
                 memory_usage, exception FROM system.query_log \
                 WHERE type != 'QueryStart' AND is_initial_query \
                 AND log_comment != {internal:String} \
                 AND ({db:String} = '' OR current_database = {db:String} \
                      OR has(databases, {db:String})) \
                 ORDER BY event_time_microseconds DESC LIMIT {limit:UInt64}",
            )
            .param("db", &db)
            .param("limit", &Value::UInt(limit.min(MAX_QUERIES) as u64))
            .param("internal", &internal_comment()),
        )
        .await?
        .collect()
        .await?;
    out.extend(recent.iter().map(|r| QueryInfo {
        query_id: text(&r[0]),
        query: text(&r[1]),
        user: text(&r[2]),
        state: text(&r[3]),
        started_unix_ms: num(&r[4]).unwrap_or_default(),
        duration_ms: num(&r[5]).unwrap_or_default(),
        read_rows: num(&r[6]).unwrap_or_default(),
        read_bytes: num(&r[7]).unwrap_or_default(),
        written_rows: num(&r[8]).unwrap_or_default(),
        result_rows: num(&r[9]).unwrap_or_default(),
        memory_usage: num(&r[10]).unwrap_or_default(),
        exception: text(&r[11]),
    }));
    Ok(out)
}
