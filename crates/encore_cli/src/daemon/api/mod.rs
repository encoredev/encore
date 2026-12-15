//! The daemon's API (`encore.daemon.v3`), served to every client from one set
//! of handlers: to the CLI as gRPC over the local socket, and to the dev
//! dashboard as Connect over localhost (see [`web`]).
//!
//! Beside it on the socket, `encore.daemon.v2` serves the SDK core alone: the
//! orchestration streams its runtime opens under `encore test` and
//! `encore exec`. That package's other file holds the daemon's own messages —
//! a run's, a build's, a workspace's state — which the handlers here work with.
//! Those this API carries are the same on the wire as their counterparts here
//! (they were carried over with their field numbers), so turning one into the
//! other is an encode and a decode ([`up`], [`down`]).

mod apps;
mod bug_reports;
mod builds;
pub(crate) mod clickhouse;
mod components;
pub(crate) mod configs;
mod cors;
mod host;
mod jobs;
mod mcp_clients;
mod migrations;
mod namespaces;
mod objects;
mod policies;
pub(crate) mod postgres;
mod product_telemetry;
mod pubsub;
mod redis;
mod requests;
mod secrets;
mod sessions;
pub mod signed;
mod telemetry;
pub mod web;
mod workspaces;

use std::convert::Infallible;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use connectrpc::{ConnectError, ConnectRpcService, ErrorCode, Protocol};
use encore_daemon_api as v3;
use encore_os::ipc::UnixStream;
use tonic::service::{AxumBody, Routes};
use v3::__buffa::oneof::workspace_ref::By;
use v3::{
    AppsExt, BugReportsExt, BuildsExt, ClickHouseDatabasesExt, ComponentsExt, ConfigsExt, CorsExt,
    HostExt, JobsExt, McpClientsExt, MigrationsExt, NamespacesExt, ObjectsExt, PoliciesExt,
    PostgresDatabasesExt, ProductTelemetryExt, PubSubExt, RedisDatabasesExt, SecretsExt,
    SessionsExt, TelemetryExt, WorkspacesExt,
};

use super::app_registry::{self, AppRegistry};
use super::bug_reports::BugReports;
use super::mcp::clients::Clients as McpClients;
use super::{DaemonService, appref};

/// What the API is served from: the daemon, and what only the API needs.
///
/// Work that goes on between requests, which a restart of the daemon would
/// stop, is checked in `Api::idle` (see `host.rs`).
#[derive(Clone)]
pub struct Api {
    daemon: DaemonService,
    /// The apps on this machine. `None` when the daemon has no management
    /// database: an app can then only be named by its root.
    apps: Option<Arc<AppRegistry>>,
    /// What object URLs are signed with, and checked against.
    urls: Arc<signed::ObjectUrls>,
    /// The record of which MCP clients have used which checkout. `None`
    /// without a management database, as for `apps`.
    mcp_clients: Option<Arc<McpClients>>,
    /// The bug reports filed from this machine. `None` without a management
    /// database, as for `apps`.
    bug_reports: Option<Arc<BugReports>>,
    /// Where the daemon serves HTTP ("http://127.0.0.1:9400"), once it does.
    http: Arc<std::sync::OnceLock<String>>,
    /// The migrations onto the Encore Cloud SDK (`encore migrate`). `None` without a
    /// management database, as for `apps`: a migration keeps what is this
    /// machine's there.
    migrations: Option<Arc<super::migrate::Migrations>>,
    /// The pictures of frontends being taken and lately taken
    /// (`Workspaces.Screenshot`).
    screenshots: Arc<super::screenshot::Shots>,
    /// The requests in flight on the local socket, for `Host.Version` to say
    /// whether a restart would cut one off.
    requests: requests::Requests,
}

impl Api {
    /// The daemon the API is served from.
    pub(crate) fn daemon(&self) -> &DaemonService {
        &self.daemon
    }

    /// The apps on this machine, when the daemon keeps a record of them.
    pub(crate) fn app_registry(&self) -> Option<&Arc<AppRegistry>> {
        self.apps.as_ref()
    }

    /// The record of which MCP clients have used which checkout, when the
    /// daemon keeps one.
    pub(crate) fn mcp_clients(&self) -> Option<&Arc<McpClients>> {
        self.mcp_clients.as_ref()
    }

    /// The bug reports filed from this machine, when the daemon keeps a
    /// record of them.
    pub(crate) fn bug_reports(&self) -> Option<&Arc<BugReports>> {
        self.bug_reports.as_ref()
    }

