//! `Databases`: an app's SQL databases, local and, through the platform, on
//! Encore Cloud.

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use encore_daemon_api as v3;
use encore_lib::metapb::{Data, DbMigration, RepoInfo, SqlDatabaseDef};
use encore_lib::settings::ResolvedSettings;
use encore_platform::sqldb::Role as CloudRole;
use encore_platform::{AuthError, CredentialStore, PlatformClient, PlatformConfig, TokenSource};

use super::{Api, Target, status};
use crate::daemon::VERSION;
use crate::daemon::infra::InfraManager;
use crate::daemon::infra::postgres::cloud;
use crate::daemon::infra::postgres::proxy::{self, FixedBouncer};
use crate::daemon::infra::postgres::roles::DatabaseRoles;
use crate::daemon::infra::postgres::setup::{
    DatabaseSetup, MigrateOp, Statement, StatementError, StatementResult, migrations_for,
    recreate_database, run_migration, run_query, run_statements,
};
use crate::daemon::infra::postgres::{
    ClusterId, ClusterStatus, apply_server, cloud_database_name, cluster_tls,
};
use crate::daemon::{
    app_meta, database_names, database_setup, ensure_and_register, ensure_cluster,
    ensure_database_for, refuse_remapped, remapped_databases, reset_targets, resolve_db_name,
    session_for, start_in_session,
};

