//! `ClickHouseDatabases`: an app's local ClickHouse databases.

use std::sync::Arc;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_daemon_api as v3;
use encore_lib::metapb::{ClickHouseDatabaseDef, DbMigration, RepoInfo};
use encore_parser::AppProto;

use super::{Api, Target, status};
use crate::daemon::infra::clickhouse::{
    self, Driver, Server, explore, roles,
    servers::{ClickHouseServers, Hold},
    setup,
};
use crate::daemon::infra::postgres::ClusterId;
use crate::daemon::infra::postgres::setup::MigrateOp;
use crate::daemon::{app_meta, session_for};

#[allow(refining_impl_trait)]
impl v3::ClickHouseDatabases for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListClickHouseDatabasesRequest>,
    ) -> ServiceResult<v3::ListClickHouseDatabasesResponse> {
        Response::ok(self.clickhouse_list(request.to_owned_message()).await?)
    }

    async fn connect(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ConnectClickHouseDatabaseRequest>,
    ) -> ServiceResult<v3::ConnectClickHouseDatabaseResponse> {
        Response::ok(self.clickhouse_connect(request.to_owned_message()).await?)
    }

    async fn query(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::QueryClickHouseDatabaseRequest>,
    ) -> ServiceResult<v3::QueryClickHouseDatabaseResponse> {
        Response::ok(self.clickhouse_query(request.to_owned_message()).await?)
    }

    async fn tables(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ClickHouseTablesRequest>,
    ) -> ServiceResult<v3::ClickHouseTablesResponse> {
        Response::ok(self.clickhouse_tables(request.to_owned_message()).await?)
    }

    async fn migrations(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ClickHouseMigrationsRequest>,
    ) -> ServiceResult<v3::ClickHouseMigrationsResponse> {
        Response::ok(
            self.clickhouse_migrations(request.to_owned_message())
                .await?,
        )
    }

    async fn migrate(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::MigrateClickHouseDatabaseRequest>,
    ) -> ServiceResult<v3::MigrateClickHouseDatabaseResponse> {
        Response::ok(self.clickhouse_migrate(request.to_owned_message()).await?)
    }

    async fn reset(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ResetClickHouseDatabasesRequest>,
    ) -> ServiceResult<v3::ResetClickHouseDatabasesResponse> {
        Response::ok(self.clickhouse_reset(request.to_owned_message()).await?)
    }

    async fn queries(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ClickHouseQueriesRequest>,
    ) -> ServiceResult<v3::ClickHouseQueriesResponse> {
        Response::ok(self.clickhouse_queries(request.to_owned_message()).await?)
    }
}

/// The app's ClickHouse database `requested`: its only one when empty.
fn resolve_name(meta: &AppProto, requested: &str) -> Result<String, ConnectError> {
    let names = clickhouse::database_names(meta);
    if requested.is_empty() || requested == "_any_" {
        return match names.as_slice() {
            [one] => Ok(one.clone()),
            [] => Err(ConnectError::failed_precondition(
                "this application has no ClickHouse databases",
            )),
            _ => Err(ConnectError::invalid_argument(format!(
                "this application has {} ClickHouse databases; specify one of: {}",
                names.len(),
                names.join(", ")
            ))),
        };
    }
    if names.iter().any(|n| n == requested) {
        Ok(requested.to_string())
    } else {
        Err(ConnectError::not_found(format!(
            "ClickHouse database {requested:?} not found in this application"
        )))
    }
}

/// The driver and server of `target`'s app and namespace.
fn server_of(target: &Target) -> Result<(Arc<dyn Driver>, ClusterId), ConnectError> {
    let driver =
        clickhouse::driver_for(&target.app_root).map_err(ConnectError::invalid_argument)?;
    let id =
        crate::daemon::cluster_id_with_namespace(&target.app_root, target.namespace.as_deref());
    Ok((driver, id))
}

/// What a server error is to a client: an error in the SQL is the caller's
/// to fix; the rest are the server's.
fn query_error(err: encore_clickhouse::Error) -> ConnectError {
    match err {
        encore_clickhouse::Error::Server { message, .. } => ConnectError::invalid_argument(message),
        encore_clickhouse::Error::InvalidArgument(why) => ConnectError::invalid_argument(why),
        other => ConnectError::unavailable(other.to_string()),
    }
}