    pub fn new(daemon: DaemonService, apps: Option<Arc<AppRegistry>>) -> Self {
        let mcp_clients = apps
            .as_ref()
            .map(|apps| Arc::new(McpClients::new(apps.store().clone())));
        let bug_reports = apps
            .as_ref()
            .map(|apps| Arc::new(BugReports::new(apps.store().clone())));
        let http: Arc<std::sync::OnceLock<String>> = Arc::default();
        let migrations = apps.as_ref().map(|registry| {
            Arc::new(super::migrate::Migrations::new(
                daemon.clone(),
                registry.store().clone(),
                apps.clone(),
                http.clone(),
            ))
        });
        Self {
            daemon,
            apps,
            mcp_clients,
            bug_reports,
            urls: Arc::new(signed::ObjectUrls::ephemeral()),
            http,
            migrations,
            screenshots: Arc::default(),
            requests: requests::Requests::default(),
        }
    }

    /// The migrations onto the Encore Cloud SDK, when the daemon keeps a record of
    /// apps.
    pub(crate) fn migrations(&self) -> Option<&Arc<super::migrate::Migrations>> {
        self.migrations.as_ref()
    }

    /// Signs object URLs with `urls`, rather than with a key of this
    /// process's alone.
    pub fn with_object_urls(mut self, urls: signed::ObjectUrls) -> Self {
        self.urls = Arc::new(urls);
        self
    }

    /// Says that the daemon serves HTTP on `addr`: where the object URLs it
    /// gives are to point, and where agents reach its MCP server.
    pub fn serve_http_at(&self, addr: std::net::SocketAddr) {
        let base = format!("http://{}", encore_lib::settings::listen::advertised(addr));
        self.urls.serve_at(base.clone());
        let _ = self.http.set(base);
    }

    /// Where an agent reaches the daemon's MCP server, for every app, or empty
    /// when the daemon is not serving HTTP.
    fn mcp_url(&self) -> String {
        match self.http.get() {
            Some(base) => format!("{base}{}", super::mcp::ENDPOINT),
            None => String::new(),
        }
    }

    /// Every service of the API.
    pub fn router(&self) -> connectrpc::Router {
        let api = Arc::new(self.clone());
        let router = connectrpc::Router::new();
        let router = HostExt::register(api.clone(), router);
        let router = AppsExt::register(api.clone(), router);
        let router = WorkspacesExt::register(api.clone(), router);
        let router = SessionsExt::register(api.clone(), router);
        let router = TelemetryExt::register(api.clone(), router);
        let router = PostgresDatabasesExt::register(api.clone(), router);
        let router = ClickHouseDatabasesExt::register(api.clone(), router);
        let router = ObjectsExt::register(api.clone(), router);
        let router = PubSubExt::register(api.clone(), router);
        let router = RedisDatabasesExt::register(api.clone(), router);
        let router = NamespacesExt::register(api.clone(), router);
        let router = SecretsExt::register(api.clone(), router);
        let router = ConfigsExt::register(api.clone(), router);
        let router = PoliciesExt::register(api.clone(), router);
        let router = JobsExt::register(api.clone(), router);
        let router = McpClientsExt::register(api.clone(), router);
        let router = ProductTelemetryExt::register(api.clone(), router);
        let router = MigrationsExt::register(api.clone(), router);
        let router = ComponentsExt::register(api.clone(), router);
        let router = BugReportsExt::register(api.clone(), router);
        let router = CorsExt::register(api.clone(), router);
        BuildsExt::register(api, router)
    }

    /// The checkout a request is about.
    fn target(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
    ) -> Result<Target, ConnectError> {
        let Some(workspace) = workspace.as_option() else {
            return Err(ConnectError::invalid_argument(
                "missing workspace in request",
            ));
        };
        let app_root = match &workspace.by {
            Some(By::AppRoot(root)) if !root.is_empty() => PathBuf::from(root),
            Some(By::Ref(reference)) if !reference.is_empty() => self.root_of(reference)?,
            _ => {
                return Err(ConnectError::invalid_argument(
                    "workspace must specify either `app_root` or `ref`",
                ));
            }
        };
        let namespace = Some(workspace.namespace.clone()).filter(|ns| !ns.is_empty());
        if let Some(namespace) = &namespace {
            crate::daemon::run::namespace::check_namespace(namespace)
                .map_err(ConnectError::invalid_argument)?;
        }
        Ok(Target {
            app_root,
            namespace,
            test_session: workspace.test_session,
        })
    }

    /// The app root an `<app-id>#<workspace>` reference names.
    pub(super) fn root_of(&self, reference: &str) -> Result<PathBuf, ConnectError> {
        let parsed = appref::parse(reference)
            .map_err(|err| ConnectError::invalid_argument(err.to_string()))?;
        let apps = self.apps.as_ref().ok_or_else(|| {
            ConnectError::failed_precondition(
                "cannot resolve workspace reference: the daemon management database is unavailable",
            )
        })?;
        let found = apps
            .find(&parsed.app_id, &parsed.worktree)
            .map_err(|err| ConnectError::internal(format!("look the workspace up: {err}")))?
            .ok_or_else(|| {
                ConnectError::not_found(format!(
                    "workspace {:?} for app {:?} not found on this machine",
                    parsed.worktree, parsed.app_id
                ))
            })?;
        Ok(PathBuf::from(found.root))
    }
}