#[allow(refining_impl_trait)]
impl v3::PostgresDatabases for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListPostgresDatabasesRequest>,
    ) -> ServiceResult<v3::ListPostgresDatabasesResponse> {
        Response::ok(self.postgres_list(request.to_owned_message()).await?)
    }

    async fn connect(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ConnectPostgresDatabaseRequest>,
    ) -> ServiceResult<v3::ConnectPostgresDatabaseResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        if !request.env.is_empty() {
            return Response::ok(self.connect_cloud(&target, &request).await?);
        }
        let daemon = &self.daemon;
        let meta = app_meta(&daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let database = resolve_db_name(&meta, &request.database).map_err(status)?;
        refuse_remapped(&target.app_root, &self.daemon.secrets, &database).map_err(status)?;
        // Ensure the cluster and the requested database, register it for
        // routing, and hand back a DSN that reaches it through the daemon's
        // proxy.
        let (token, _cluster) = ensure_and_register(
            &daemon.registry,
            &daemon.workspaces,
            &target.app_root,
            &meta,
            std::slice::from_ref(&database),
            target.namespace.as_deref(),
        )
        .await
        .map_err(status)?;
        // A name the cluster's map doesn't hold reaches the physical
        // database of that name.
        let database = match request.shadow {
            true => crate::daemon::ensure_shadow_database(
                &target.app_root,
                &daemon.secrets,
                &meta,
                target.namespace.as_deref(),
                &database,
            )
            .await
            .map_err(status)?,
            false => database,
        };
        let proxy_addr = format!("127.0.0.1:{}", daemon.proxy_port);
        Response::ok(v3::ConnectPostgresDatabaseResponse {
            dsn: proxy::proxy_dsn(&proxy_addr, &token, &database),
            ..Default::default()
        })
    }

    async fn proxy(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ProxyPostgresDatabasesRequest>,
    ) -> ServiceResult<ServiceStream<v3::CommandEvent>> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        if !request.env.is_empty() {
            return self.proxy_cloud(&target, &request).await;
        }
        let daemon = &self.daemon;
        let meta = app_meta(&daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        // A remapped database is not on the cluster: it is said where it is
        // instead of proxied.
        let servers = remapped_databases(&target.app_root, &self.daemon.secrets).map_err(status)?;
        let (remapped, databases): (Vec<String>, Vec<String>) = database_names(&meta)
            .into_iter()
            .partition(|db| servers.contains_key(db));
        if databases.is_empty() {
            return Err(ConnectError::failed_precondition(
                match remapped.is_empty() {
                    true => "this application has no SQL databases to proxy",
                    false => {
                        "this application's SQL databases are all remapped, by [resources.postgres] or \
                         for Local on the Encore Platform"
                    }
                },
            ));
        }
        let (_token, cluster) = ensure_and_register(
            &daemon.registry,
            &daemon.workspaces,
            &target.app_root,
            &meta,
            &databases,
            target.namespace.as_deref(),
        )
        .await
        .map_err(status)?;

        // Bind the requested port (0 lets the OS assign one).
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], request.port as u16));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| ConnectError::internal(format!("bind db proxy on {addr}: {e}")))?;
        let local = listener
            .local_addr()
            .map_err(|e| ConnectError::internal(format!("resolve db proxy address: {e}")))?;
        let cancel = tokio_util::sync::CancellationToken::new();
        tokio::spawn(proxy::serve(
            listener,
            FixedBouncer {
                cluster: std::sync::Arc::new(std::sync::Mutex::new(cluster)),
            },
            cancel.clone(),
        ));

        // Report the listening address and an example DSN per database, then
        // hold the stream open until the client disconnects, as an attached
        // client's is. The client going stops the proxy, and so does the
        // daemon's shutdown, so that a `db proxy` doesn't hold that up.
        let mut report = format!("dbproxy listening on {local}\n");
        for db in &databases {
            report.push_str(&format!(
                "  {db}: postgresql://{local}/{db}?sslmode=disable\n"
            ));
        }
        for db in &remapped {
            let crate::daemon::Remapped { server, by } = &servers[db];
            report.push_str(&format!(
                "  {db}: not proxied, remapped to {server} by {by}\n"
            ));
        }
        Ok(report_until_closed(report, daemon.shutdown.clone(), cancel))
    }

    async fn query(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::QueryPostgresDatabaseRequest>,
    ) -> ServiceResult<v3::QueryPostgresDatabaseResponse> {
        Response::ok(self.postgres_query(request.to_owned_message()).await?)
    }

    async fn execute(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ExecutePostgresStatementRequest>,
    ) -> ServiceResult<v3::ExecutePostgresStatementResponse> {
        let request = request.to_owned_message();
        let statement = request
            .statement
            .as_option()
            .ok_or_else(|| ConnectError::invalid_argument("the request has no statement"))?;
        let target = self.target(&request.workspace)?;
        let mut results = run(
            &self.daemon.workspaces,
            &target,
            &request.database,
            &[statement_of(statement)],
            false,
            request.read_only,
        )
        .await?;
        Response::ok(v3::ExecutePostgresStatementResponse {
            result: buffa::MessageField::some(result_of(results.remove(0))),
            ..Default::default()
        })
    }

    async fn transaction(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::PostgresTransactionRequest>,
    ) -> ServiceResult<v3::PostgresTransactionResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let statements: Vec<Statement> = request.statements.iter().map(statement_of).collect();
        let results = run(
            &self.daemon.workspaces,
            &target,
            &request.database,
            &statements,
            true,
            request.read_only,
        )
        .await?;
        Response::ok(v3::PostgresTransactionResponse {
            results: results.into_iter().map(result_of).collect(),
            ..Default::default()
        })
    }

    async fn migrations(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::PostgresMigrationsRequest>,
    ) -> ServiceResult<v3::PostgresMigrationsResponse> {
        Response::ok(self.postgres_migrations(request.to_owned_message()).await?)
    }

    async fn migrate(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::MigratePostgresDatabaseRequest>,
    ) -> ServiceResult<v3::MigratePostgresDatabaseResponse> {
        Response::ok(self.postgres_migrate(request.to_owned_message()).await?)
    }

    async fn reset(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ResetPostgresDatabasesRequest>,
    ) -> ServiceResult<v3::ResetPostgresDatabasesResponse> {
        Response::ok(self.postgres_reset(request.to_owned_message()).await?)
    }

    async fn upgrade(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::UpgradePostgresClusterRequest>,
    ) -> ServiceResult<v3::UpgradePostgresClusterResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        let config = ResolvedSettings::for_app(&target.app_root)
            .map_err(|err| ConnectError::internal(format!("load app config: {err}")))?;
        let driver = config.postgres_driver().map_err(|err| {
            ConnectError::invalid_argument(format!("postgres driver config: {err}"))
        })?;
        if !matches!(driver, encore_lib::settings::PostgresDriver::Native) {
            return Err(ConnectError::failed_precondition(
                "cluster upgrades are only supported with the native Postgres driver (Docker \
                 clusters keep their container image, and external clusters are managed by you)",
            ));
        }
        let cluster =
            crate::daemon::cluster_id_with_namespace(&target.app_root, target.namespace.as_deref());
        let native = crate::daemon::infra::postgres::NativeDriver::new();
        if native.earlier_build(&cluster).is_none() {
            return Response::ok(v3::UpgradePostgresClusterResponse {
                to: native.version().unwrap_or_default(),
                ..Default::default()
            });
        }
        // Nothing may use the cluster while its data is moved: the session is
        // stopped, and the cluster is stopped only if nothing else has a
        // connection open to it (`encore postgres shell`, a database client).
        let in_use = || {
            ConnectError::failed_precondition(
                "the Postgres cluster is in use; close any open connections (such as `encore \
                 postgres shell` or database clients) and try again",
            )
        };
        let mut stopped_session = false;
        if let Some(workspace) = self.daemon.workspaces.get(&target.app_root) {
            let torn_down = workspace
                .tear_down()
                .await
                .map_err(|err| ConnectError::internal(format!("stop the session: {err}")))?;
            stopped_session = true;
            if matches!(torn_down, crate::daemon::workspace::ClusterTornDown::InUse) {
                return Err(in_use());
            }
        }
        let driver: std::sync::Arc<dyn crate::daemon::infra::postgres::Driver> =
            std::sync::Arc::new(native.clone());
        match crate::daemon::infra::postgres::usage::ClusterUsage::global()
            .stop_now(&cluster, &driver)
            .await
            .map_err(|err| ConnectError::internal(format!("stop the cluster: {err}")))?
        {
            crate::daemon::infra::postgres::usage::StopOutcome::InUse => return Err(in_use()),
            crate::daemon::infra::postgres::usage::StopOutcome::Stopped
            | crate::daemon::infra::postgres::usage::StopOutcome::External => {}
        }
        match native.upgrade(&cluster).await {
            Ok(crate::daemon::infra::postgres::native::Upgrade::Upgraded { from, to }) => {
                Response::ok(v3::UpgradePostgresClusterResponse {
                    upgraded: true,
                    from,
                    to,
                    stopped_session,
                    ..Default::default()
                })
            }
            Ok(crate::daemon::infra::postgres::native::Upgrade::Current(to)) => {
                Response::ok(v3::UpgradePostgresClusterResponse {
                    to,
                    stopped_session,
                    ..Default::default()
                })
            }
            Err(err) => Err(ConnectError::failed_precondition(err.to_string())),
        }
    }
}