impl Api {
    /// The server of `target`'s app, started.
    async fn clickhouse_server(
        &self,
        target: &Target,
    ) -> Result<(Server, Option<Hold>), ConnectError> {
        let (driver, id) = server_of(target)?;
        crate::daemon::namespaces::ready_quietly(&target.app_root, &id).await;
        let servers = ClickHouseServers::global();
        let server = servers
            .ensure(&id, &driver)
            .await
            .map_err(|e| ConnectError::unavailable(format!("start the ClickHouse server: {e}")))?;
        Ok((server, servers.hold(&id)))
    }

    /// Makes database `db` of `target`'s app ready as the app's services find
    /// it — the server started, the database created, its roles granted, and
    /// migrated — by the checkout's session when it has one open, so that it
    /// says so. Returns the server, held, so that it isn't stopped for being
    /// idle while the call uses it, as [`clickhouse_server`](Self::clickhouse_server)
    /// does.
    async fn clickhouse_ready(
        &self,
        target: &Target,
        meta: &AppProto,
        db: &str,
    ) -> Result<(Server, Option<Hold>), ConnectError> {
        let workspaces = &self.daemon.workspaces;
        if let Some(session) =
            session_for(workspaces, &target.app_root, target.namespace.as_deref())
        {
            session
                .control()
                .ensure_clickhouse(db)
                .await
                .map_err(|e| ConnectError::unavailable(format!("start {db:?}: {e}")))?;
        }
        let (driver, id) = server_of(target)?;
        crate::daemon::namespaces::ready_quietly(&target.app_root, &id).await;
        let claim = clickhouse::claims().claim(&id, roles::app_access(meta));
        let server = clickhouse::prepare_for_process(&driver, &id, meta, db, db, false, &claim)
            .await
            .map_err(ConnectError::unavailable)?;
        Ok((server, ClickHouseServers::global().hold(&id)))
    }

