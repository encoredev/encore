//! The ClickHouse tools: SQL against the app's local ClickHouse databases,
//! their tables, migrations and recent queries.

use std::path::Path;

use encore_daemon_api as v3;
use serde_json::{Map, Value, json};

use super::{MAX_TEXT, Tools, clip, flag, number, pretty, said, text};
use crate::daemon::api::workspace_at;

impl Tools {
    /// Runs SQL against one of the app's ClickHouse databases: refusing
    /// writes when `read_only`.
    pub(super) async fn clickhouse_sql(
        &self,
        args: &Map<String, Value>,
        read_only: bool,
    ) -> Result<String, String> {
        let sql = text(args, "sql").ok_or("`sql` is required: the SQL to run")?;
        let app_root = self.app_root()?;
        let result = self
            .api
            .clickhouse_query(v3::QueryClickHouseDatabaseRequest {
                workspace: workspace_at(Path::new(&app_root)),
                database: text(args, "database").unwrap_or_default(),
                sql,
                params: params(args)?,
                read_only,
                max_rows: number(args, "max_rows").unwrap_or(0) as u32,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        Ok(match flag(args, "json").unwrap_or(false) {
            true => pretty(&result_json(&result)),
            false => clip(&table(&result), MAX_TEXT),
        })
    }

    /// The tables of a database, or one table's detail.
    pub(super) async fn clickhouse_tables(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let app_root = self.app_root()?;
        let table_name = text(args, "table").unwrap_or_default();
        let tables = self
            .api
            .clickhouse_tables(v3::ClickHouseTablesRequest {
                workspace: workspace_at(Path::new(&app_root)),
                database: text(args, "database").unwrap_or_default(),
                table: table_name.clone(),
                ..Default::default()
            })
            .await
            .map_err(said)?
            .tables;
        if flag(args, "json").unwrap_or(false) {
            return Ok(pretty(&json!(
                tables.iter().map(table_json).collect::<Vec<_>>()
            )));
        }
        if tables.is_empty() {
            return Ok("the database has no tables\n".to_string());
        }
        if !table_name.is_empty() {
            return Ok(clip(&table_detail(&tables[0]), MAX_TEXT));
        }
        let rows: Vec<Vec<String>> = tables
            .iter()
            .map(|t| {
                vec![
                    t.name.clone(),
                    t.engine.clone(),
                    t.total_rows.map(|n| n.to_string()).unwrap_or_default(),
                    human_bytes(t.bytes_on_disk),
                    t.sorting_key.clone(),
                    t.partition_key.clone(),
                ]
            })
            .collect();
        Ok(clip(
            &grid(
                &[
                    "table",
                    "engine",
                    "rows",
                    "on disk",
                    "sorting key",
                    "partition key",
                ],
                &rows,
            ),
            MAX_TEXT,
        ))
    }

    /// Where each ClickHouse database's schema is.
    pub(super) async fn clickhouse_migrations(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let app_root = self.app_root()?;
        let listed = self
            .api
            .clickhouse_migrations(v3::ClickHouseMigrationsRequest {
                workspace: workspace_at(Path::new(&app_root)),
                database: text(args, "database").unwrap_or_default(),
                start: true,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        if listed.databases.is_empty() {
            return Ok("the app declares no ClickHouse databases with migrations\n".to_string());
        }
        let mut out = String::new();
        for database in &listed.databases {
            let pending = database.migrations.iter().filter(|m| !m.applied).count();
            out.push_str(&format!(
                "{}: {}{}{}\n",
                database.database,
                match (database.version, database.exists) {
                    (Some(version), _) => format!("at version {version}"),
                    (None, Some(false)) => "not created yet".to_string(),
                    (None, _) => "no migration applied".to_string(),
                },
                match pending {
                    0 => String::new(),
                    n => format!(" · {n} pending"),
                },
                if database.dirty {
                    " · DIRTY: a migration failed part-way"
                } else {
                    ""
                },
            ));
            for migration in database.migrations.iter().rev() {
                out.push_str(&format!(
                    "  {} {:>4} {}{}\n",
                    if migration.applied { "✓" } else { "·" },
                    migration.number,
                    migration.description,
                    if migration.applied { "" } else { "  (pending)" },
                ));
            }
        }
        Ok(out)
    }

    /// Moves a ClickHouse database's schema to another version.
    pub(super) async fn clickhouse_migrate(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        use v3::migrate_click_house_database_request::Operation as Op;
        let app_root = self.app_root()?;
        let operation = match text(args, "operation").as_deref().unwrap_or("up") {
            "up" => Op::OPERATION_UP,
            "down" => Op::OPERATION_DOWN,
            "to" => Op::OPERATION_TO,
            "set" => Op::OPERATION_SET,
            other => {
                return Err(format!(
                    "`operation` is \"up\", \"down\", \"to\" or \"set\", not {other:?}"
                ));
            }
        };
        let count = number(args, "count").map(|count| count as i64);
        if matches!(operation, Op::OPERATION_TO | Op::OPERATION_SET) && count.is_none() {
            return Err("`count` is required with \"to\" and \"set\": the version".to_string());
        }
        let database = match text(args, "database") {
            Some(name) => name,
            None => self.only_clickhouse_database(&app_root).await?,
        };
        let migrated = self
            .api
            .clickhouse_migrate(v3::MigrateClickHouseDatabaseRequest {
                workspace: workspace_at(Path::new(&app_root)),
                database: database.clone(),
                operation: operation.into(),
                count,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        Ok(format!(
            "{database}: {}{}\n",
            match migrated.version {
                Some(version) => format!("at version {version}"),
                None => "no migration applied".to_string(),
            },
            if migrated.dirty { " · DIRTY" } else { "" },
        ))
    }

    /// The app's ClickHouse database, when it has exactly one, or what there
    /// is to choose from.
    async fn only_clickhouse_database(&self, app_root: &str) -> Result<String, String> {
        let databases = self
            .api
            .clickhouse_list(v3::ListClickHouseDatabasesRequest {
                workspace: workspace_at(Path::new(app_root)),
                ..Default::default()
            })
            .await
            .map_err(said)?
            .databases;
        match databases.as_slice() {
            [only] => Ok(only.name.clone()),
            [] => Err("this app declares no ClickHouse databases".to_string()),
            many => Err(format!(
                "`database` is required: the app has {}",
                many.iter()
                    .map(|d| d.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// Drops ClickHouse databases and creates them again, migrated.
    pub(super) async fn clickhouse_reset(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let app_root = self.app_root()?;
        let all = flag(args, "all").unwrap_or(false);
        let databases: Vec<String> = match args.get("databases") {
            Some(Value::Array(names)) => names
                .iter()
                .filter_map(|name| name.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        if all == !databases.is_empty() {
            return Err("specify either `databases` or `all`, not both or neither".to_string());
        }
        let reset = self
            .api
            .clickhouse_reset(v3::ResetClickHouseDatabasesRequest {
                workspace: workspace_at(Path::new(&app_root)),
                databases,
                all,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        Ok(format!(
            "reset, and migrated again: {}\n",
            reset.databases.join(", ")
        ))
    }

    /// The queries running on the app's ClickHouse server, and those that
    /// ran lately.
    pub(super) async fn clickhouse_queries(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let app_root = self.app_root()?;
        let queries = self
            .api
            .clickhouse_queries(v3::ClickHouseQueriesRequest {
                workspace: workspace_at(Path::new(&app_root)),
                database: text(args, "database").unwrap_or_default(),
                limit: number(args, "limit").unwrap_or(20) as u32,
                ..Default::default()
            })
            .await
            .map_err(said)?
            .queries;
        if flag(args, "json").unwrap_or(false) {
            return Ok(pretty(&json!(
                queries
                    .iter()
                    .map(|q| json!({
                        "query_id": q.query_id,
                        "query": q.query,
                        "user": q.user,
                        "state": q.state,
                        "started_unix_ms": q.started_unix_ms,
                        "duration_ms": q.duration_ms,
                        "read_rows": q.read_rows,
                        "read_bytes": q.read_bytes,
                        "written_rows": q.written_rows,
                        "result_rows": q.result_rows,
                        "memory_usage": q.memory_usage,
                        "exception": q.exception,
                    }))
                    .collect::<Vec<_>>()
            )));
        }
        if queries.is_empty() {
            return Ok("no queries yet\n".to_string());
        }
        let one_line = |s: &str, max: usize| -> String {
            let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
            match s.char_indices().nth(max) {
                Some((at, _)) => format!("{}…", &s[..at]),
                None => s,
            }
        };
        let rows: Vec<Vec<String>> = queries
            .iter()
            .map(|q| {
                vec![
                    q.state.clone(),
                    q.user.clone(),
                    format!("{} ms", q.duration_ms),
                    q.read_rows.to_string(),
                    q.written_rows.to_string(),
                    one_line(
                        &match q.exception.as_str() {
                            "" => q.query.clone(),
                            why => format!("{}  -- {}", q.query, why),
                        },
                        160,
                    ),
                ]
            })
            .collect();
        Ok(clip(
            &grid(
                &["state", "user", "took", "read rows", "written", "query"],
                &rows,
            ),
            MAX_TEXT,
        ))
    }
}

/// The query's `{name:Type}` parameters, by name, as ClickHouse's text for
/// each: strings as they are, other JSON as written, null as `\N`.
fn params(args: &Map<String, Value>) -> Result<std::collections::HashMap<String, String>, String> {
    match args.get("params") {
        None | Some(Value::Null) => Ok(Default::default()),
        Some(Value::Object(values)) => Ok(values
            .iter()
            .map(|(name, value)| {
                let text = match value {
                    Value::String(text) => text.clone(),
                    other => param_text(other),
                };
                (name.clone(), text)
            })
            .collect()),
        Some(_) => Err(
            "`params` is an object: a value for each {name:Type} in the SQL, by name".to_string(),
        ),
    }
}

/// A JSON value as ClickHouse's text for the type it is: null as `\N`,
/// arrays as `[…]` and objects as maps `{'k':…}`, with strings inside them
/// quoted.
fn param_text(value: &Value) -> String {
    fn inner(value: &Value) -> String {
        match value {
            Value::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
            Value::Null => "NULL".to_string(),
            other => param_text(other),
        }
    }
    match value {
        Value::Null => "\\N".to_string(),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(inner).collect::<Vec<_>>().join(",")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}:{}", inner(&Value::String(k.clone())), inner(v)))
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Rows of cells as a table under `header`.
fn grid(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let line = |cells: Vec<String>| -> String {
        let padded: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        format!(" {} \n", padded.join(" | "))
    };
    let mut out = line(header.iter().map(|h| h.to_string()).collect());
    out.push_str(&format!(
        "{}\n",
        widths
            .iter()
            .map(|width| "-".repeat(width + 2))
            .collect::<Vec<_>>()
            .join("+")
    ));
    for row in rows {
        out.push_str(&line(row.clone()));
    }
    out
}

/// A query's result as a table, as the Postgres tools lay one out: NULL
/// written as such, and each column's type said under it.
fn table(result: &v3::QueryClickHouseDatabaseResponse) -> String {
    if result.columns.is_empty() {
        let written = result.stats.as_option().map_or(0, |s| s.written_rows);
        return format!("OK: {written} row(s) written\n");
    }
    let cell = |json: &str| -> String {
        match serde_json::from_str::<Value>(json) {
            Ok(Value::Null) => "NULL".to_string(),
            Ok(Value::String(s)) => s.replace('\n', "\\n"),
            _ => json.to_string(),
        }
    };
    let header: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
    let rows: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| row.cells.iter().map(|c| cell(c)).collect())
        .collect();
    let mut out = grid(&header, &rows);
    out.push_str(&format!(
        "({} row{}{})\ntypes: {}\n",
        rows.len(),
        if rows.len() == 1 { "" } else { "s" },
        if result.truncated {
            ", truncated: more rows than were returned"
        } else {
            ""
        },
        result
            .columns
            .iter()
            .map(|c| format!("{} {}", c.name, c.r#type))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out
}

/// A query's result as data: each column with its type, each value as JSON.
fn result_json(result: &v3::QueryClickHouseDatabaseResponse) -> Value {
    let stats = result.stats.as_option();
    json!({
        "columns": result
            .columns
            .iter()
            .map(|c| json!({ "name": c.name, "type": c.r#type }))
            .collect::<Vec<_>>(),
        "rows": result
            .rows
            .iter()
            .map(|row| row
                .cells
                .iter()
                .map(|c| serde_json::from_str::<Value>(c).unwrap_or(Value::String(c.clone())))
                .collect::<Vec<_>>())
            .collect::<Vec<_>>(),
        "truncated": result.truncated,
        "read_rows": stats.map(|s| s.read_rows),
        "written_rows": stats.map(|s| s.written_rows),
        "elapsed_ms": stats.map(|s| s.elapsed_ms),
    })
}

fn table_json(t: &v3::ClickHouseTable) -> Value {
    json!({
        "name": t.name,
        "engine": t.engine,
        "sorting_key": t.sorting_key,
        "primary_key": t.primary_key,
        "partition_key": t.partition_key,
        "ttl": t.ttl,
        "total_rows": t.total_rows,
        "bytes_on_disk": t.bytes_on_disk,
        "compressed_bytes": t.compressed_bytes,
        "uncompressed_bytes": t.uncompressed_bytes,
        "parts": t.parts,
        "comment": t.comment,
        "create_table_query": t.create_table_query,
        "columns": t.columns.iter().map(|c| json!({
            "name": c.name,
            "type": c.r#type,
            "default_kind": c.default_kind,
            "default_expression": c.default_expression,
            "codec": c.codec,
            "comment": c.comment,
            "in_sorting_key": c.in_sorting_key,
            "in_primary_key": c.in_primary_key,
            "in_partition_key": c.in_partition_key,
        })).collect::<Vec<_>>(),
    })
}

/// One table: its engine, keys and size, its columns, and how to make it.
fn table_detail(t: &v3::ClickHouseTable) -> String {
    let mut out = format!("{} ({})\n", t.name, t.engine);
    for (label, value) in [
        ("sorting key", &t.sorting_key),
        ("primary key", &t.primary_key),
        ("partition key", &t.partition_key),
        ("ttl", &t.ttl),
        ("comment", &t.comment),
    ] {
        if !value.is_empty() {
            out.push_str(&format!("{label}: {value}\n"));
        }
    }
    out.push_str(&format!(
        "rows: {} · on disk: {} · compressed {} of {} · {} part(s)\n\n",
        t.total_rows
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into()),
        human_bytes(t.bytes_on_disk),
        human_bytes(t.compressed_bytes),
        human_bytes(t.uncompressed_bytes),
        t.parts
    ));
    let rows: Vec<Vec<String>> = t
        .columns
        .iter()
        .map(|c| {
            let keys: Vec<&str> = [
                (c.in_sorting_key, "sorting"),
                (c.in_primary_key, "primary"),
                (c.in_partition_key, "partition"),
            ]
            .into_iter()
            .filter_map(|(on, word)| on.then_some(word))
            .collect();
            vec![
                c.name.clone(),
                c.r#type.clone(),
                match c.default_kind.as_str() {
                    "" => String::new(),
                    kind => format!("{kind} {}", c.default_expression),
                },
                c.codec.clone(),
                keys.join(", "),
                c.comment.clone(),
            ]
        })
        .collect();
    out.push_str(&grid(
        &["column", "type", "default", "codec", "keys", "comment"],
        &rows,
    ));
    out.push('\n');
    out.push_str(&t.create_table_query);
    out.push('\n');
    out
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} B"),
        _ => format!("{value:.1} {}", UNITS[unit]),
    }
}

/// The ClickHouse tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let read_only = json!({ "readOnlyHint": true, "openWorldHint": false });
    let destructive =
        json!({ "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false });
    let database = json!({ "type": "string", "description": "The ClickHouse database's Encore name. May be left out when the app has only one." });
    let sql_properties = json!({
        "sql": { "type": "string", "description": "The SQL to run: one statement." },
        "params": { "type": "object", "description": "A value for each {name:Type} parameter in the SQL, by name, as ClickHouse's text for its type; null for NULL." },
        "database": database,
        "max_rows": { "type": "integer", "description": "The most rows to return. Defaults to 1000; at most 10000, and no more than 16 MiB of cells." },
        "json": { "type": "boolean", "description": "Answer with the columns, their types and the rows as JSON rather than a table." }
    });
    vec![
        json!({
            "name": "clickhouse_query",
            "description": "Run SQL that reads one of the app's local ClickHouse databases and \
                return the rows, with each column's type. The server and the database are \
                started, created and migrated if they are not already. Writes are refused \
                (readonly); use `clickhouse_execute` to change data or tables.",
            "inputSchema": { "type": "object", "properties": sql_properties, "required": ["sql"] },
            "annotations": read_only,
        }),
        json!({
            "name": "clickhouse_execute",
            "description": "Run SQL that changes one of the app's local ClickHouse databases, as \
                its superuser: inserts, ALTER … UPDATE/DELETE, DDL. The database is the \
                developer's local one and the change is not undone. For reading, use \
                `clickhouse_query`.",
            "inputSchema": { "type": "object", "properties": sql_properties, "required": ["sql"] },
            "annotations": destructive,
        }),
        json!({
            "name": "clickhouse_tables",
            "description": "The tables of one of the app's ClickHouse databases: each one's \
                engine, rows, size on disk, sorting and partition keys. With `table`, that \
                table's detail: its keys, TTL, size, each column (type, default, codec, key \
                membership, comment) and its CREATE TABLE statement.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "database": database,
                    "table": { "type": "string", "description": "One table's detail. Left out: every table." },
                    "json": { "type": "boolean", "description": "Answer as JSON." }
                }
            },
            "annotations": read_only,
        }),
        json!({
            "name": "clickhouse_migrations",
            "description": "Each of the app's ClickHouse databases' migrations, oldest first, \
                and which are applied: the version each database is at, what is pending, and \
                whether a failed migration left it dirty.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "Only this database. Left out: all of them." }
                }
            },
            "annotations": read_only,
        }),
        json!({
            "name": "clickhouse_migrate",
            "description": "Move a ClickHouse database's schema to another version: apply \
                pending migrations (\"up\"), revert applied ones (\"down\"), migrate to a \
                version (\"to\"), or force the recorded version without running anything \
                (\"set\"), to recover from a dirty migration. ClickHouse can't undo a \
                statement, so a migration that fails part-way leaves what it did.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "database": database,
                    "operation": { "type": "string", "enum": ["up", "down", "to", "set"], "description": "Defaults to \"up\"." },
                    "count": { "type": "integer", "description": "For up and down, how many migrations (left out: all); for to and set, the version." }
                }
            },
            "annotations": destructive,
        }),
        json!({
            "name": "clickhouse_reset",
            "description": "Drop ClickHouse databases and create them again, with every \
                migration applied: what is stored in them is lost.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "databases": { "type": "array", "items": { "type": "string" }, "description": "The databases to reset." },
                    "all": { "type": "boolean", "description": "Reset every ClickHouse database the app declares." }
                }
            },
            "annotations": destructive,
        }),
        json!({
            "name": "clickhouse_queries",
            "description": "The queries running on the app's local ClickHouse server now, then \
                those that ran lately, newest first: each one's state, user (a service's \
                `svc_<service>`, `encore_app` for tests, `default` for the tools), time, rows \
                read and written, and any error.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "Only this database's. Left out: the whole server's." },
                    "limit": { "type": "integer", "description": "The most finished queries to list. Defaults to 20; at most 1000." },
                    "json": { "type": "boolean", "description": "Answer as JSON." }
                }
            },
            "annotations": read_only,
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_is_a_table_with_its_types() {
        let result = v3::QueryClickHouseDatabaseResponse {
            columns: vec![
                v3::ClickHouseColumn {
                    name: "id".into(),
                    r#type: "UInt64".into(),
                    ..Default::default()
                },
                v3::ClickHouseColumn {
                    name: "name".into(),
                    r#type: "Nullable(String)".into(),
                    ..Default::default()
                },
            ],
            rows: vec![
                v3::ClickHouseRow {
                    cells: vec!["1".into(), "\"ann\"".into()],
                    ..Default::default()
                },
                v3::ClickHouseRow {
                    cells: vec!["22".into(), "null".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            table(&result),
            " id | name \n----+------\n 1  | ann  \n 22 | NULL \n(2 rows)\ntypes: id UInt64, name Nullable(String)\n"
        );
        assert_eq!(result_json(&result)["rows"][1], json!([22, null]));
    }

    #[test]
    fn params_are_clickhouse_text_by_name() {
        let args = json!({ "params": { "id": 5, "name": "ann", "gone": null, "tags": ["a"] } });
        let params = params(args.as_object().unwrap()).unwrap();
        assert_eq!(params["id"], "5");
        assert_eq!(params["name"], "ann");
        assert_eq!(params["gone"], "\\N");
        assert_eq!(params["tags"], "['a']");
        assert!(super::params(json!({ "params": [1] }).as_object().unwrap()).is_err());
    }
}