/// The handlers' work, for callers in the daemon that are not clients of
/// the API over the wire: the MCP server.
/// Streams `report` as a proxy's output, then holds the stream open until the
/// client disconnects, as an attached client's is. The client going stops the
/// proxy (`cancel`), and so does the daemon's `shutdown`, so that a proxy
/// doesn't hold that up.
fn report_until_closed(
    report: String,
    shutdown: tokio_util::sync::CancellationToken,
    cancel: tokio_util::sync::CancellationToken,
) -> Response<ServiceStream<v3::CommandEvent>> {
    use v3::__buffa::oneof::command_event::Msg;

    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tokio::spawn(async move {
        let output = v3::CommandEvent {
            msg: Some(Msg::Output(Box::new(v3::CommandOutput {
                stdout: report.into_bytes(),
                ..Default::default()
            }))),
            ..Default::default()
        };
        let _ = tx.send(Ok(output)).await;
        tokio::select! {
            _ = tx.closed() => {}
            _ = shutdown.cancelled() => {}
        }
        cancel.cancel();
    });
    Response::stream(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
}

/// The platform's name for a role.
fn cloud_role(role: Option<v3::PostgresCloudRole>) -> CloudRole {
    match role {
        Some(v3::PostgresCloudRole::POSTGRES_CLOUD_ROLE_WRITE) => CloudRole::Write,
        Some(v3::PostgresCloudRole::POSTGRES_CLOUD_ROLE_ADMIN) => CloudRole::Admin,
        Some(v3::PostgresCloudRole::POSTGRES_CLOUD_ROLE_SUPERUSER) => CloudRole::Superuser,
        Some(v3::PostgresCloudRole::POSTGRES_CLOUD_ROLE_UNSPECIFIED) | None => CloudRole::Read,
    }
}

/// Binds a local port for a cloud proxy: `port`, or one the OS picks for 0.
async fn bind_local(
    port: i32,
) -> Result<(tokio::net::TcpListener, std::net::SocketAddr), ConnectError> {
    let port = u16::try_from(port)
        .map_err(|_| ConnectError::invalid_argument(format!("{port} is not a TCP port")))?;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| ConnectError::internal(format!("bind db proxy on {addr}: {e}")))?;
    let local = listener
        .local_addr()
        .map_err(|e| ConnectError::internal(format!("resolve db proxy address: {e}")))?;
    Ok((listener, local))
}

impl Api {
    /// Gets ready to reach `env`'s databases on Encore Cloud for `target`'s
    /// app: it must be linked, and this machine logged in. Checked here so
    /// that the command says so, rather than every connection's client.
    async fn cloud_databases(
        &self,
        target: &Target,
        env: &str,
        role: CloudRole,
        password: Option<String>,
    ) -> Result<cloud::CloudDatabases, ConnectError> {
        if target.namespace.is_some() {
            return Err(ConnectError::invalid_argument(
                "an infra namespace is local: it cannot be combined with a deployed environment",
            ));
        }
        let app_root = target.app_root.clone();
        let app_id = tokio::task::spawn_blocking(move || {
            encore_lib::manifest::AppManifest::load(&app_root).map(|manifest| manifest.app_id)
        })
        .await
        .map_err(|err| ConnectError::internal(err.to_string()))?
        .map_err(|err| ConnectError::failed_precondition(err.to_string()))?;
        if app_id.is_empty() {
            return Err(ConnectError::failed_precondition(
                "this app is not linked to the Encore Platform: run `encore platform link` first",
            ));
        }

        let unavailable = |err: &dyn std::fmt::Display| ConnectError::unavailable(err.to_string());
        let client = PlatformConfig::from_env(VERSION.as_str())
            .and_then(PlatformClient::new)
            .map_err(|err| unavailable(&err))?;
        // Read on every request, as `Apps.Deployed` does: `encore auth login`
        // and `logout` change the file under a running daemon.
        let store = CredentialStore::from_env().map_err(|err| unavailable(&err))?;
        let tokens = TokenSource::new(store, client.clone());
        tokens.access_token().await.map_err(|err| match err {
            AuthError::NotLoggedIn | AuthError::SessionExpired => ConnectError::unauthenticated(
                format!("{err}: run `encore auth login` to connect to the Encore Platform"),
            ),
            other => unavailable(&other),
        })?;

        Ok(cloud::CloudDatabases {
            client,
            tokens,
            app_id,
            env: env.to_owned(),
            role,
            password,
        })
    }

    /// `Connect` to a database on Encore Cloud: a listener of its own, which
    /// only the password in the connection string it returns gets through.
    async fn connect_cloud(
        &self,
        target: &Target,
        request: &v3::ConnectPostgresDatabaseRequest,
    ) -> Result<v3::ConnectPostgresDatabaseResponse, ConnectError> {
        if request.shadow {
            return Err(ConnectError::invalid_argument(
                "a shadow database is local: it cannot be combined with a deployed environment",
            ));
        }
        if request.database.is_empty() {
            return Err(ConnectError::invalid_argument(
                "name the database to connect to in the deployed environment",
            ));
        }
        let password = uuid::Uuid::new_v4().simple().to_string();
        let databases = self
            .cloud_databases(
                target,
                &request.env,
                cloud_role(request.role.as_known()),
                Some(password.clone()),
            )
            .await?;
        let (listener, local) = bind_local(0).await?;
        tokio::spawn(cloud::serve(
            listener,
            std::sync::Arc::new(databases),
            Some(cloud::IDLE),
            self.daemon.shutdown.clone(),
        ));
        Ok(v3::ConnectPostgresDatabaseResponse {
            // As `proxy_dsn` does, unescaped: an Encore name is an identifier.
            dsn: format!(
                "postgresql://encore:{password}@{local}/{database}?sslmode=disable",
                database = request.database,
            ),
            ..Default::default()
        })
    }