/// The checkout a request is about, as the daemon goes by it.
struct Target {
    app_root: PathBuf,
    /// The infra namespace whose data to read, when it is not the checkout's
    /// own.
    namespace: Option<String>,
    /// Whether the telemetry to read is that of the checkout's test session.
    test_session: bool,
}

impl Target {
    /// The app root as the daemon's own messages carry it.
    fn root(&self) -> String {
        self.app_root.to_string_lossy().into_owned()
    }

    /// Which app and which checkout of it this is.
    fn identity(&self) -> app_registry::Identity {
        app_registry::identify(&self.app_root)
    }
}

/// An error of the daemon's, which speaks tonic's, as this API's.
fn status(status: tonic::Status) -> ConnectError {
    use tonic::Code;
    let code = match status.code() {
        Code::Ok | Code::Unknown => ErrorCode::Unknown,
        Code::Cancelled => ErrorCode::Canceled,
        Code::InvalidArgument => ErrorCode::InvalidArgument,
        Code::DeadlineExceeded => ErrorCode::DeadlineExceeded,
        Code::NotFound => ErrorCode::NotFound,
        Code::AlreadyExists => ErrorCode::AlreadyExists,
        Code::PermissionDenied => ErrorCode::PermissionDenied,
        Code::ResourceExhausted => ErrorCode::ResourceExhausted,
        Code::FailedPrecondition => ErrorCode::FailedPrecondition,
        Code::Aborted => ErrorCode::Aborted,
        Code::OutOfRange => ErrorCode::OutOfRange,
        Code::Unimplemented => ErrorCode::Unimplemented,
        Code::Internal => ErrorCode::Internal,
        Code::Unavailable => ErrorCode::Unavailable,
        Code::DataLoss => ErrorCode::DataLoss,
        Code::Unauthenticated => ErrorCode::Unauthenticated,
    };
    ConnectError::new(code, status.message())
}

/// One of the daemon's own messages as the one of this API that has its
/// shape.
///
/// Sound only for a pair that is the same on the wire, which is what carrying
/// a message over with its field numbers makes it; `tests::the_two_apis_agree`
/// holds the pairs to that.
pub fn up<P: prost::Message, B: buffa::Message>(message: &P) -> B {
    B::decode_from_slice(&message.encode_to_vec())
        .expect("a daemon message decodes as its counterpart in the API")
}

/// [`up`], the other way.
pub fn down<B: buffa::Message, P: prost::Message + Default>(message: &B) -> P {
    P::decode(message.encode_to_vec().as_slice())
        .expect("an API message decodes as its counterpart among the daemon's")
}

/// A stream of the daemon's own messages, as this API's: each message through
/// `each`, which may leave one out.
fn relay<T, B, S>(
    stream: S,
    mut each: impl FnMut(T) -> Option<B> + Send + 'static,
) -> connectrpc::ServiceStream<B>
where
    S: tokio_stream::Stream<Item = Result<T, tonic::Status>> + Send + 'static,
    B: Send + 'static,
{
    use tokio_stream::StreamExt;
    Box::pin(stream.filter_map(move |item| match item {
        Ok(message) => each(message).map(Ok),
        Err(err) => Some(Err(status(err))),
    }))
}

/// The largest message the API sends or takes: room for a Pub/Sub message
/// (at most 10 MiB) with what is said about it. Larger than the 4 MiB
/// connectrpc allows by default.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// What the API's server takes: messages up to [`MAX_MESSAGE_BYTES`].
pub(crate) fn limits() -> connectrpc::Limits {
    connectrpc::Limits {
        max_request_body_size: MAX_MESSAGE_BYTES,
        max_message_size: MAX_MESSAGE_BYTES,
    }
}

/// What the local socket serves: `legacy`, with every request that is not
/// for it handed to `api`, and every request counted, for `Host.Version` to
/// say whether one is in flight.
pub fn local_routes(legacy: Routes, api: &Api) -> Routes {
    legacy
        .into_axum_router()
        .fallback_service(OverTonic(
            ConnectRpcService::new(api.router()).with_limits(limits()),
        ))
        .layer(api.requests.layer())
        .into()
}

/// The API as a service tonic's server can route to: the same, with the
/// response body in the type that server sends.
#[derive(Clone)]
struct OverTonic(ConnectRpcService);

