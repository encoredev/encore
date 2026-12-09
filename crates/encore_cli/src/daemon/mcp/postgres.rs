//! The Postgres tools: SQL against the app's local databases, and their
//! migrations.

use std::path::Path;

use encore_daemon_api as v3;
use serde_json::{Map, Value, json};

use super::{MAX_TEXT, Tools, clip, flag, number, pretty, said, text};
use crate::daemon::api::postgres::run_at;
use crate::daemon::api::workspace_at;
use crate::daemon::infra::postgres::setup::{Statement, StatementResult};

impl Tools {
    /// Runs one SQL statement, or several without parameters, against one of
    /// the app's databases. `read_only` has the session refuse writes.
    pub(super) async fn postgres_sql(
        &self,
        args: &Map<String, Value>,
        read_only: bool,
    ) -> Result<String, String> {
        // `query` is what it was called before the tools said Postgres.
        let sql = text(args, "sql")
            .or_else(|| text(args, "query"))
            .ok_or("`sql` is required: the SQL to run")?;
        let app_root = self.app_root()?;
        let database = match text(args, "database") {
            Some(name) => name,
            None => self.only_database(&app_root).await?,
        };
        let params = params(args)?;
        let as_json = flag(args, "json").unwrap_or(false);
        let statement = Statement {
            sql: sql.clone(),
            params: params.clone().unwrap_or_default(),
        };
        let ran = run_at(
            &self.daemon.workspaces,
            Path::new(&app_root),
            None,
            &database,
            &[statement],
            false,
            read_only,
        )
        .await;
        match ran {
            Ok(mut results) => {
                let result = results.remove(0);
                Ok(match as_json {
                    true => pretty(&result_json(&result)),
                    false => clip(&table(&result), MAX_TEXT),
                })
            }
            // Several statements in one: no prepared statement holds them,
            // but the simple protocol does, and answers in text.
            Err(err) if params.is_none() && !as_json && several_statements(&err) => {
                self.postgres_simple(app_root, database, sql, read_only)
                    .await
            }
            Err(err) => Err(said(err)),
        }
    }

    /// Runs `sql` — any number of statements — by the simple protocol,
    /// answering with what `psql` would print.
    async fn postgres_simple(
        &self,
        app_root: String,
        db_name: String,
        query: String,
        read_only: bool,
    ) -> Result<String, String> {
        let output = self
            .api
            .postgres_query(v3::QueryPostgresDatabaseRequest {
                workspace: workspace_at(Path::new(&app_root)),
                database: db_name,
                query,
                read_only,
                ..Default::default()
            })
            .await
            .map_err(said)?
            .output;
        Ok(clip(&output, MAX_TEXT))
    }