    /// `Proxy` to the databases of an environment on Encore Cloud.
    async fn proxy_cloud(
        &self,
        target: &Target,
        request: &v3::ProxyPostgresDatabasesRequest,
    ) -> ServiceResult<ServiceStream<v3::CommandEvent>> {
        let role = cloud_role(request.role.as_known());
        let databases = self
            .cloud_databases(target, &request.env, role, None)
            .await?;
        let (listener, local) = bind_local(request.port).await?;
        // The environment's databases are the platform's to know, so the
        // connection string is a pattern rather than one per database.
        let report = format!(
            "dbproxy listening on {local}, connecting to {app}'s {env:?} environment as {role}\n  \
             postgresql://{local}/<database>?sslmode=disable\n",
            app = databases.app_id,
            env = request.env,
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        tokio::spawn(cloud::serve(
            listener,
            std::sync::Arc::new(databases),
            None,
            cancel.clone(),
        ));
        Ok(report_until_closed(
            report,
            self.daemon.shutdown.clone(),
            cancel,
        ))
    }
    pub(crate) async fn postgres_migrations(
        &self,
        request: v3::PostgresMigrationsRequest,
    ) -> Result<v3::PostgresMigrationsResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let app = crate::daemon::app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        // The cluster is asked if it is running and left alone if it is not,
        // unless the client wants an answer rather than a look.
        if request.start {
            crate::daemon::ensure_cluster(&target.app_root, target.namespace.as_deref())
                .await
                .map_err(status)?;
        }
        let config = ResolvedSettings::for_app(&target.app_root)
            .map_err(|err| ConnectError::internal(format!("load app config: {err}")))?;
        let driver = config.postgres_driver().map_err(|err| {
            ConnectError::invalid_argument(format!("postgres driver config: {err}"))
        })?;
        let bindings = crate::daemon::external_databases::resource_bindings(
            &target.app_root,
            &config,
            &self.daemon.secrets,
        )
        .unwrap_or_default();
        let infra = InfraManager::from_config(&driver);
        let cluster =
            crate::daemon::cluster_id_with_namespace(&target.app_root, target.namespace.as_deref());
        let databases: Vec<v3::PostgresDatabaseMigrations> = database_migrations(
            &app.data,
            &app.repo,
            &infra,
            &cluster,
            &bindings,
            request.sql,
        )
        .await
        .into_iter()
        .filter(|database| request.database.is_empty() || database.database == request.database)
        .collect();
        if databases.is_empty() && !request.database.is_empty() {
            return Err(ConnectError::not_found(format!(
                "database {:?} not found in this application",
                request.database
            )));
        }
        Ok(v3::PostgresMigrationsResponse {
            databases,
            ..Default::default()
        })
    }

    pub(crate) async fn postgres_migrate(
        &self,
        request: v3::MigratePostgresDatabaseRequest,
    ) -> Result<v3::MigratePostgresDatabaseResponse, ConnectError> {
        use v3::migrate_postgres_database_request::Operation;

        let target = self.target(&request.workspace)?;
        let workspaces = &self.daemon.workspaces;
        let meta = app_meta(workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let database = resolve_db_name(&meta, &request.database).map_err(status)?;
        refuse_remapped(&target.app_root, &self.daemon.secrets, &database).map_err(status)?;
        // For UP and DOWN, a count of 0 (or none) means all of them.
        let steps = request.count.filter(|&c| c > 0).map(|c| c as u64);
        let op = match request.operation.as_known() {
            Some(Operation::OPERATION_UP) => MigrateOp::Up(steps),
            Some(Operation::OPERATION_DOWN) => MigrateOp::Down(steps),
            Some(Operation::OPERATION_TO) => {
                MigrateOp::To(request.count.filter(|&c| c >= 0).ok_or_else(|| {
                    ConnectError::invalid_argument("`--to` requires a non-negative version")
                })? as u64)
            }
            Some(Operation::OPERATION_SET) => MigrateOp::Set(
                request
                    .count
                    .ok_or_else(|| ConnectError::invalid_argument("`--set` requires a version"))?,
            ),
            _ => {
                return Err(ConnectError::invalid_argument(
                    "no migration operation specified",
                ));
            }
        };

        // Up to the latest is what the checkout's session does to start the
        // database: it does it, and says so. Any other move is this one's,
        // and the session is told, for what it says is pending.
        let namespace = target.namespace.as_deref();
        let session = session_for(workspaces, &target.app_root, namespace);
        if let (Some(session), MigrateOp::Up(None)) = (&session, &op) {
            session
                .control()
                .migrate_database(&database)
                .await
                .map_err(|err| {
                    ConnectError::unavailable(format!("migrate database {database:?}: {err}"))
                })?;
        }
        let resolved = ensure_database_for(&target.app_root, &meta, &database, namespace)
            .await
            .map_err(status)?;
        let migrated = run_migration(&resolved.setup(), op).await;
        if let Some(session) = &session {
            session.control().migrations_moved().await;
        }
        let (version, dirty) = migrated.map_err(|e| ConnectError::internal(e.to_string()))?;
        Ok(v3::MigratePostgresDatabaseResponse {
            version,
            dirty,
            ..Default::default()
        })
    }

    pub(crate) async fn postgres_reset(
        &self,
        request: v3::ResetPostgresDatabasesRequest,
    ) -> Result<v3::ResetPostgresDatabasesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let workspaces = &self.daemon.workspaces;
        let meta = app_meta(workspaces, &target.app_root)
            .await
            .map_err(status)?;
        // `--all` leaves a remapped database be, and naming one is refused:
        // it is not on the cluster, so not Encore's to reset. With only
        // remapped ones, `--all` resets none, which is said as such rather
        // than as the app having no databases.
        let mut databases =
            reset_targets(&meta, &request.databases, request.all).map_err(status)?;
        match request.all {
            true => {
                let remapped =
                    remapped_databases(&target.app_root, &self.daemon.secrets).map_err(status)?;
                let declared = databases.len();
                databases.retain(|db| !remapped.contains_key(db));
                if databases.is_empty() && declared > 0 {
                    return Err(ConnectError::failed_precondition(
                        "all SQL databases in this application are remapped (by `[resources.postgres]` \
                         or for Local on the Encore Platform), so none are managed by Encore to reset",
                    ));
                }
            }
            false => {
                for db in &databases {
                    refuse_remapped(&target.app_root, &self.daemon.secrets, db).map_err(status)?;
                }
            }
        }

        let namespace = target.namespace.as_deref();
        let (infra, cluster_id, conn) = ensure_cluster(&target.app_root, namespace)
            .await
            .map_err(status)?;
        let driver_meta = infra.postgres().meta();
        for db in &databases {
            let cloud_name = cloud_database_name(driver_meta, &cluster_id, db);
            let migrations = migrations_for(&meta, db);
            let setup = database_setup(
                &conn,
                &cloud_name,
                migrations.as_ref(),
                DatabaseRoles::for_driver(driver_meta, db),
            );
            let recreated = recreate_database(&setup).await;
            // Recreated, it has every migration applied; failing part-way, it
            // may have none.
            if let Some(session) = session_for(workspaces, &target.app_root, namespace) {
                session.control().migrations_moved().await;
            }
            recreated.map_err(|e| ConnectError::internal(format!("reset database {db:?}: {e}")))?;
        }
        Ok(v3::ResetPostgresDatabasesResponse {
            databases,
            ..Default::default()
        })
    }