impl tower::Service<http::Request<AxumBody>> for OverTonic {
    type Response = http::Response<AxumBody>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        tower::Service::<http::Request<AxumBody>>::poll_ready(&mut self.0, cx)
    }

    fn call(&mut self, request: http::Request<AxumBody>) -> Self::Future {
        let response = self.0.call(request);
        Box::pin(async move { Ok(response.await?.map(AxumBody::new)) })
    }
}

/// What the CLI's connection to the daemon carries its requests over.
pub type Transport = SharedHttp2Connection;

/// The API's clients, over one connection to the daemon.
#[derive(Clone)]
pub struct Client {
    pub host: v3::HostClient<Transport>,
    pub apps: v3::AppsClient<Transport>,
    pub workspaces: v3::WorkspacesClient<Transport>,
    pub sessions: v3::SessionsClient<Transport>,
    pub telemetry: v3::TelemetryClient<Transport>,
    pub databases: v3::PostgresDatabasesClient<Transport>,
    pub clickhouse: v3::ClickHouseDatabasesClient<Transport>,
    pub objects: v3::ObjectsClient<Transport>,
    pub pubsub: v3::PubSubClient<Transport>,
    pub redis: v3::RedisDatabasesClient<Transport>,
    pub namespaces: v3::NamespacesClient<Transport>,
    pub secrets: v3::SecretsClient<Transport>,
    pub configs: v3::ConfigsClient<Transport>,
    pub policies: v3::PoliciesClient<Transport>,
    pub jobs: v3::JobsClient<Transport>,
    pub builds: v3::BuildsClient<Transport>,
    pub mcp_clients: v3::McpClientsClient<Transport>,
    pub migrations: v3::MigrationsClient<Transport>,
    pub product_telemetry: v3::ProductTelemetryClient<Transport>,
    pub components: v3::ComponentsClient<Transport>,
    pub bug_reports: v3::BugReportsClient<Transport>,
}

/// A client of the daemon listening on the local socket at `socket_path`.
/// Nothing is dialled until the first request is made.
pub fn connect(socket_path: &Path) -> Client {
    let path = socket_path.to_path_buf();
    // The authority is not dialled — the connector is — but every request
    // names one.
    let authority: http::Uri = "http://localhost".parse().expect("a valid uri");
    let connection = Http2Connection::lazy_with_connector(
        tower::service_fn(move |_: http::Uri| {
            let path = path.clone();
            async move {
                let stream = UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }),
        authority.clone(),
    )
    .shared(1024);
    let config = ClientConfig::new(authority)
        .with_protocol(Protocol::Grpc)
        .with_default_max_message_size(MAX_MESSAGE_BYTES);
    Client {
        host: v3::HostClient::new(connection.clone(), config.clone()),
        apps: v3::AppsClient::new(connection.clone(), config.clone()),
        workspaces: v3::WorkspacesClient::new(connection.clone(), config.clone()),
        sessions: v3::SessionsClient::new(connection.clone(), config.clone()),
        telemetry: v3::TelemetryClient::new(connection.clone(), config.clone()),
        databases: v3::PostgresDatabasesClient::new(connection.clone(), config.clone()),
        clickhouse: v3::ClickHouseDatabasesClient::new(connection.clone(), config.clone()),
        objects: v3::ObjectsClient::new(connection.clone(), config.clone()),
        pubsub: v3::PubSubClient::new(connection.clone(), config.clone()),
        redis: v3::RedisDatabasesClient::new(connection.clone(), config.clone()),
        namespaces: v3::NamespacesClient::new(connection.clone(), config.clone()),
        secrets: v3::SecretsClient::new(connection.clone(), config.clone()),
        configs: v3::ConfigsClient::new(connection.clone(), config.clone()),
        policies: v3::PoliciesClient::new(connection.clone(), config.clone()),
        jobs: v3::JobsClient::new(connection.clone(), config.clone()),
        builds: v3::BuildsClient::new(connection.clone(), config.clone()),
        mcp_clients: v3::McpClientsClient::new(connection.clone(), config.clone()),
        migrations: v3::MigrationsClient::new(connection.clone(), config.clone()),
        product_telemetry: v3::ProductTelemetryClient::new(connection.clone(), config.clone()),
        components: v3::ComponentsClient::new(connection.clone(), config.clone()),
        bug_reports: v3::BugReportsClient::new(connection, config),
    }
}

/// A [`WorkspaceRef`](v3::WorkspaceRef) naming the checkout at `app_root`, as
/// the CLI names one.
pub fn workspace_at(app_root: &Path) -> buffa::MessageField<v3::WorkspaceRef> {
    buffa::MessageField::some(v3::WorkspaceRef {
        by: Some(By::AppRoot(app_root.to_string_lossy().into_owned())),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests;