    /// The app's database, when it has exactly one — so a tool need not name
    /// it — or what there is to choose from.
    async fn only_database(&self, app_root: &str) -> Result<String, String> {
        let databases = self
            .api
            .postgres_list(v3::ListPostgresDatabasesRequest {
                workspace: workspace_at(Path::new(app_root)),
                ..Default::default()
            })
            .await
            .map_err(said)?
            .databases;
        match databases.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err("this app declares no Postgres databases".to_string()),
            many => Err(format!(
                "`database` is required: the app has {}",
                many.join(", ")
            )),
        }
    }

    /// Where each database's schema is: its migrations, which are applied.
    pub(super) async fn postgres_migrations(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let app_root = self.app_root()?;
        let listed = self
            .api
            .postgres_migrations(v3::PostgresMigrationsRequest {
                workspace: workspace_at(Path::new(&app_root)),
                database: text(args, "database").unwrap_or_default(),
                // An agent asking wants the answer, not "not running".
                start: true,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        if listed.databases.is_empty() {
            return Ok("the app declares no Postgres databases\n".to_string());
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
            // Oldest first, as they apply.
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

    /// Moves a database's schema to another version.
    pub(super) async fn postgres_migrate(
        &self,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        use v3::migrate_postgres_database_request::Operation as Op;
        let app_root = self.app_root()?;
        let database = match text(args, "database") {
            Some(name) => name,
            None => self.only_database(&app_root).await?,
        };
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
        let migrated = self
            .api
            .postgres_migrate(v3::MigratePostgresDatabaseRequest {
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

    /// Drops databases and creates them again, migrated.
    pub(super) async fn postgres_reset(&self, args: &Map<String, Value>) -> Result<String, String> {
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
            .postgres_reset(v3::ResetPostgresDatabasesRequest {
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
}

/// The statement's parameters, if it has any: `$1`, `$2` and so on, in order.
fn params(args: &Map<String, Value>) -> Result<Option<Vec<Option<String>>>, String> {
    match args.get("params") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) => Ok(Some(
            values
                .iter()
                .map(|value| match value {
                    Value::Null => None,
                    Value::String(text) => Some(text.clone()),
                    // Postgres parses each as the type the statement wants:
                    // a number or a boolean as written, anything else as the
                    // JSON it is, for a json column.
                    other => Some(other.to_string()),
                })
                .collect(),
        )),
        Some(_) => Err("`params` is an array: one value for each $1, $2, …".to_string()),
    }
}

/// Whether Postgres refused the statement for being more than one.
fn several_statements(err: &connectrpc::ConnectError) -> bool {
    err.message
        .as_deref()
        .is_some_and(|message| message.contains("cannot insert multiple commands"))
}

/// A result as a table, the way `psql` lays one out, with NULL written as
/// such and each column's type said under it.
pub(super) fn table(result: &StatementResult) -> String {
    if result.columns.is_empty() {
        return format!("{} row(s) affected\n", result.rows_affected.unwrap_or(0));
    }
    let cell = |value: &Option<String>| value.clone().unwrap_or_else(|| "NULL".to_string());
    let mut widths: Vec<usize> = result
        .columns
        .iter()
        .map(|c| c.name.chars().count())
        .collect();
    for row in &result.rows {
        for (i, value) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell(value).chars().count());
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
    let mut out = line(result.columns.iter().map(|c| c.name.clone()).collect());
    out.push_str(&format!(
        "{}\n",
        widths
            .iter()
            .map(|width| "-".repeat(width + 2))
            .collect::<Vec<_>>()
            .join("+")
    ));
    for row in &result.rows {
        out.push_str(&line(row.iter().map(cell).collect()));
    }
    out.push_str(&format!(
        "({} row{})\ntypes: {}\n",
        result.rows.len(),
        if result.rows.len() == 1 { "" } else { "s" },
        result
            .columns
            .iter()
            .map(|c| format!("{} {}", c.name, c.type_name))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out
}

/// A result as data: each column with its type, each value as Postgres
/// writes it in text, NULL as null.
fn result_json(result: &StatementResult) -> Value {
    json!({
        "columns": result
            .columns
            .iter()
            .map(|c| json!({ "name": c.name, "type": c.type_name }))
            .collect::<Vec<_>>(),
        "rows": result.rows,
        "rows_affected": result.rows_affected,
    })
}

/// The Postgres tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let read_only = json!({ "readOnlyHint": true, "openWorldHint": false });
    let destructive =
        json!({ "readOnlyHint": false, "destructiveHint": true, "openWorldHint": false });
    let sql_properties = json!({
        "sql": { "type": "string", "description": "The SQL to run." },
        "params": { "type": "array", "description": "Values for $1, $2, … in order; null for NULL. With params, `sql` is one statement." },
        "database": { "type": "string", "description": "The database's Encore name. May be left out when the app has only one." },
        "json": { "type": "boolean", "description": "Answer with the columns, their types and the rows as JSON rather than a table." }
    });
    vec![
        json!({
            "name": "postgres_query",
            "description": "Run SQL that reads one of the app's local Postgres databases and return \
                the rows, with each column's type. The database is started, created and migrated \
                if it is not already. The session refuses writes; use `postgres_execute` to \
                change data.",
            "inputSchema": { "type": "object", "properties": sql_properties, "required": ["sql"] },
            "annotations": read_only,
        }),
        json!({
            "name": "postgres_execute",
            "description": "Run SQL that changes one of the app's local Postgres databases: \
                insert, update, delete, or DDL. The database is the developer's local one and \
                the change is not undone. For reading, use `postgres_query`.",
            "inputSchema": { "type": "object", "properties": sql_properties, "required": ["sql"] },
            "annotations": destructive,
        }),
        json!({
            "name": "postgres_migrations",
            "description": "Each of the app's Postgres databases' migrations, oldest first, and \
                which are applied: the version each database is at, what is pending, and \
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
            "name": "postgres_migrate",
            "description": "Move a Postgres database's schema to another version: apply pending \
                migrations (\"up\"), revert applied ones (\"down\"), migrate to a version (\"to\"), \
                or force the recorded version without running anything (\"set\"), to recover \
                from a dirty migration.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "database": { "type": "string", "description": "The database's Encore name. May be left out when the app has only one." },
                    "operation": { "type": "string", "enum": ["up", "down", "to", "set"], "description": "Defaults to \"up\"." },
                    "count": { "type": "integer", "description": "For up and down, how many migrations (left out: all); for to and set, the version." }
                }
            },
            "annotations": destructive,
        }),
        json!({
            "name": "postgres_reset",
            "description": "Drop Postgres databases and create them again, with every migration \
                applied: what is stored in them is lost.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "databases": { "type": "array", "items": { "type": "string" }, "description": "The databases to reset." },
                    "all": { "type": "boolean", "description": "Reset every database the app declares." }
                }
            },
            "annotations": destructive,
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::infra::postgres::setup::ResultColumn;

    fn column(name: &str, type_name: &str) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            type_oid: 0,
            type_name: type_name.into(),
            table_oid: None,
            column_id: None,
        }
    }

    #[test]
    fn a_result_is_a_table_with_its_types() {
        let result = StatementResult {
            columns: vec![column("id", "int4"), column("body", "text")],
            rows: vec![
                vec![Some("1".into()), Some("first".into())],
                vec![Some("22".into()), None],
            ],
            rows_affected: Some(2),
        };
        assert_eq!(
            table(&result),
            " id | body  \n----+-------\n 1  | first \n 22 | NULL  \n(2 rows)\ntypes: id int4, body text\n"
        );
        let written = StatementResult {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: Some(3),
        };
        assert_eq!(table(&written), "3 row(s) affected\n");
        assert_eq!(result_json(&result)["rows"][1], json!(["22", null]));
    }

    #[test]
    fn params_are_text_or_null() {
        let args = |params: Value| -> Map<String, Value> {
            json!({ "params": params }).as_object().unwrap().clone()
        };
        assert_eq!(
            params(&args(json!(["a", 1, true, null, {"k": 1}]))).unwrap(),
            Some(vec![
                Some("a".into()),
                Some("1".into()),
                Some("true".into()),
                None,
                Some("{\"k\":1}".into()),
            ])
        );
        assert_eq!(params(&Map::new()).unwrap(), None);
        assert!(params(&args(json!("not a list"))).is_err());
    }
}