    /// The databases the app of `request`'s workspace declares, and the
    /// servers they are on.
    pub(crate) async fn postgres_list(
        &self,
        request: v3::ListPostgresDatabasesRequest,
    ) -> Result<v3::ListPostgresDatabasesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let meta = app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let databases = database_names(&meta);
        let servers =
            database_servers(&target, &self.daemon.secrets, &databases).unwrap_or_default();
        Ok(v3::ListPostgresDatabasesResponse {
            databases,
            servers,
            ..Default::default()
        })
    }

    /// Runs one query against a database, answering with what `psql` would
    /// print. The database is queried as the app's services find it: started,
    /// by the checkout's session if it has one open, and migrated.
    pub(crate) async fn postgres_query(
        &self,
        request: v3::QueryPostgresDatabaseRequest,
    ) -> Result<v3::QueryPostgresDatabaseResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let workspaces = &self.daemon.workspaces;
        let meta = app_meta(workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let database = resolve_db_name(&meta, &request.database).map_err(status)?;
        refuse_remapped(&target.app_root, &self.daemon.secrets, &database).map_err(status)?;
        let namespace = target.namespace.as_deref();
        if let Some(started) =
            start_in_session(workspaces, &target.app_root, namespace, &database).await
        {
            started.map_err(status)?;
        }
        let resolved = ensure_database_for(&target.app_root, &meta, &database, namespace)
            .await
            .map_err(status)?;
        let result = run_query(&resolved.setup(), &request.query, request.read_only)
            .await
            .map_err(|e| ConnectError::internal(e.to_string()))?;
        Ok(v3::QueryPostgresDatabaseResponse {
            output: result.format(),
            ..Default::default()
        })
    }
}

/// Runs `statements` against the database `database` of `target`'s app,
/// which is started, created and migrated first if it is not: as the app's
/// own services find it.
async fn run(
    workspaces: &std::sync::Arc<crate::daemon::workspace::Registry>,
    target: &Target,
    database: &str,
    statements: &[Statement],
    transaction: bool,
    read_only: bool,
) -> Result<Vec<StatementResult>, ConnectError> {
    run_at(
        workspaces,
        &target.app_root,
        target.namespace.as_deref(),
        database,
        statements,
        transaction,
        read_only,
    )
    .await
}

/// [`run`], for the app at `app_root` in the infra namespace `namespace` (its
/// own when `None`). An empty `database` is the app's only one. The database is
/// started by the checkout's session when it has one open (see `workspaces`).
pub(crate) async fn run_at(
    workspaces: &std::sync::Arc<crate::daemon::workspace::Registry>,
    app_root: &std::path::Path,
    namespace: Option<&str>,
    database: &str,
    statements: &[Statement],
    transaction: bool,
    read_only: bool,
) -> Result<Vec<StatementResult>, ConnectError> {
    let app = crate::daemon::app_meta(workspaces, app_root)
        .await
        .map_err(status)?;
    let database = crate::daemon::resolve_db_name(&app, database).map_err(status)?;
    refuse_remapped(app_root, workspaces.secrets(), &database).map_err(status)?;
    let resolved =
        crate::daemon::provisioned_database(workspaces, app_root, &app, &database, namespace)
            .await
            .map_err(status)?;
    run_statements(&resolved.setup(), statements, transaction, read_only)
        .await
        .map_err(|err| match err {
            // What Postgres said is about the SQL, and is the caller's to fix.
            StatementError::Sql(err) => match err.as_db_error() {
                Some(db) => ConnectError::invalid_argument(db.to_string()),
                None => ConnectError::unavailable(format!("run the statement: {err}")),
            },
            StatementError::Connect(err) => ConnectError::unavailable(err.to_string()),
        })
}

fn statement_of(statement: &v3::PostgresStatement) -> Statement {
    Statement {
        sql: statement.sql.clone(),
        params: statement
            .params
            .iter()
            .map(|param| param.text.clone())
            .collect(),
    }
}

fn result_of(result: StatementResult) -> v3::PostgresResult {
    let value = |text: Option<String>| v3::PostgresValue {
        text,
        ..Default::default()
    };
    v3::PostgresResult {
        columns: result
            .columns
            .into_iter()
            .map(|column| v3::PostgresColumn {
                name: column.name,
                type_oid: column.type_oid,
                type_name: column.type_name,
                table_oid: column.table_oid.unwrap_or(0),
                column_id: column.column_id.unwrap_or(0).into(),
                ..Default::default()
            })
            .collect(),
        rows: result
            .rows
            .into_iter()
            .map(|row| v3::PostgresRow {
                values: row.into_iter().map(value).collect(),
                ..Default::default()
            })
            .collect(),
        rows_affected: result.rows_affected,
        ..Default::default()
    }
}