    pub(crate) async fn clickhouse_list(
        &self,
        request: v3::ListClickHouseDatabasesRequest,
    ) -> Result<v3::ListClickHouseDatabasesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let meta = app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let names = clickhouse::database_names(&meta);
        if names.is_empty() {
            return Ok(Default::default());
        }
        let (driver, id) = server_of(&target)?;
        let looked = ClickHouseServers::global().look(&id);
        let running = looked.as_ref().map(|(server, _)| server);
        let access = roles::app_access(&meta);
        let mut databases = Vec::with_capacity(names.len());
        for name in names {
            let exists = match running {
                Some(server) => setup::database_exists(server, &name).await.unwrap_or(false),
                None => false,
            };
            let mut services: Vec<String> = access
                .services
                .iter()
                .filter(|(_, uses)| uses.contains_key(&name))
                .map(|(s, _)| s.clone())
                .collect();
            services.sort();
            databases.push(v3::ClickHouseDatabaseInfo {
                cloud_name: name.clone(),
                name,
                running: exists,
                services,
                ..Default::default()
            });
        }
        Ok(v3::ListClickHouseDatabasesResponse {
            databases,
            server: buffa::MessageField::some(v3::ClickHouseServerInfo {
                driver: driver.kind().to_string(),
                version: driver.version().unwrap_or_default(),
                running: running.is_some(),
                http_url: running.map(Server::url).unwrap_or_default(),
                native_port: running.as_ref().map_or(0, |s| u32::from(s.tcp_port)),
                data_dir: driver.dir(&id).to_string_lossy().into_owned(),
                location: driver.describe(&id),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    pub(crate) async fn clickhouse_connect(
        &self,
        request: v3::ConnectClickHouseDatabaseRequest,
    ) -> Result<v3::ConnectClickHouseDatabaseResponse, ConnectError> {
        use v3::ClickHouseAccess;
        let target = self.target(&request.workspace)?;
        let meta = app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let db = resolve_name(&meta, &request.database)?;
        let (server, _held) = self.clickhouse_ready(&target, &meta, &db).await?;
        let level = match request.access.as_known() {
            Some(ClickHouseAccess::CLICKHOUSE_ACCESS_READ) => Some(roles::Access::Read),
            Some(ClickHouseAccess::CLICKHOUSE_ACCESS_WRITE) => Some(roles::Access::Write),
            Some(ClickHouseAccess::CLICKHOUSE_ACCESS_ADMIN) => Some(roles::Access::Admin),
            _ => None,
        };
        let (user, password) = match level {
            None => (clickhouse::SUPERUSER.to_string(), server.password.clone()),
            Some(level) => {
                let user = roles::level_user(&server, &db, level)
                    .await
                    .map_err(|e| ConnectError::unavailable(format!("make the user: {e}")))?;
                (user, clickhouse::LOCAL_USER_PASSWORD.to_string())
            }
        };
        // Through the session's proxy when it serves: its port outlives the
        // server's, which changes as the server is stopped and started.
        let session = session_for(
            &self.daemon.workspaces,
            &target.app_root,
            target.namespace.as_deref(),
        );
        let base = match session {
            Some(session) => session.control().clickhouse_proxy().await,
            None => None,
        }
        .unwrap_or_else(|| server.url());
        Ok(v3::ConnectClickHouseDatabaseResponse {
            url: connection_url(&base, &user, &password, &db),
            user,
            password,
            database: db,
            native_port: u32::from(server.tcp_port),
            ..Default::default()
        })
    }

    pub(crate) async fn clickhouse_query(
        &self,
        request: v3::QueryClickHouseDatabaseRequest,
    ) -> Result<v3::QueryClickHouseDatabaseResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let meta = app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let db = resolve_name(&meta, &request.database)?;
        let (server, _held) = self.clickhouse_ready(&target, &meta, &db).await?;
        let params: Vec<(String, String)> = request
            .params
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let max_rows = match request.max_rows {
            0 => explore::DEFAULT_MAX_ROWS,
            n => n as usize,
        };
        let result = explore::query(
            &server,
            &db,
            &request.sql,
            &params,
            request.read_only,
            max_rows,
        )
        .await
        .map_err(query_error)?;
        Ok(v3::QueryClickHouseDatabaseResponse {
            columns: result
                .columns
                .iter()
                .map(|c| v3::ClickHouseColumn {
                    name: c.name.clone(),
                    r#type: c.type_name.clone(),
                    ..Default::default()
                })
                .collect(),
            rows: result
                .rows
                .iter()
                .map(|row| v3::ClickHouseRow {
                    cells: row.iter().map(|c| c.to_string()).collect(),
                    ..Default::default()
                })
                .collect(),
            truncated: result.truncated,
            stats: buffa::MessageField::some(v3::ClickHouseQueryStats {
                query_id: result.query_id,
                read_rows: result.read_rows,
                read_bytes: result.read_bytes,
                written_rows: result.written_rows,
                elapsed_ms: result.elapsed_ms,
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    pub(crate) async fn clickhouse_tables(
        &self,
        request: v3::ClickHouseTablesRequest,
    ) -> Result<v3::ClickHouseTablesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let meta = app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let db = resolve_name(&meta, &request.database)?;
        let (server, _held) = self.clickhouse_ready(&target, &meta, &db).await?;
        let only = Some(request.table.as_str()).filter(|t| !t.is_empty());
        let tables = explore::tables(&server, &db, only)
            .await
            .map_err(query_error)?;
        if let (Some(table), true) = (only, tables.is_empty()) {
            return Err(ConnectError::not_found(format!(
                "ClickHouse database {db:?} has no table {table:?}"
            )));
        }
        Ok(v3::ClickHouseTablesResponse {
            tables: tables
                .into_iter()
                .map(|t| v3::ClickHouseTable {
                    name: t.name,
                    engine: t.engine,
                    sorting_key: t.sorting_key,
                    primary_key: t.primary_key,
                    partition_key: t.partition_key,
                    ttl: t.ttl,
                    total_rows: t.total_rows,
                    bytes_on_disk: t.bytes_on_disk,
                    compressed_bytes: t.compressed_bytes,
                    uncompressed_bytes: t.uncompressed_bytes,
                    parts: t.parts,
                    comment: t.comment,
                    create_table_query: t.create_table_query,
                    columns: t
                        .columns
                        .into_iter()
                        .map(|c| v3::ClickHouseTableColumn {
                            name: c.name,
                            r#type: c.type_name,
                            default_kind: c.default_kind,
                            default_expression: c.default_expression,
                            codec: c.codec,
                            comment: c.comment,
                            in_sorting_key: c.in_sorting_key,
                            in_primary_key: c.in_primary_key,
                            in_partition_key: c.in_partition_key,
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }

    pub(crate) async fn clickhouse_migrations(
        &self,
        request: v3::ClickHouseMigrationsRequest,
    ) -> Result<v3::ClickHouseMigrationsResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let app = app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let (_, id) = server_of(&target)?;
        let (server, _held) = match request.start {
            true => {
                let (server, held) = self.clickhouse_server(&target).await?;
                (Some(server), held)
            }
            false => match ClickHouseServers::global().look(&id) {
                Some((server, held)) => (Some(server), Some(held)),
                None => (None, None),
            },
        };
        let mut databases = Vec::new();
        for name in clickhouse::database_names(&app) {
            if !request.database.is_empty() && request.database != name {
                continue;
            }
            let Some(def) = app
                .data
                .resources
                .as_ref()
                .and_then(|r| r.clickhouse_databases.get(&name))
                .and_then(|db| db.def.as_ref())
                .filter(|def| !def.migrations.is_empty())
            else {
                continue;
            };
            let (version, exists) = match &server {
                Some(server) => {
                    let migrations = setup::migrations_for(&app, &name);
                    let db = setup::Database {
                        server,
                        encore_name: &name,
                        cloud_name: &name,
                        migrations: migrations.as_ref(),
                    };
                    let exists = setup::database_exists(server, &name).await.ok();
                    (setup::schema_version(&db).await.ok(), exists)
                }
                None => (None, None),
            };
            databases.push(v3::ClickHouseDatabaseMigrations {
                exists,
                ..migrations_of(&app.repo, &name, def, version, request.sql)
            });
        }
        if databases.is_empty() && !request.database.is_empty() {
            resolve_name(&app, &request.database)?;
        }
        Ok(v3::ClickHouseMigrationsResponse {
            databases,
            ..Default::default()
        })
    }

    pub(crate) async fn clickhouse_migrate(
        &self,
        request: v3::MigrateClickHouseDatabaseRequest,
    ) -> Result<v3::MigrateClickHouseDatabaseResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let meta = app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let db = resolve_name(&meta, &request.database)?;
        let op = migrate_op(request.operation.as_known(), request.count)?;
        let session = session_for(
            &self.daemon.workspaces,
            &target.app_root,
            target.namespace.as_deref(),
        );
        // Up to the latest is what the session does to start the database.
        if let (Some(session), MigrateOp::Up(None)) = (&session, &op) {
            session
                .control()
                .migrate_clickhouse(&db)
                .await
                .map_err(|e| ConnectError::unavailable(format!("migrate {db:?}: {e}")))?;
        }
        let (server, _held) = self.clickhouse_server(&target).await?;
        let migrations = setup::migrations_for(&meta, &db);
        let database = setup::Database {
            server: &server,
            encore_name: &db,
            cloud_name: &db,
            migrations: migrations.as_ref(),
        };
        let (_, id) = server_of(&target)?;
        let migrated = {
            let _changing = ClickHouseServers::global().changing(&id).await;
            let _database = setup::lock_database(&server, &db).await;
            setup::run_migration(&database, op).await
        };
        if let Some(session) = &session {
            session.control().migrations_moved().await;
        }
        let (version, dirty) = migrated.map_err(|e| ConnectError::internal(e.to_string()))?;
        Ok(v3::MigrateClickHouseDatabaseResponse {
            version,
            dirty,
            ..Default::default()
        })
    }

    pub(crate) async fn clickhouse_reset(
        &self,
        request: v3::ResetClickHouseDatabasesRequest,
    ) -> Result<v3::ResetClickHouseDatabasesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let meta = app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let names = clickhouse::database_names(&meta);
        let databases = match (request.all, request.databases.is_empty()) {
            (true, true) => names,
            (true, false) => {
                return Err(ConnectError::invalid_argument(
                    "specify either database names or `all`, not both",
                ));
            }
            (false, true) => {
                return Err(ConnectError::invalid_argument(
                    "specify which databases to reset, or set `all`",
                ));
            }
            (false, false) => {
                let mut picked = Vec::new();
                for db in &request.databases {
                    picked.push(resolve_name(&meta, db)?);
                }
                picked.sort();
                picked.dedup();
                picked
            }
        };
        let (_, _held) = self.clickhouse_server(&target).await?;
        let (driver, id) = server_of(&target)?;
        let claim = clickhouse::claims().claim(&id, roles::app_access(&meta));
        for db in &databases {
            let reset =
                clickhouse::prepare_for_process(&driver, &id, &meta, db, db, true, &claim).await;
            if let Some(session) = session_for(
                &self.daemon.workspaces,
                &target.app_root,
                target.namespace.as_deref(),
            ) {
                session.control().migrations_moved().await;
            }
            reset.map_err(|e| ConnectError::internal(format!("reset {db:?}: {e}")))?;
        }
        Ok(v3::ResetClickHouseDatabasesResponse {
            databases,
            ..Default::default()
        })
    }

    pub(crate) async fn clickhouse_queries(
        &self,
        request: v3::ClickHouseQueriesRequest,
    ) -> Result<v3::ClickHouseQueriesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let meta = app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let database = match request.database.as_str() {
            "" => String::new(),
            db => resolve_name(&meta, db)?,
        };
        let (server, _held) = self.clickhouse_server(&target).await?;
        let limit = match request.limit {
            0 => 100,
            n => n as usize,
        };
        let queries = explore::queries(&server, &database, limit)
            .await
            .map_err(query_error)?;
        Ok(v3::ClickHouseQueriesResponse {
            queries: queries
                .into_iter()
                .map(|q| v3::ClickHouseQueryInfo {
                    query_id: q.query_id,
                    query: q.query,
                    user: q.user,
                    state: q.state,
                    started_unix_ms: q.started_unix_ms,
                    duration_ms: q.duration_ms,
                    read_rows: q.read_rows,
                    read_bytes: q.read_bytes,
                    written_rows: q.written_rows,
                    result_rows: q.result_rows,
                    memory_usage: q.memory_usage,
                    exception: q.exception,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })
    }
}

/// The migration operation a request asks for. For `up` and `down` a count
/// of 0, or none, is every migration; a negative one is refused rather than
/// taken as every one.
fn migrate_op(
    operation: Option<v3::migrate_click_house_database_request::Operation>,
    count: Option<i64>,
) -> Result<MigrateOp, ConnectError> {
    use v3::migrate_click_house_database_request::Operation;
    let steps = || match count {
        Some(n) if n < 0 => Err(ConnectError::invalid_argument(
            "`up` and `down` take a non-negative count",
        )),
        Some(0) | None => Ok(None),
        Some(n) => Ok(Some(n as u64)),
    };
    Ok(match operation {
        Some(Operation::OPERATION_UP) => MigrateOp::Up(steps()?),
        Some(Operation::OPERATION_DOWN) => MigrateOp::Down(steps()?),
        Some(Operation::OPERATION_TO) => {
            MigrateOp::To(count.filter(|&c| c >= 0).ok_or_else(|| {
                ConnectError::invalid_argument("`to` requires a non-negative version")
            })? as u64)
        }
        Some(Operation::OPERATION_SET) => MigrateOp::Set(
            count.ok_or_else(|| ConnectError::invalid_argument("`set` requires a version"))?,
        ),
        _ => {
            return Err(ConnectError::invalid_argument(
                "no migration operation specified",
            ));
        }
    })
}

/// `http://<user>:<password>@<host>:<port>/<database>` for the server or
/// proxy at `base`.
pub(crate) fn connection_url(base: &str, user: &str, password: &str, database: &str) -> String {
    let encode = |s: &str| -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                b => format!("%{b:02X}"),
            })
            .collect()
    };
    let (scheme, rest) = base.split_once("://").unwrap_or(("http", base));
    let host = rest.trim_end_matches('/');
    format!(
        "{scheme}://{}:{}@{host}/{}",
        encode(user),
        encode(password),
        encode(database)
    )
}

/// The migrations of database `name`, newest first, with which are applied
/// at `version` (as the database records it, with whether it is dirty).
fn migrations_of(
    repo: &RepoInfo,
    name: &str,
    def: &ClickHouseDatabaseDef,
    version: Option<(Option<u64>, bool)>,
    sql: bool,
) -> v3::ClickHouseDatabaseMigrations {
    let (current, dirty) = version.unwrap_or((None, false));
    let downs: std::collections::HashMap<u64, &DbMigration> = def
        .migrations
        .iter()
        .filter(|m| !m.is_up)
        .map(|m| (m.number, m))
        .collect();
    let mut ups: Vec<&DbMigration> = def.migrations.iter().filter(|m| m.is_up).collect();
    ups.sort_by_key(|m| std::cmp::Reverse(m.number));
    let path = |m: &DbMigration| -> Option<std::path::PathBuf> {
        encore_parser::source_index::resolve(repo.source_index.as_ref()?, m.file.as_ref()?)
    };
    let filename = |m: &DbMigration| -> String {
        path(m)
            .and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned()))
            .unwrap_or_default()
    };
    let read = |m: &DbMigration| path(m).and_then(|p| std::fs::read_to_string(p).ok());
    let migrations = ups
        .into_iter()
        .map(|m| {
            let applied = current.is_some_and(|v| m.number < v || (m.number == v && !dirty));
            let down = downs.get(&m.number).copied();
            v3::ClickHouseMigration {
                number: m.number,
                filename: filename(m),
                description: m.description.clone(),
                applied,
                down_filename: down.map(filename).unwrap_or_default(),
                sql: if sql { read(m) } else { None },
                down_sql: if sql { down.and_then(read) } else { None },
                ..Default::default()
            }
        })
        .collect();
    v3::ClickHouseDatabaseMigrations {
        database: name.to_string(),
        version: current,
        dirty,
        migrations,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A negative count would read as every migration: it is refused.
    #[test]
    fn up_and_down_refuse_a_negative_count() {
        use v3::migrate_click_house_database_request::Operation;
        for op in [Operation::OPERATION_UP, Operation::OPERATION_DOWN] {
            assert!(migrate_op(Some(op), Some(-1)).is_err());
            assert!(matches!(
                migrate_op(Some(op), Some(0)),
                Ok(MigrateOp::Up(None) | MigrateOp::Down(None))
            ));
            assert!(matches!(
                migrate_op(Some(op), Some(2)),
                Ok(MigrateOp::Up(Some(2)) | MigrateOp::Down(Some(2)))
            ));
        }
        assert!(matches!(
            migrate_op(Some(Operation::OPERATION_UP), None),
            Ok(MigrateOp::Up(None))
        ));
        assert!(migrate_op(Some(Operation::OPERATION_TO), Some(-1)).is_err());
        assert!(matches!(
            migrate_op(Some(Operation::OPERATION_SET), Some(-1)),
            Ok(MigrateOp::Set(-1))
        ));
    }

    #[test]
    fn a_connection_url_names_the_user_and_database() {
        assert_eq!(
            connection_url("http://127.0.0.1:8123", "svc_api", "p@ss", "events"),
            "http://svc_api:p%40ss@127.0.0.1:8123/events"
        );
    }

    #[test]
    fn a_migration_is_applied_up_to_the_recorded_version_unless_dirty() {
        let def = ClickHouseDatabaseDef {
            migrations: [(1, true), (2, true), (2, false), (3, true)]
                .into_iter()
                .map(|(number, is_up)| DbMigration {
                    number,
                    is_up,
                    description: format!("m{number}"),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let repo = RepoInfo::default();
        let listed = migrations_of(&repo, "events", &def, Some((Some(2), true)), false);
        let applied: Vec<(u64, bool)> = listed
            .migrations
            .iter()
            .map(|m| (m.number, m.applied))
            .collect();
        assert_eq!(applied, vec![(3, false), (2, false), (1, true)]);
        assert!(listed.dirty);
        let clean = migrations_of(&repo, "events", &def, Some((Some(2), false)), false);
        assert!(clean.migrations[1].applied);
        let none = migrations_of(&repo, "events", &def, None, false);
        assert!(none.migrations.iter().all(|m| !m.applied));
    }
}