/// Where each database is served from, by the app's settings. `None` if they
/// can't be read.
fn database_servers(
    target: &Target,
    secrets: &crate::daemon::secrets::SecretManager,
    databases: &[String],
) -> Option<Vec<v3::PostgresDatabaseServer>> {
    let settings = ResolvedSettings::for_app(&target.app_root).ok()?;
    let driver = settings.postgres_driver().ok()?;
    let bindings =
        crate::daemon::external_databases::resource_bindings(&target.app_root, &settings, secrets)
            .ok()?;
    let cluster =
        crate::daemon::cluster_id_with_namespace(&target.app_root, target.namespace.as_deref());
    Some(servers_of(databases, &driver, &bindings, &cluster))
}

/// Where each database is served from: a remapped database from the server
/// its `[resources.postgres]` entry names, any other from the cluster the
/// Postgres driver provides.
fn servers_of(
    databases: &[String],
    driver: &encore_lib::settings::PostgresDriver,
    bindings: &encore_lib::settings::ResourceBindings,
    cluster: &ClusterId,
) -> Vec<v3::PostgresDatabaseServer> {
    use crate::daemon::infra::postgres::{NativeDriver, docker};
    use encore_lib::settings::{PostgresDriver as Driver, SqlBinding};
    use v3::postgres_database_server::Server;

    let meta = InfraManager::from_config(driver).postgres().meta();
    let external = |host: &str, remapped: bool| {
        Server::External(Box::new(v3::PostgresExternalServer {
            host: host.to_string(),
            remapped,
            ..Default::default()
        }))
    };
    let native = matches!(driver, Driver::Native).then(|| {
        let native = NativeDriver::new();
        v3::PostgresNativeServer {
            data_dir: native.data_dir(cluster).to_string_lossy().into_owned(),
            socket_dir: native
                .socket_dir(cluster)
                .map(|dir| dir.to_string_lossy().into_owned())
                .unwrap_or_default(),
            version: native.version().unwrap_or_default(),
            ..Default::default()
        }
    });
    databases
        .iter()
        .map(|name| {
            let (server_database, server) = match (bindings.postgres.get(name), driver) {
                (Some(SqlBinding::Postgres { host, database, .. }), _) => {
                    (database.clone(), external(host, true))
                }
                (None, Driver::External { host, .. }) => (
                    cloud_database_name(meta, cluster, name),
                    external(host, false),
                ),
                (None, Driver::Docker) => (
                    cloud_database_name(meta, cluster, name),
                    Server::Docker(Box::new(v3::PostgresDockerServer {
                        container: docker::container_name(cluster),
                        image: docker::IMAGE.to_string(),
                        ..Default::default()
                    })),
                ),
                (None, Driver::Native) => (
                    cloud_database_name(meta, cluster, name),
                    Server::Native(Box::new(native.clone().unwrap_or_default())),
                ),
            };
            v3::PostgresDatabaseServer {
                database: name.clone(),
                server_database,
                server: Some(server),
                ..Default::default()
            }
        })
        .collect()
}

/// Each SQL database's migrations, newest first, and the version its schema
/// is at: none when nothing is applied, or the cluster or the database is not
/// there to ask. A database bound to a server of the developer's own is not
/// asked about: the run doesn't migrate it, and the cluster doesn't hold it.
/// With `sql`, each migration's SQL too. Starts nothing.
async fn database_migrations(
    data: &Data,
    repo: &RepoInfo,
    infra: &InfraManager,
    cluster_id: &ClusterId,
    bindings: &encore_lib::settings::ResourceBindings,
    sql: bool,
) -> Vec<v3::PostgresDatabaseMigrations> {
    let Some(resources) = data.resources.as_ref() else {
        return Vec::new();
    };
    if resources.sql_databases.is_empty() {
        return Vec::new();
    }

    // The cluster may not be running (no service has needed it yet); then every
    // database simply has nothing applied.
    let status = infra.postgres_cluster_status(cluster_id).await.ok();
    let driver_meta = infra.postgres().meta();

    // Stable, name-sorted order so a listing doesn't reshuffle.
    let mut names: Vec<&String> = resources.sql_databases.keys().collect();
    names.sort();

    let mut databases = Vec::with_capacity(names.len());
    for name in names {
        // A database with no migrations has none to report. Its def may
        // still be there, for its doc comment.
        let Some(def) = resources.sql_databases[name]
            .def
            .as_ref()
            .filter(|def| !def.migrations.is_empty())
        else {
            continue;
        };
        let (applied, exists) = match &status {
            _ if bindings.postgres.contains_key(name) => (None, None),
            Some(status) => {
                let cloud_name = cloud_database_name(driver_meta, cluster_id, name);
                let applied = applied_versions(status, &cloud_name).await;
                // A database with a version recorded is there; only one
                // without is worth the extra connection to ask.
                let exists = match applied {
                    Some(_) => Some(true),
                    None => database_exists(status, &cloud_name).await,
                };
                (applied, exists)
            }
            None => (None, None),
        };
        databases.push(v3::PostgresDatabaseMigrations {
            exists,
            ..database_migrations_of(repo, name, def, applied, sql)
        });
    }
    databases
}

/// Reads each `(version, dirty)` recorded in a database's
/// `schema_migrations` table: one row, or one per migration applied for a
/// database whose migrations may be added out of order. Returns `None` if the
/// cluster isn't running, the database doesn't exist yet, or the table is
/// absent — all "nothing applied" cases.
async fn applied_versions(status: &ClusterStatus, cloud_name: &str) -> Option<Vec<(i64, bool)>> {
    let config = status.config.as_ref()?;
    let uri = status.conn_uri(cloud_name, &config.superuser)?;
    let mut connect: tokio_postgres::Config = uri.parse().ok()?;
    apply_server(&mut connect, &config.host, config.tls).ok()?;
    let (client, connection) = connect.connect(cluster_tls()).await.ok()?;
    tokio::spawn(connection);
    let rows = client
        .query("SELECT version, dirty FROM schema_migrations", &[])
        .await
        .ok()?;
    Some(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// Whether the database has been created in the cluster; `None` if the
/// cluster can't be asked.
async fn database_exists(status: &ClusterStatus, cloud_name: &str) -> Option<bool> {
    let config = status.config.as_ref()?;
    let setup = DatabaseSetup {
        host: &config.host,
        superuser_username: &config.superuser.username,
        superuser_password: &config.superuser.password,
        root_database: &config.root_database,
        tls: config.tls,
        cloud_name,
        migrations: None,
        roles: None,
    };
    crate::daemon::infra::postgres::setup::database_exists(&setup)
        .await
        .ok()
}

/// One database's migrations (newest first), mirroring the v1 daemon's
/// `buildMigrationHistory`: a migration is applied if its number is a
/// recorded version and not dirty; for sequential databases, every migration
/// below an applied one is implicitly applied too.
///
/// A migration is its up file. Its down file, which the metadata lists as a
/// migration of its own number, is reported as part of it.
fn database_migrations_of(
    repo: &RepoInfo,
    db_name: &str,
    def: &SqlDatabaseDef,
    applied: Option<Vec<(i64, bool)>>,
    sql: bool,
) -> v3::PostgresDatabaseMigrations {
    // The version table holds a single row, or one per migration applied out
    // of order. A version below zero is the table's way of saying none.
    let applied: std::collections::BTreeMap<u64, bool> = applied
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(version, dirty)| Some((u64::try_from(version).ok()?, dirty)))
        .collect();

    let downs: std::collections::HashMap<u64, &DbMigration> = def
        .migrations
        .iter()
        .filter(|m| !m.is_up)
        .map(|m| (m.number, m))
        .collect();
    let mut migrations: Vec<&DbMigration> = def.migrations.iter().filter(|m| m.is_up).collect();
    migrations.sort_by_key(|m| std::cmp::Reverse(m.number));

    let mut implicitly_applied = false;
    let migrations = migrations
        .into_iter()
        .map(|m| {
            let is_applied = applied.get(&m.number) == Some(&false);
            if is_applied && !def.allow_non_sequential_migrations {
                implicitly_applied = true;
            }
            let down = downs.get(&m.number).copied();
            v3::PostgresMigration {
                number: m.number,
                filename: migration_filename(repo, def, m),
                description: m.description.clone(),
                applied: is_applied || implicitly_applied,
                down_filename: down
                    .map(|down| migration_filename(repo, def, down))
                    .unwrap_or_default(),
                sql: if sql { migration_sql(repo, m) } else { None },
                down_sql: if sql {
                    down.and_then(|down| migration_sql(repo, down))
                } else {
                    None
                },
                ..Default::default()
            }
        })
        .collect();

    v3::PostgresDatabaseMigrations {
        database: db_name.to_string(),
        version: applied.keys().next_back().copied(),
        dirty: applied.values().any(|dirty| *dirty),
        migrations,
        ..Default::default()
    }
}

/// Resolves a migration's on-disk filename from its source `PathRef` via the
/// repo's source index (the same path resolution the run uses): relative to
/// the migrations directory, as Prisma's `<name>/migration.sql` are told
/// apart. Empty if it can't be resolved.
fn migration_filename(repo: &RepoInfo, def: &SqlDatabaseDef, migration: &DbMigration) -> String {
    let dir = def
        .migrations_dir
        .as_ref()
        .zip(repo.source_index.as_ref())
        .and_then(|(dir, index)| encore_parser::source_index::resolve(index, dir));
    migration_path(repo, migration)
        .and_then(
            |path| match dir.as_deref().and_then(|dir| path.strip_prefix(dir).ok()) {
                Some(relative) => Some(relative.to_string_lossy().into_owned()),
                None => Some(path.file_name()?.to_string_lossy().into_owned()),
            },
        )
        .unwrap_or_default()
}

/// A migration file's SQL, as it is on disk now. `None` if it can't be read.
fn migration_sql(repo: &RepoInfo, migration: &DbMigration) -> Option<String> {
    std::fs::read_to_string(migration_path(repo, migration)?).ok()
}

fn migration_path(repo: &RepoInfo, migration: &DbMigration) -> Option<std::path::PathBuf> {
    let file_ref = migration.file.as_ref()?;
    let index = repo.source_index.as_ref()?;
    encore_parser::source_index::resolve(index, file_ref)
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_lib::source_index::IndexBuilder;

    /// A database whose migrations directory holds `files` (name, SQL), as the
    /// parser describes it, with the repo its paths resolve against.
    fn database(files: &[(&str, &str)]) -> (tempfile::TempDir, RepoInfo, SqlDatabaseDef) {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = IndexBuilder::new();
        let mut migrations = Vec::new();
        for (name, sql) in files {
            let path = dir.path().join(name);
            std::fs::write(&path, sql).unwrap();
            let (number, rest) = name.split_once('_').unwrap();
            migrations.push(DbMigration {
                file: paths.intern(&path),
                number: number.parse().unwrap(),
                description: rest.split('.').next().unwrap().to_string(),
                is_up: name.contains(".up."),
                ..Default::default()
            });
        }
        let repo = RepoInfo {
            source_index: Some(paths.finish()),
            ..Default::default()
        };
        let def = SqlDatabaseDef {
            migrations,
            ..Default::default()
        };
        (dir, repo, def)
    }

    const FILES: &[(&str, &str)] = &[
        ("1_create_users.up.sql", "CREATE TABLE users (id INT);"),
        ("2_add_email.up.sql", "ALTER TABLE users ADD email TEXT;"),
        ("2_add_email.down.sql", "ALTER TABLE users DROP email;"),
        ("3_add_bio.up.sql", "ALTER TABLE users ADD bio TEXT;"),
        ("3_add_bio.down.sql", "ALTER TABLE users DROP bio;"),
    ];

    #[test]
    fn a_migration_is_its_up_file_with_its_down_file_beside_it() {
        let (_dir, repo, def) = database(FILES);
        let listed = database_migrations_of(&repo, "users", &def, Some(vec![(2, false)]), false);

        let numbered: Vec<(u64, &str, &str, bool)> = listed
            .migrations
            .iter()
            .map(|m| {
                (
                    m.number,
                    m.filename.as_str(),
                    m.down_filename.as_str(),
                    m.applied,
                )
            })
            .collect();
        assert_eq!(
            numbered,
            [
                (3, "3_add_bio.up.sql", "3_add_bio.down.sql", false),
                (2, "2_add_email.up.sql", "2_add_email.down.sql", true),
                (1, "1_create_users.up.sql", "", true),
            ]
        );
        // So one migration is pending, not its down file as well.
        assert_eq!(listed.migrations.iter().filter(|m| !m.applied).count(), 1);
        // The SQL is only read when asked for.
        assert!(
            listed
                .migrations
                .iter()
                .all(|m| m.sql.is_none() && m.down_sql.is_none())
        );
    }

    #[test]
    fn a_database_is_served_by_the_driver_unless_it_is_remapped() {
        use encore_lib::settings::{PostgresDriver, ResourceBindings, SqlBinding};
        use v3::postgres_database_server::Server;

        let cluster = ClusterId::new("app", crate::daemon::infra::postgres::ClusterType::Run);
        let databases = ["orders".to_string(), "users".to_string()];
        let mut bindings = ResourceBindings::default();
        bindings.postgres.insert(
            "users".to_string(),
            SqlBinding::Postgres {
                host: "db.example.com:5432".to_string(),
                database: "users_prod".to_string(),
                user: None,
                password: None,
                sslmode: None,
            },
        );

        let servers = servers_of(&databases, &PostgresDriver::Docker, &bindings, &cluster);
        assert_eq!(servers[0].database, "orders");
        assert_eq!(servers[0].server_database, "orders");
        match servers[0].server.as_ref() {
            Some(Server::Docker(docker)) => {
                assert_eq!(
                    docker.container,
                    crate::daemon::infra::postgres::docker::container_name(&cluster)
                );
                assert_eq!(docker.image, crate::daemon::infra::postgres::docker::IMAGE);
            }
            other => panic!("orders is in the local cluster, not {other:?}"),
        }
        assert_eq!(servers[1].server_database, "users_prod");
        match servers[1].server.as_ref() {
            Some(Server::External(external)) => {
                assert_eq!(external.host, "db.example.com:5432");
                assert!(external.remapped);
            }
            other => panic!("users is remapped, not {other:?}"),
        }

        // With an external driver, every database not remapped is on its
        // server, under a name that keeps it apart from other apps'.
        let driver = PostgresDriver::External {
            host: "localhost:5432".to_string(),
            database: None,
            superuser_username: None,
            superuser_password: None,
            sslmode: None,
        };
        let servers = servers_of(&databases, &driver, &ResourceBindings::default(), &cluster);
        match servers[0].server.as_ref() {
            Some(Server::External(external)) => {
                assert_eq!(external.host, "localhost:5432");
                assert!(!external.remapped);
            }
            other => panic!("orders is on the driver's server, not {other:?}"),
        }
        assert_ne!(servers[0].server_database, "orders");

        // With the native driver, a database is in the cluster's own data
        // directory, served on a socket.
        let servers = servers_of(
            &databases,
            &PostgresDriver::Native,
            &ResourceBindings::default(),
            &cluster,
        );
        assert_eq!(servers[0].server_database, "orders");
        match servers[0].server.as_ref() {
            Some(Server::Native(native)) => {
                let driver = crate::daemon::infra::postgres::NativeDriver::new();
                assert_eq!(native.data_dir, driver.data_dir(&cluster).to_string_lossy());
                let socket_dir = driver.socket_dir(&cluster);
                assert_eq!(
                    native.socket_dir,
                    socket_dir.map_or(String::new(), |dir| dir.to_string_lossy().into_owned())
                );
                assert!(
                    std::path::Path::new(&native.data_dir).ends_with("app/default/data"),
                    "{}",
                    native.data_dir
                );
            }
            other => panic!("orders is in the native cluster, not {other:?}"),
        }
    }

    #[test]
    fn a_migrations_sql_is_read_from_its_files_when_asked_for() {
        let (_dir, repo, def) = database(FILES);
        let listed = database_migrations_of(&repo, "users", &def, None, true);

        let bio = &listed.migrations[0];
        assert_eq!(bio.sql.as_deref(), Some("ALTER TABLE users ADD bio TEXT;"));
        assert_eq!(bio.down_sql.as_deref(), Some("ALTER TABLE users DROP bio;"));
        let users = &listed.migrations[2];
        assert_eq!(users.sql.as_deref(), Some("CREATE TABLE users (id INT);"));
        assert_eq!(users.down_sql, None);
    }
}
