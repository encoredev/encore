//! The container gateway against real sockets: recording services behind it,
//! raw HTTP/1.1 in front.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::edge::EdgeTracer;
use crate::edge::testing::{self as edge_testing, Recorded, clients, server};
use encore_reqauth::platform;
use encore_reqauth::svcauth::{self, ServiceAuthMethod};
use encore_runtimecfg::pb;
use pb::service_auth::{AuthMethod, EncoreAuth, NoopAuth};
use pb::service_discovery::Location;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use super::ContainerGateway;
use crate::GatewayError;
use crate::router::Route;

/// A service that records each request head it gets, as sent, and answers
/// `200 <name>`.
struct Recorder {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    accepting: JoinHandle<()>,
}

impl Recorder {
    async fn start(name: &'static str) -> Recorder {
        Recorder::serve(name, None, "200 OK", "").await
    }

    /// A recorder that holds each answer until `release` is notified.
    async fn held(name: &'static str, release: Arc<Notify>) -> Recorder {
        Recorder::serve(name, Some(release), "200 OK", "").await
    }

    /// A recorder answering with `status`, as `504 Gateway Timeout`.
    async fn answering(name: &'static str, status: &'static str) -> Recorder {
        Recorder::serve(name, None, status, "").await
    }

    /// A recorder answering with `headers` too, as raw header lines.
    async fn sending(name: &'static str, headers: &'static str) -> Recorder {
        Recorder::serve(name, None, "200 OK", headers).await
    }

    async fn serve(
        name: &'static str,
        release: Option<Arc<Notify>>,
        status: &'static str,
        headers: &'static str,
    ) -> Recorder {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let accepting = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let log = Arc::clone(&log);
                let release = release.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    log.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                    if let Some(release) = release {
                        release.notified().await;
                    }
                    let resp = format!(
                        "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{name}",
                        name.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        Recorder {
            addr,
            seen,
            accepting,
        }
    }

    async fn grpc_not_found() -> Recorder {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let accepting = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut conn = h2::server::handshake(stream).await.unwrap();
                    while let Some(request) = conn.accept().await {
                        let (request, mut response) = request.unwrap();
                        log.lock().unwrap().push(request.uri().path().to_owned());
                        let mut body = response
                            .send_response(
                                http::Response::builder()
                                    .header("content-type", "application/grpc")
                                    .body(())
                                    .unwrap(),
                                false,
                            )
                            .unwrap();
                        let mut trailers = http::HeaderMap::new();
                        trailers.insert("grpc-status", http::HeaderValue::from_static("5"));
                        body.send_trailers(trailers).unwrap();
                    }
                });
            }
        });
        Recorder {
            addr,
            seen,
            accepting,
        }
    }

    /// Stops taking connections, as a stopped service does. Requests it has
    /// taken are still answered.
    fn stop(&self) {
        self.accepting.abort();
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The single request this service received, lowercased for matching.
    fn only(&self) -> String {
        self.only_raw().to_lowercase()
    }

    /// The single request this service received, as sent: a signature does
    /// not survive lowercasing.
    fn only_raw(&self) -> String {
        let seen = self.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "expected one request, got {seen:?}");
        seen[0].clone()
    }

    fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    fn clear(&self) {
        self.seen.lock().unwrap().clear();
    }
}

/// A listener on a port of its own, with its address. Served on as it is,
/// rather than by address: a port found free and bound again later may be
/// taken in between by a test running in another process.
fn bound() -> (std::net::TcpListener, SocketAddr) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

/// An address that refuses connections: port 1 on loopback, where nothing
/// listens and which no test is given when it binds port 0. A port found free
/// and let go could be listened on by a test in another process meanwhile.
fn unreachable() -> SocketAddr {
    "127.0.0.1:1".parse().unwrap()
}

fn route(path: &str, method: &str, service: &str) -> Route {
    Route {
        path: path.into(),
        methods: vec![method.into()],
        service: service.into(),
        service_path: String::new(),
    }
}

/// A route a service declares, nothing in its bodies to redact.
fn service_route(path: &str, method: &str, endpoint: &str) -> pb::hosted_service::Route {
    declared(path, method, endpoint, pb::Redaction::default())
}

/// A route a service declares, its requests redacted as `redaction` says.
fn declared(
    path: &str,
    method: &str,
    endpoint: &str,
    redaction: pb::Redaction,
) -> pb::hosted_service::Route {
    let recording = pb::endpoint::Recording::Redaction(redaction);
    with_recording(path, method, endpoint, recording)
}

/// A route a service declares, its requests recorded as `recording` says.
fn with_recording(
    path: &str,
    method: &str,
    endpoint: &str,
    recording: pb::endpoint::Recording,
) -> pb::hosted_service::Route {
    pb::hosted_service::Route {
        path: path.into(),
        methods: vec![method.into()],
        endpoint: Some(pb::Endpoint {
            name: endpoint.into(),
            handler: String::new(),
            body_limit: None,
            recording: Some(recording),
            ..Default::default()
        }),
    }
}

fn noop() -> pb::ServiceAuth {
    pb::ServiceAuth {
        auth_method: Some(AuthMethod::Noop(NoopAuth {})),
    }
}

fn location(url: String) -> Location {
    Location {
        base_url: url,
        auth_methods: vec![],
    }
}

/// The environment signatures are made for.
const APP: &str = "app";
const ENV: &str = "prod";

/// An `encore-auth` method with one embedded key.
fn keyed(id: u32, key: &str) -> pb::ServiceAuth {
    pb::ServiceAuth {
        auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
            auth_keys: vec![pb::EncoreAuthKey {
                id,
                data: Some(pb::SecretData {
                    source: Some(pb::secret_data::Source::Embedded(key.as_bytes().to_vec())),
                    ..Default::default()
                }),
            }],
        })),
    }
}

fn encore_auth(id: u32, key: &str) -> svcauth::EncoreAuth {
    svcauth::EncoreAuth::new(
        APP.into(),
        ENV.into(),
        vec![svcauth::EncoreAuthKey {
            key_id: id,
            data: Box::new(key.as_bytes().to_vec()),
        }],
    )
}

/// `meta` signed with key `id` as another container's gateway signs a call,
/// as raw header lines. Its `x-encore-service` is covered, so a test names the
/// service in `meta`, not beside it.
fn signed(id: u32, key: &str, meta: &[(&str, &str)]) -> String {
    let mut headers = http::HeaderMap::new();
    for (name, value) in meta {
        let name: http::HeaderName = name.parse().unwrap();
        headers.insert(name, value.parse().unwrap());
    }
    let method = encore_auth(id, key);
    method.sign(&mut headers, SystemTime::now()).unwrap();
    headers.insert(
        "x-encore-meta-svc-auth-method",
        method.name().parse().unwrap(),
    );
    headers
        .iter()
        .map(|(name, value)| format!("{name}: {}\r\n", value.to_str().unwrap()))
        .collect()
}

/// The headers of a public request another container's gateway relayed for
/// `gateway`, sent to `host` by `client`, signed with key `id` as a gateway
/// signs a relay: over the gateway, host and client, and an ID no other relay
/// has.
fn relay_headers(id: u32, key: &str, gateway: &str, host: &str, client: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let relay = format!(
        "test-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    signed(
        id,
        key,
        &[
            ("x-encore-gateway", gateway),
            ("x-forwarded-host", host),
            ("x-encore-client-ip", client),
            ("x-encore-relay-id", &relay),
        ],
    )
}

/// Whether a request head, as sent, carries a valid signature by key `id`.
fn verifies(head: &str, id: u32, key: &str) -> bool {
    let mut headers = http::HeaderMap::new();
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            let (Ok(name), Ok(value)) = (
                name.trim().parse::<http::HeaderName>(),
                value.trim().parse::<http::HeaderValue>(),
            ) else {
                continue;
            };
            headers.append(name, value);
        }
    }
    encore_auth(id, key)
        .verify(&headers, SystemTime::now())
        .is_ok()
}

/// Whether a request head, as sent, carries the platform's signature over
/// its method, service, path and query.
fn platform_verifies(head: &str) -> bool {
    let mut request_line = head.lines().next().unwrap_or_default().split(' ');
    let (Some(method), Some(target)) = (request_line.next(), request_line.next()) else {
        return false;
    };
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    let (Some(mac), Some(date)) = (
        header_value(head, "x-encore-auth"),
        header_value(head, "date"),
    ) else {
        return false;
    };
    let signed = platform::Signed {
        date,
        method,
        service: header_value(head, "x-encore-service"),
        path,
        query,
    };
    let keys = [svcauth::EncoreAuthKey {
        key_id: PLATFORM_KEY_ID,
        data: Box::new(PLATFORM_KEY.as_bytes().to_vec()),
    }];
    platform::verify(&keys, mac, &signed, SystemTime::now()).is_ok()
}

/// A container running `users` and `billing`, with `orders` in another
/// container, hosting the `api` gateway for `api.example.com`, with the
/// `admin` gateway for `admin.example.com` served in a third. Each service
/// has a push subscription (see [`push`]), and those here their push sockets
/// in `push_dir`. [`Setup::private`] is a container the public does not
/// reach instead.
struct Setup {
    users: Recorder,
    billing: Recorder,
    orders: Recorder,
    /// The container serving the `admin` gateway.
    admin: Recorder,
    /// How public requests relayed to the `admin` gateway are signed.
    admin_auth: Vec<pb::ServiceAuth>,
    /// Where service discovery says `orders` is, when not at its recorder.
    orders_url: Option<String>,
    /// The deployment's methods, which calls arriving here are verified with.
    auth_methods: Vec<pb::ServiceAuth>,
    /// How calls to `orders`, in the other container, are signed.
    orders_auth: Vec<pb::ServiceAuth>,
    /// Where edge spans are recorded: in memory at ratio 1 when none.
    telemetry: Option<EdgeTracer>,
    /// Where the processes of `users` and `billing` take pushes.
    push_dir: tempfile::TempDir,
    /// Where push tokens are verified with the keys of, rather than Google.
    push_certs: Option<String>,
    /// Whether the in-memory tracer marks requests and checks calls.
    check_propagation: bool,
    /// The Middleware of the `api` gateway.
    middleware: Vec<crate::middleware::MiddlewareSpec>,
    /// The keys requests from the platform are verified with.
    platform_keys: Vec<pb::EncoreAuthKey>,
    /// Routes of `users` besides `/users/{id}`: each on the `api` gateway,
    /// and as `users` declares it.
    users_routes: Vec<(Route, pb::hosted_service::Route)>,
    /// The frontends the app declares, which the edge serves none of.
    frontends: Vec<pb::Frontend>,
    /// The `api` gateway's CORS policy, when not the one allowing
    /// `https://app.example.com` without credentials.
    cors: Option<pb::gateway::Cors>,
    /// The `api` gateway's paths policy; `None` means the default (`reject`).
    paths: Option<pb::gateway::Paths>,
    /// The `api` gateway's CSRF check; `None` means the default.
    csrf: Option<pb::gateway::Csrf>,
    /// The services this container runs.
    here: Vec<&'static str>,
    /// Whether it hosts `api` and relays to `admin`, which the public then
    /// reaches it for.
    public: bool,
}

impl Setup {
    async fn new() -> Setup {
        Setup {
            users: Recorder::start("users").await,
            billing: Recorder::start("billing").await,
            orders: Recorder::start("orders").await,
            admin: Recorder::start("admin").await,
            admin_auth: vec![],
            orders_url: None,
            auth_methods: vec![noop()],
            orders_auth: vec![],
            telemetry: None,
            push_dir: tempfile::tempdir().unwrap(),
            push_certs: None,
            check_propagation: false,
            middleware: Vec::new(),
            platform_keys: vec![pb::EncoreAuthKey {
                id: PLATFORM_KEY_ID,
                data: Some(pb::SecretData {
                    source: Some(pb::secret_data::Source::Embedded(
                        PLATFORM_KEY.as_bytes().to_vec(),
                    )),
                    ..Default::default()
                }),
            }],
            users_routes: Vec::new(),
            frontends: Vec::new(),
            cors: None,
            paths: None,
            csrf: None,
            here: vec!["users", "billing"],
            public: true,
        }
    }

    /// A container the public does not reach, running `here`: it hosts no
    /// gateway and relays to none, as a Kubernetes pod of a service.
    async fn private(here: &[&'static str]) -> Setup {
        Setup {
            here: here.to_vec(),
            public: false,
            ..Setup::new().await
        }
    }

    /// Where the process of `service` takes pushes.
    fn push_socket(&self, service: &str) -> std::path::PathBuf {
        self.push_dir.path().join(format!("{service}.sock"))
    }

    /// A deployment that signs: calls arriving here need key 1 (`inbound`),
    /// and calls to `orders` are signed with key 2 (`orders`).
    async fn signing() -> Setup {
        let mut setup = Setup::new().await;
        setup.auth_methods = vec![keyed(1, "inbound")];
        setup.orders_auth = vec![keyed(2, "orders")];
        setup.admin_auth = vec![keyed(3, "admin")];
        setup
    }

    fn slice(&self) -> pb::RuntimeConfig {
        let cors = self.cors.clone().unwrap_or_else(|| pb::gateway::Cors {
            allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                allowed_origins: vec!["https://app.example.com".into()],
            }),
            ..Default::default()
        });
        pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: vec![pb::Gateway {
                        rid: "gw:api".into(),
                        encore_name: "api".into(),
                        origins: vec!["https://api.example.com".into()],
                        cors: Some(cors),
                        paths: self.paths,
                        csrf: self.csrf.clone(),
                        routes: [
                            route("/users/{id}", "GET", "users"),
                            route("/orders", "POST", "orders"),
                        ]
                        .into_iter()
                        .chain(self.users_routes.iter().map(|(on_api, _)| on_api.clone()))
                        .collect(),

                        ..Default::default()
                    }],
                    pubsub_clusters: vec![pb::PubSubCluster {
                        subscriptions: push::subscriptions(),
                        ..Default::default()
                    }],
                    frontends: self.frontends.clone(),
                    ..Default::default()
                }),
                credentials: None,
            }),
            deployment: Some(pb::Deployment {
                deploy_id: "roll_d1".into(),
                revision: "abc123".into(),
                hosted_gateways: if self.public {
                    vec!["gw:api".into()]
                } else {
                    vec![]
                },
                // With the routes of every endpoint they declare: `orders`'
                // `/refunds` is on no gateway.
                hosted_services: self
                    .here
                    .iter()
                    .map(|&name| {
                        let routes = match name {
                            "users" => vec![service_route("/users/{id}", "GET", "Get")],
                            "billing" => vec![service_route("/charge", "POST", "Charge")],
                            "orders" => vec![
                                service_route("/orders", "POST", "Create"),
                                service_route("/refunds", "POST", "Refund"),
                            ],
                            other => panic!("no such service: {other}"),
                        };
                        pb::HostedService {
                            name: name.to_string(),
                            routes: routes
                                .into_iter()
                                .chain(
                                    self.users_routes
                                        .iter()
                                        .filter(|_| name == "users")
                                        .map(|(_, declared)| declared.clone()),
                                )
                                .collect(),
                            push_socket: Some(self.push_socket(name).display().to_string()),
                            ..Default::default()
                        }
                    })
                    .collect(),
                auth_methods: self.auth_methods.clone(),
                service_discovery: Some(pb::ServiceDiscovery {
                    services: [
                        ("users".to_string(), location(self.users.url())),
                        ("billing".to_string(), location(self.billing.url())),
                        (
                            "orders".to_string(),
                            Location {
                                auth_methods: self.orders_auth.clone(),
                                ..location(
                                    self.orders_url.clone().unwrap_or_else(|| self.orders.url()),
                                )
                            },
                        ),
                    ]
                    .into(),
                    gateways: [(
                        "admin".to_string(),
                        pb::service_discovery::GatewayLocation {
                            base_url: self.admin.url(),
                            auth_methods: self.admin_auth.clone(),
                            origins: vec!["https://admin.example.com".into()],

                            ..Default::default()
                        },
                    )]
                    .into_iter()
                    .filter(|_| self.public)
                    .collect(),
                }),
                ..Default::default()
            }),
            environment: Some(pb::Environment {
                app_slug: APP.into(),
                env_name: ENV.into(),
                ..Default::default()
            }),
            encore_platform: Some(pb::EncorePlatform {
                platform_signing_keys: self.platform_keys.clone(),
                encore_cloud: None,
            }),
        }
    }

    /// Starts the gateway, returning its external and egress addresses.
    async fn serve(&self) -> Running {
        let (recording, spans) = edge_testing::tracer(1.0);
        // The endpoint routes the gateway's own tracer would name calls by.
        let routes = crate::edge::EdgeConfig::from_runtime_config(&self.slice()).routes;
        let telemetry = (self.telemetry.clone()).unwrap_or_else(|| {
            recording
                .with_routes(routes)
                .with_propagation_check(self.check_propagation)
        });
        let (gateway, warnings) = ContainerGateway::new(&self.slice());
        let mut gateway = gateway.with_telemetry(telemetry);
        if let Some(certs) = &self.push_certs {
            let pusher = encore_pubsub_push::Pusher::with_certs(certs.clone(), certs.clone());
            gateway = gateway.with_pusher(pusher);
        }
        // `noop` among the deployment's methods is warned about, with what
        // it lets in; nothing else is.
        let noop_warnings = usize::from(self.auth_methods.contains(&noop()));
        assert_eq!(warnings.len(), noop_warnings, "{warnings:?}");
        let lets_in = if self.public {
            "public request"
        } else {
            "trusted"
        };
        assert!(warnings.iter().all(|w| w.contains(lets_in)), "{warnings:?}");
        if !self.middleware.is_empty() {
            let queue = crate::middleware::testing::queue();
            let (with, warnings) = gateway
                .with_middleware("api", self.middleware.clone(), queue)
                .unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
            gateway = with;
        }
        let drain = gateway.drain_handle();
        let ((external_listener, external), (egress_listener, egress)) = (bound(), bound());
        let (stop, stopped) = watch::channel(false);
        let served = tokio::spawn(gateway.serve_listeners(
            Some(external_listener),
            Some(egress_listener),
            stopped,
        ));
        for addr in [external, egress] {
            wait_until_listening(addr).await;
        }
        Running {
            external,
            egress,
            drain,
            stop,
            served,
            spans,
        }
    }
}

struct Running {
    external: SocketAddr,
    egress: SocketAddr,
    drain: super::DrainHandle,
    /// The stop signal: dropping it stops the gateway too.
    stop: watch::Sender<bool>,
    served: JoinHandle<Result<(), GatewayError>>,
    /// The edge spans recorded, unless the setup gave its own pipeline.
    spans: Arc<Recorded>,
}

async fn wait_until_listening(addr: SocketAddr) {
    for _ in 0..100 {
        if TcpStream::connect(addr).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{addr} never started listening");
}

async fn wait_until_refusing(addr: SocketAddr) {
    for _ in 0..100 {
        if TcpStream::connect(addr).await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{addr} still takes connections");
}

/// Sends a raw HTTP/1.1 request, returning the raw response.
async fn send(addr: SocketAddr, head: &str) -> String {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    let request = format!("{head}connection: close\r\n\r\n");
    conn.write_all(request.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    conn.read_to_end(&mut resp).await.unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

fn status(resp: &str) -> &str {
    resp.split_whitespace().nth(1).unwrap_or("")
}

/// The body of a raw response.
fn body(resp: &str) -> &str {
    resp.split_once("\r\n\r\n").map_or("", |(_, body)| body)
}

/// An error body as the SDK writes one.
fn error(code: &str, message: &str) -> String {
    format!(r#"{{"code":"{code}","message":"{message}","details":null}}"#)
}

/// What every refused call from another container is told.
fn refused() -> String {
    error("unauthenticated", "the call's credentials were refused")
}

/// The key the platform signs its requests with, as the deployment has it.
const PLATFORM_KEY_ID: u32 = 7;
const PLATFORM_KEY: &str = "platform";

/// The `date` and `x-encore-auth` header lines of a request from the
/// platform for `target`, signed with `key`, and its `x-encore-service` when
/// it names one.
fn platform_signed_with(key: &str, method: &str, target: &str, service: Option<&str>) -> String {
    let date = httpdate::fmt_http_date(SystemTime::now());
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    let signed = platform::Signed {
        date: &date,
        method,
        service,
        path,
        query,
    };
    let mac = platform::sign(PLATFORM_KEY_ID, key.as_bytes(), &signed);
    let mut lines = format!("date: {date}\r\nx-encore-auth: {mac}\r\n");
    if let Some(service) = service {
        lines.push_str(&format!("x-encore-service: {service}\r\n"));
    }
    lines
}

/// A request from the platform: `method target`, signed, to `service`.
fn from_platform(method: &str, target: &str, service: Option<&str>) -> String {
    format!(
        "{method} {target} HTTP/1.1\r\nhost: myenv-myapp.encr.app\r\ncontent-length: 0\r\n{}",
        platform_signed_with(PLATFORM_KEY, method, target, service)
    )
}

/// A v2 platform request with separate unsigned trace metadata.
fn from_platform_parent(parent: Option<&str>) -> String {
    let mut request = from_platform("POST", "/internal/cleanup", Some("users"));
    if let Some(parent) = parent {
        request.push_str(&format!("traceparent: {parent}\r\n"));
    }
    request
}

/// The value of header `name` in a raw response, or a lowercased head.
fn header_value<'r>(resp: &'r str, name: &str) -> Option<&'r str> {
    resp.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

// --- public requests ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_request_is_routed_by_host_and_path_to_a_local_service() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/42?full=1 HTTP/1.1\r\nhost: API.example.com:8080\r\n\
         origin: https://app.example.com\r\n\
         x-encore-meta-caller: api:admin.Root\r\n\
         x-encore-cron-trigger: scheduled\r\nx-encore-cron-execution: forged\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(resp.ends_with("users"), "{resp}");
    assert!(
        resp.to_lowercase()
            .contains("access-control-allow-origin: https://app.example.com"),
        "{resp}"
    );

    let head = setup.users.only();
    assert!(head.starts_with("get /users/42?full=1 "), "{head}");
    // A public client cannot claim to be a caller, or a cron job's run.
    assert!(!head.contains("x-encore-meta-caller"), "{head}");
    assert!(!head.contains("x-encore-cron-"), "{head}");
    // A local service is not told its own name.
    assert!(!head.contains("x-encore-service"), "{head}");
    assert!(
        head.contains("x-forwarded-host: api.example.com:8080"),
        "{head}"
    );
    assert!(head.contains("x-forwarded-for: 127.0.0.1"), "{head}");
}

/// A WSGI app reads `x_encore_meta_ctx_user` as `x-encore-meta-ctx-user`,
/// so a client may set Encore's headers in no spelling.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_request_may_not_spell_encores_headers_with_underscores() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/42 HTTP/1.1\r\nhost: api.example.com\r\n\
         x_encore_meta_ctx_user: Im1hbGxvcnki\r\n\
         x_encore-meta_ctx-user: Im1hbGxvcnki\r\n\
         x_encore_meta_caller: api:admin.Root\r\n\
         x_encore_cron_execution: forged\r\n\
         x-encore-cron_trigger: scheduled\r\n\
         x_encore_client_ip: 10.0.0.1\r\n\
         x_custom: kept\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    let head = setup.users.only();
    let names: Vec<&str> = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':').map(|(name, _)| name))
        .collect();
    assert!(
        !names
            .iter()
            .any(|n| encore_reqauth::is_underscored_encore_header(n)),
        "{head}"
    );
    assert!(!head.contains("im1hbgxvcnki"), "{head}");
    assert!(head.contains("x_custom: kept"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_request_for_a_service_elsewhere_is_forwarded_naming_it() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.orders.only();
    // The other container's gateway routes on it.
    assert!(head.contains("x-encore-service: orders"), "{head}");
    assert!(
        head.contains(&format!("host: {}", setup.orders.addr)),
        "{head}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_no_gateway_serves_is_refused_before_any_service() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let unknown_host = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: other.example.com\r\n",
    )
    .await;
    // Misdirected: no origin is this host, and no gateway is the catch-all.
    assert_eq!(status(&unknown_host), "421", "{unknown_host}");
    assert_eq!(
        body(&unknown_host),
        error("not_found", "nothing in this app is reached at this host")
    );

    let unknown_path = send(
        gw.external,
        "GET /nope HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n",
    )
    .await;
    assert_eq!(status(&unknown_path), "404", "{unknown_path}");
    // As the SDK answers a path it has no endpoint for.
    assert_eq!(
        body(&unknown_path),
        error("not_found", "endpoint not found")
    );
    // Still with CORS, so a browser shows the 404 rather than a CORS error.
    assert!(
        unknown_path
            .to_lowercase()
            .contains("access-control-allow-origin"),
        "{unknown_path}"
    );

    let wrong_method = send(
        gw.external,
        "DELETE /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&wrong_method), "405", "{wrong_method}");
    assert_eq!(
        body(&wrong_method),
        error("invalid_argument", "method not allowed")
    );

    assert_eq!(setup.users.count() + setup.orders.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_preflight_is_answered_by_the_gateway() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "OPTIONS /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
         origin: https://app.example.com\r\naccess-control-request-method: GET\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(
        resp.to_lowercase()
            .contains("access-control-allow-origin: https://app.example.com"),
        "{resp}"
    );
    assert_eq!(setup.users.count(), 0);
}

/// An unsafe request a page of another origin sends is refused before
/// Middleware or the service sees it, unless its origin is trusted or its
/// path exempt (ADR 0010).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cross_origin_post_the_gateway_does_not_trust_is_refused() {
    let post = |origin: &str| {
        format!(
            "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n\
             content-type: text/plain\r\nsec-fetch-site: cross-site\r\n\
             origin: {origin}\r\ncookie: session=1\r\n"
        )
    };
    let mut setup = Setup::new().await;
    let gw = setup.serve().await;
    let resp = send(gw.external, &post("https://evil.example")).await;
    assert_eq!(status(&resp), "403", "{resp}");
    assert_eq!(
        body(&resp),
        error(
            "permission_denied",
            "cross-origin POST from https://evil.example: origin not trusted, as the CORS \
             policy does not allow it (origin not allowed with credentials, which the request \
             carries (Authorization or Cookie)), and path not exempt. To let it through, allow \
             the origin in the gateway's cors, list it in csrf.trusted_origins, or exempt the \
             path in csrf.insecure_bypass_patterns"
        )
    );
    let spans = edge_spans(&gw, 1).await;
    let span = server(&spans);
    assert_eq!(attr(span, "error.type"), Some("cors_rejected"));
    assert_eq!(
        attr(span, "encore.cors.refusal"),
        Some(
            "cross-origin POST from https://evil.example: origin not trusted, as the CORS policy \
             does not allow it (origin not allowed with credentials, which the request carries \
             (Authorization or Cookie)), and path not exempt"
        )
    );
    assert_eq!(setup.orders.count(), 0);

    // A same-origin page's, and no page's, pass.
    let same_origin = "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n\
                       sec-fetch-site: same-origin\r\norigin: https://api.example.com\r\n";
    assert_eq!(status(&send(gw.external, same_origin).await), "200");
    let no_page = "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n";
    assert_eq!(status(&send(gw.external, no_page).await), "200");
    assert_eq!(setup.orders.count(), 2);
    drop(gw);

    // A trusted origin, with its cookies, and an exempt path, from any page.
    setup.csrf = Some(pb::gateway::Csrf {
        disabled: false,
        trusted_origins: vec!["https://www.example.com".into()],
        insecure_bypass_patterns: vec!["/orders".into()],
    });
    let gw = setup.serve().await;
    for origin in ["https://www.example.com", "https://evil.example"] {
        let resp = send(gw.external, &post(origin)).await;
        assert_eq!(status(&resp), "200", "{origin}: {resp}");
    }
    assert_eq!(setup.orders.count(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_that_cannot_be_reached_is_unavailable() {
    let mut setup = Setup::new().await;
    // Nothing listens where users is said to be, and orders' host does not
    // resolve.
    setup.users.addr = unreachable();
    setup.orders_url = Some("http://orders.invalid:8080".to_string());
    let gw = setup.serve().await;
    let unavailable = error("unavailable", "the service is currently unavailable");

    let refused = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n",
    )
    .await;
    assert_eq!(status(&refused), "502", "{refused}");
    assert_eq!(body(&refused), unavailable);
    assert!(
        refused
            .to_lowercase()
            .contains("access-control-allow-origin: https://app.example.com"),
        "{refused}"
    );

    let unresolved = send(
        gw.external,
        "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n",
    )
    .await;
    assert_eq!(status(&unresolved), "502", "{unresolved}");
    assert_eq!(body(&unresolved), unavailable);
}

// --- calls between containers ---

/// Where the public reaches the container, nothing vouches for an unsigned
/// call under `noop`: a request naming a service, whoever sent it, is a
/// public request, and reaches only what the route table has, as no caller.
/// Where it does not, see [`noop`].
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn where_the_public_reaches_under_noop_a_call_naming_a_service_is_a_public_request() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let unrouted = send(
        gw.external,
        "GET /not/a/route HTTP/1.1\r\nhost: api.example.com\r\nx-encore-service: users\r\n",
    )
    .await;
    assert_eq!(status(&unrouted), "404", "{unrouted}");

    // Routed by its path, not by the service it names; its identity is
    // stripped as a public client's is.
    let resp = send(
        gw.external,
        "GET /users/7 HTTP/1.1\r\nhost: api.example.com\r\n\
         x-encore-service: billing\r\nx-encore-meta-caller: api:checkout.Pay\r\n\
         x-encore-meta-svc-auth-method: noop\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(resp.ends_with("users"), "{resp}");
    let head = setup.users.only();
    assert!(!head.contains("x-encore-meta-"), "{head}");
    assert!(!head.contains("x-encore-service"), "{head}");

    // Addressed to the container, as a call between services is: no gateway
    // serves that host.
    let call = send(
        gw.external,
        "POST /internal/charge HTTP/1.1\r\nhost: container-b:8080\r\n\
         x-encore-service: billing\r\ncontent-length: 0\r\n\
         x-encore-meta-caller: api:checkout.Pay\r\n",
    )
    .await;
    assert_eq!(status(&call), "421", "{call}");
    assert_eq!(setup.billing.count(), 0);
}

/// A public request another container's gateway relayed here is routed by the
/// host it was first sent to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_noop_a_relayed_public_request_is_routed_by_its_forwarded_host() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/3 HTTP/1.1\r\nhost: container-b:8080\r\n\
         x-encore-service: users\r\nx-encore-meta-svc-auth-method: noop\r\n\
         x-forwarded-host: api.example.com\r\nx-forwarded-for: 203.0.113.9\r\n\
         x-forwarded-proto: https\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.users.only();
    assert!(head.contains("x-forwarded-host: api.example.com"), "{head}");
    assert!(
        head.contains("x-forwarded-for: 203.0.113.9, 127.0.0.1"),
        "{head}"
    );
    assert!(head.contains("x-forwarded-proto: https"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn calls_are_refused_without_auth_methods() {
    let mut setup = Setup::new().await;
    setup.auth_methods = vec![];
    let gw = setup.serve().await;
    let resp = send(
        gw.external,
        "GET /x HTTP/1.1\r\nhost: container-b\r\nx-encore-service: billing\r\n",
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(body(&resp), refused());
    assert_eq!(setup.billing.count(), 0);
}

/// A forged call is told only that it was refused; why is in the request
/// log.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forged_call_is_refused_when_calls_are_signed() {
    let logs = crate::tests::captured_logs();
    let setup = Setup::signing().await;
    let gw = setup.serve().await;
    let meta = |service| {
        [
            ("x-encore-service", service),
            ("x-encore-meta-version", "1"),
            ("x-encore-meta-caller", "api:checkout.Pay"),
        ]
    };
    let to_billing = "x-encore-service: billing\r\n";
    let forged = [
        ("unsigned", to_billing.to_string(), "not signed"),
        (
            "claiming-noop",
            format!("{to_billing}x-encore-meta-svc-auth-method: noop\r\n"),
            "does not accept",
        ),
        (
            "with-another-key",
            signed(1, "guessed", &meta("billing")),
            "invalid",
        ),
        (
            "with-a-changed-caller",
            signed(1, "inbound", &meta("billing")).replace("api:checkout.Pay", "api:admin.Purge"),
            "invalid",
        ),
        (
            "signed-for-another-service",
            signed(1, "inbound", &meta("users"))
                .replace("x-encore-service: users", "x-encore-service: billing"),
            "invalid",
        ),
    ];
    for (what, headers, reason) in forged {
        let resp = send(
            gw.external,
            &format!("GET /forged/{what} HTTP/1.1\r\nhost: container-b\r\n{headers}"),
        )
        .await;
        assert_eq!(status(&resp), "401", "{what}: {resp}");
        assert_eq!(body(&resp), refused(), "{what}");
        let line = crate::tests::wait_for_log(
            &logs,
            &[
                "request completed",
                &format!("path=/forged/{what} "),
                reason,
            ],
        )
        .await;
        assert!(line.contains("status=401"), "{what}: {line}");
    }
    assert_eq!(setup.billing.count(), 0, "no forged call reaches a service");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_signed_call_reaches_the_service_verified() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;
    let headers = signed(
        1,
        "inbound",
        &[
            ("x-encore-service", "billing"),
            ("x-encore-meta-version", "1"),
            ("x-encore-meta-caller", "api:checkout.Pay"),
            ("x-encore-meta-callee", "billing.Charge"),
            ("x-encore-meta-ctx-user", "ImFkYSI"),
        ],
    );
    let resp = send(
        gw.external,
        &format!(
            "POST /charge HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n{headers}\
             x_encore_meta_ctx_user: Im1hbGxvcnki\r\n"
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.billing.only();
    assert!(
        head.contains("x-encore-meta-caller: api:checkout.pay"),
        "{head}"
    );
    // Its Request Context goes with it, in Encore's spelling alone.
    assert!(head.contains("x-encore-meta-ctx-user: imfkysi"), "{head}");
    assert!(!head.contains("x_encore_meta_ctx_user"), "{head}");
    // The signature is stripped, and the service is told the call was
    // verified, as it accepts calls: with `noop`.
    assert!(
        head.contains("x-encore-meta-svc-auth-method: noop"),
        "{head}"
    );
    assert!(!head.contains("x-encore-meta-svc-auth:"), "{head}");
    assert!(!head.contains("x-encore-meta-date:"), "{head}");
}

/// With `noop` beside a key, as while signing is being turned on, a signed
/// call is verified and keeps its identity, and an unsigned one is public.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn beside_a_key_noop_leaves_only_signed_calls_their_identity() {
    let mut setup = Setup::signing().await;
    setup.auth_methods.push(noop());
    let gw = setup.serve().await;

    let headers = signed(
        1,
        "inbound",
        &[
            ("x-encore-service", "billing"),
            ("x-encore-meta-caller", "api:checkout.Pay"),
        ],
    );
    let resp = send(
        gw.external,
        &format!("POST /charge HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n{headers}"),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.billing.only();
    assert!(
        head.contains("x-encore-meta-caller: api:checkout.pay"),
        "{head}"
    );

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
         x-encore-service: billing\r\nx-encore-meta-caller: api:checkout.Pay\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(!setup.users.only().contains("x-encore-meta-caller"));

    // A call that claims a signature is held to it.
    let forged = signed(
        1,
        "guessed",
        &[
            ("x-encore-service", "billing"),
            ("x-encore-meta-caller", "api:checkout.Pay"),
        ],
    );
    let resp = send(
        gw.external,
        &format!("GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n{forged}"),
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(setup.billing.count() + setup.users.count(), 2);
}

/// A caller's gateway sends a call to the container that runs its service;
/// one that runs elsewhere, or nowhere, is a deployment error, not relayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verified_call_for_a_service_not_run_here_is_misdirected() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;
    for service in ["orders", "ghost"] {
        let headers = signed(
            1,
            "inbound",
            &[
                ("x-encore-service", service),
                ("x-encore-meta-caller", "api:checkout.Pay"),
            ],
        );
        let resp = send(
            gw.external,
            &format!("GET /status HTTP/1.1\r\nhost: container-b\r\n{headers}"),
        )
        .await;
        assert_eq!(status(&resp), "421", "{service}: {resp}");
        assert_eq!(
            body(&resp),
            error(
                "unavailable",
                "the called service does not run in this container"
            )
        );
    }
    assert_eq!(setup.orders.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_request_for_another_container_is_signed() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;
    let resp = send(
        gw.external,
        "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n\
         x-encore-meta-caller: api:admin.Purge\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.orders.only_raw();
    // Its gateway would refuse it otherwise: it names a service.
    assert!(verifies(&head, 2, "orders"), "{head}");
    assert!(
        !head.contains("api:admin.Purge"),
        "no claimed caller: {head}"
    );
}

// --- egress ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_routes_by_first_segment_or_by_header() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    // As service discovery addresses it: http://<egress>/<service>/<path>.
    let resp = send(
        gw.egress,
        "POST /billing/charge?amount=3 HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\n\
         x-encore-meta-caller: api:checkout.Pay\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.billing.only();
    assert!(head.starts_with("post /charge?amount=3 "), "{head}");
    // The calling service's metadata goes along.
    assert!(
        head.contains("x-encore-meta-caller: api:checkout.pay"),
        "{head}"
    );

    // By header, the path is left alone; a remote service is named for its
    // container's gateway. Under `noop` it is not signed.
    let resp = send(
        gw.egress,
        "GET /orders/7 HTTP/1.1\r\nhost: 127.0.0.1\r\nx-encore-service: orders\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.orders.only();
    assert!(head.starts_with("get /orders/7 "), "{head}");
    assert!(head.contains("x-encore-service: orders"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_signs_calls_for_other_containers_only() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;
    // As a service in this container sends them: `noop`, which its slice says.
    let call = |target: &str| {
        format!(
            "POST /{target}/charge HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\n\
             x-encore-meta-caller: api:checkout.Pay\r\nx-encore-meta-svc-auth-method: noop\r\n"
        )
    };

    let resp = send(gw.egress, &call("orders")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.orders.only_raw();
    assert!(verifies(&head, 2, "orders"), "{head}");

    let resp = send(gw.egress, &call("billing")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.billing.only();
    assert!(!head.contains("x-encore-meta-svc-auth:"), "{head}");
    assert!(
        head.contains("x-encore-meta-svc-auth-method: noop"),
        "unchanged for a service here: {head}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_cannot_call_as_the_platform() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;
    // Naming the platform as its caller, and with a MAC it could not make.
    let call = |target: &str| {
        format!(
            "POST /{target}/charge HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\n\
             x-encore-meta-caller: {}\r\nx-encore-meta-svc-auth-method: noop\r\n\
             x-encore-auth: v2.AAAA\r\n",
            platform::CALLER
        )
    };

    let resp = send(gw.egress, &call("billing")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.billing.only();
    assert!(!head.contains("x-encore-meta-caller"), "{head}");
    assert!(!head.contains("x-encore-auth"), "{head}");

    // Nor is it signed as the platform for another container.
    let resp = send(gw.egress, &call("orders")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.orders.only_raw();
    assert!(verifies(&head, 2, "orders"), "{head}");
    assert!(
        !head.to_lowercase().contains("x-encore-meta-caller"),
        "{head}"
    );
    assert!(!head.to_lowercase().contains("x-encore-auth"), "{head}");

    // Nor does a call from another container reach a service as one.
    let headers = signed(
        1,
        "inbound",
        &[
            ("x-encore-service", "users"),
            ("x-encore-meta-caller", platform::CALLER),
        ],
    );
    let resp = send(
        gw.external,
        &format!("GET /users/1 HTTP/1.1\r\nhost: container-b\r\n{headers}"),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.users.only();
    assert!(!head.contains("x-encore-meta-caller"), "{head}");
}

/// Only the platform's signature vouches for a cron job's run: a service's
/// call is never one, here or in another container, signed or not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_services_call_is_never_a_cron_run() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;
    let cron = "x-encore-cron-trigger: scheduled\r\nx-encore-cron-execution: forged\r\n\
                x_encore_cron_execution: forged\r\n";
    let call = |target: &str| {
        format!(
            "POST /{target}/charge HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\n\
             x-encore-meta-caller: api:checkout.Pay\r\nx-encore-meta-svc-auth-method: noop\r\n\
             {cron}"
        )
    };

    let resp = send(gw.egress, &call("billing")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.billing.only();
    assert!(!head.contains("x-encore-cron-"), "{head}");
    // Nor in the spelling a WSGI app reads as the same header.
    assert!(!head.contains("x_encore_cron_"), "{head}");
    // The caller is the calling service's to state.
    assert!(
        head.contains("x-encore-meta-caller: api:checkout.pay"),
        "{head}"
    );

    let resp = send(gw.egress, &call("orders")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.orders.only_raw();
    assert!(verifies(&head, 2, "orders"), "{head}");
    assert!(!head.to_lowercase().contains("x-encore-cron-"), "{head}");

    // Nor does a call another container signed reach a service as one: that
    // signature is the calling container's, not the platform's.
    let headers = signed(
        1,
        "inbound",
        &[
            ("x-encore-service", "users"),
            ("x-encore-meta-caller", "api:checkout.Pay"),
        ],
    );
    let resp = send(
        gw.external,
        &format!("GET /users/1 HTTP/1.1\r\nhost: container-b\r\n{headers}{cron}"),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.users.only();
    assert!(!head.contains("x-encore-cron-"), "{head}");
    assert!(
        head.contains("x-encore-meta-caller: api:checkout.pay"),
        "{head}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_refuses_what_it_cannot_route() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;
    let resp = send(gw.egress, "GET / HTTP/1.1\r\nhost: 127.0.0.1\r\n").await;
    assert_eq!(status(&resp), "404", "{resp}");
    assert_eq!(
        body(&resp),
        error(
            "not_found",
            "request has no x-encore-service header and no service path segment"
        )
    );
    let resp = send(gw.egress, "GET /ghost/x HTTP/1.1\r\nhost: 127.0.0.1\r\n").await;
    assert_eq!(status(&resp), "404", "{resp}");
    assert_eq!(body(&resp), error("not_found", "unknown service"));
}

// --- requests from the platform ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_request_reaches_the_service_it_names_at_any_path() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    // Not a route the gateway exposes: a cron job's private path.
    let resp = send(
        gw.external,
        &format!(
            "{}x-encore-meta-caller: api:admin.Root\r\nx-encore-cron-trigger: manual\r\n\
             x-encore-cron-execution: 1234\r\n",
            from_platform("POST", "/internal/cleanup?all=1", Some("users"))
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(resp.ends_with("users"), "{resp}");

    let head = setup.users.only();
    assert!(head.starts_with("post /internal/cleanup?all=1 "), "{head}");
    // The service sees the platform as its caller, vouched for here, and not
    // the caller the request claimed.
    assert!(
        head.contains("x-encore-meta-caller: encore:platform"),
        "{head}"
    );
    assert!(
        head.contains("x-encore-meta-svc-auth-method: noop"),
        "{head}"
    );
    assert!(!head.contains("api:admin.root"), "{head}");
    // The signature is of no use past the gateway.
    assert!(!head.contains("x-encore-auth"), "{head}");
    // The run's trigger and id go along: only the platform may send them.
    assert!(head.contains("x-encore-cron-trigger: manual"), "{head}");
    assert!(head.contains("x-encore-cron-execution: 1234"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_request_must_name_its_service() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;
    let logs = crate::tests::captured_logs();

    // Not routed by host and path, even to a route the gateway exposes: its
    // host is not signed.
    let request =
        from_platform("GET", "/users/42", None).replace("myenv-myapp.encr.app", "api.example.com");
    let resp = send(gw.external, &request).await;
    assert_eq!(status(&resp), "400", "{resp}");
    assert_eq!(
        body(&resp),
        error(
            "invalid_argument",
            "a request from the platform names its service in x-encore-service"
        )
    );
    // Its request log line says why.
    crate::tests::wait_for_log(&logs, &["a request from the platform names no service"]).await;

    // One naming a service the app does not have.
    let resp = send(
        gw.external,
        &from_platform("POST", "/internal/cleanup", Some("ghost")),
    )
    .await;
    assert_eq!(status(&resp), "404", "{resp}");
    crate::tests::wait_for_log(
        &logs,
        &["a request from the platform names service", "ghost"],
    )
    .await;
    assert_eq!(setup.users.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_request_that_does_not_verify_is_refused() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;
    let platform_refused = error(
        "unauthenticated",
        "the request's platform signature was refused",
    );

    let head = |extra: &str| {
        format!(
            "POST /internal/cleanup HTTP/1.1\r\nhost: myenv-myapp.encr.app\r\ncontent-length: 0\r\n{extra}"
        )
    };
    let forged = platform_signed_with("guess", "POST", "/internal/cleanup", Some("users"));
    // Signed for `users`, sent to `billing`.
    let redirected = platform_signed_with(PLATFORM_KEY, "POST", "/internal/cleanup", Some("users"))
        .replace("x-encore-service: users", "x-encore-service: billing");
    // Signed for one method, sent with another.
    let other_method =
        platform_signed_with(PLATFORM_KEY, "GET", "/internal/cleanup", Some("users"));
    // A value with no `v2.` prefix, as v1 sends: its MAC is not read.
    let v1 = format!(
        "date: {}\r\nx-encore-auth: AAAAB2FiY2RlZmdo\r\nx-encore-service: users\r\n",
        httpdate::fmt_http_date(SystemTime::now())
    );
    for extra in [forged, redirected, other_method, v1] {
        let resp = send(
            gw.external,
            &head(&format!("{extra}x-encore-force-trace-sample: true\r\n")),
        )
        .await;
        assert_eq!(status(&resp), "401", "{extra}: {resp}");
        assert_eq!(body(&resp), platform_refused, "{extra}");
    }
    assert_eq!(setup.users.count() + setup.billing.count(), 0);

    // Naming a service the app does not have.
    let resp = send(
        gw.external,
        &from_platform("POST", "/internal/cleanup", Some("ghost")),
    )
    .await;
    assert_eq!(status(&resp), "404", "{resp}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_platform_keys_every_platform_request_is_refused() {
    let mut setup = Setup::new().await;
    setup.platform_keys.clear();
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        &from_platform("POST", "/internal/cleanup", Some("users")),
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(setup.users.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_request_for_a_service_elsewhere_is_relayed_as_it_came() {
    let mut setup = Setup::signing().await;
    // As the gateway there names the trace it records.
    setup.orders = Recorder::sending("orders", "x-encore-trace-id: recorded-there\r\n").await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        &format!(
            "{}x-encore-cron-trigger: scheduled\r\nx-encore-cron-execution: 1234\r\n",
            from_platform("POST", "/internal/sync?all=1", Some("orders"))
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(resp.ends_with("orders"), "{resp}");
    let spans = edge_spans(&gw, 2).await;
    let entry = server(&spans);
    let sent = client(&spans);
    let trace_id = hex(&entry.trace_id);
    assert_eq!(
        header_value(&resp, "x-encore-trace-id"),
        Some(trace_id.as_str())
    );
    assert_eq!(sent.parent_span_id, entry.span_id);
    assert_eq!(attr(sent, "encore.target.service.name"), Some("orders"));

    // For the gateway there to verify as the platform signed it.
    let raw = setup.orders.only_raw();
    assert!(platform_verifies(&raw), "{raw}");
    let head = raw.to_lowercase();
    assert!(head.starts_with("post /internal/sync?all=1 "), "{head}");
    assert!(head.contains("x-encore-service: orders"), "{head}");
    assert!(head.contains("x-encore-relayed: 1"), "{head}");
    assert!(head.contains("x-encore-cron-trigger: scheduled"), "{head}");
    assert!(head.contains("x-encore-cron-execution: 1234"), "{head}");
    // Not a call: not signed, and naming no caller.
    assert!(!head.contains("x-encore-meta-"), "{head}");
    assert_eq!(
        traceparent_of(&head),
        format!("00-{trace_id}-{}-01", hex(&sent.span_id))
    );
    assert_eq!(attr(sent, "url.full"), None);
}

/// A request from the platform, `method target` to `service`, as the
/// gateway it reached relays it.
fn relayed_from_platform(method: &str, target: &str, service: &str) -> String {
    format!(
        "{}x-encore-relayed: 1\r\n",
        from_platform(method, target, Some(service))
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relayed_platform_request_is_served_and_recorded_here_but_not_relayed_on() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        &format!(
            "{}x-encore-cron-trigger: manual\r\nx-encore-cron-execution: 1234\r\n",
            relayed_from_platform("POST", "/internal/cleanup", "users")
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(header_value(&resp, "x-encore-trace-id").is_some(), "{resp}");
    let head = setup.users.only();
    assert!(
        head.contains("x-encore-meta-caller: encore:platform"),
        "{head}"
    );
    // The platform's signature vouches for the run, relayed or not.
    assert!(head.contains("x-encore-cron-trigger: manual"), "{head}");
    assert!(head.contains("x-encore-cron-execution: 1234"), "{head}");
    assert!(!head.contains("x-encore-relayed"), "{head}");
    assert!(!head.contains("x-encore-auth"), "{head}");
    let spans = edge_spans(&gw, 2).await;
    assert_eq!(
        gw.spans.scope_of(server(&spans)),
        encore_telemetry::scope::RUNTIME
    );
    assert_eq!(
        gw.spans.scope_of(client(&spans)),
        encore_telemetry::scope::RUNTIME
    );

    // One for a service elsewhere means the containers' configs disagree.
    let resp = send(
        gw.external,
        &relayed_from_platform("POST", "/internal/sync", "orders"),
    )
    .await;
    assert_eq!(status(&resp), "421", "{resp}");
    assert_eq!(setup.orders.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_platform_parent_can_sample_at_ratio_zero() {
    let (telemetry, spans) = edge_testing::tracer(0.0);
    let mut setup = Setup::new().await;
    setup.telemetry = Some(telemetry);
    let gw = setup.serve().await;
    let parent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let resp = send(
        gw.external,
        &format!(
            "{}x-encore-cron-trigger: scheduled\r\n",
            from_platform_parent(Some(parent))
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.users.only();
    assert!(
        traceparent_of(&head).starts_with("00-0af7651916cd43dd8448eb211c80319c-"),
        "{head}"
    );
    assert!(traceparent_of(&head).ends_with("-01"), "{head}");
    let recorded = wait_for_spans(&spans, 2).await;
    let server = recorded
        .iter()
        .find(|s| s.kind == edge_testing::SERVER)
        .unwrap();
    assert_eq!(hex(&server.parent_span_id), "b7ad6b7169203331");
    assert_eq!(recorded.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_sampling_precedence_survives_relay() {
    for (ratio, flags) in [(1.0, "00"), (0.0, "00"), (0.0, "01"), (1.0, "01")] {
        let (telemetry, recorded) = edge_testing::tracer(ratio);
        let mut setup = Setup::new().await;
        setup.telemetry = Some(telemetry);
        let gw = setup.serve().await;
        let parent = format!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-{flags}");
        let mut expected_spans = 0;
        for relayed in ["", "x-encore-relayed: 1\r\n"] {
            for trigger in [None, Some("scheduled"), Some("manual"), Some("other")] {
                for (force, expected) in [
                    (None, flags),
                    (Some("true"), "01"),
                    (Some("false"), flags),
                    (Some("True"), flags),
                    (Some("invalid"), flags),
                    (Some("true,false"), flags),
                    (Some(""), flags),
                ] {
                    setup.users.clear();
                    let cron = trigger
                        .map(|t| format!("x-encore-cron-trigger: {t}\r\n"))
                        .unwrap_or_default();
                    let force_header = force
                        .map(|v| format!("x-encore-force-trace-sample: {v}\r\n"))
                        .unwrap_or_default();
                    let request = format!(
                        "{}{relayed}{cron}{force_header}tracestate: vendor=abc\r\n",
                        from_platform_parent(Some(&parent))
                    );
                    let resp = send(gw.external, &request).await;
                    assert_eq!(status(&resp), "200", "{resp}");
                    let head = setup.users.only();
                    let outgoing = traceparent_of(&head);
                    assert!(
                        outgoing.starts_with("00-0af7651916cd43dd8448eb211c80319c-"),
                        "{head}"
                    );
                    assert_ne!(&outgoing[36..52], "b7ad6b7169203331");
                    assert!(
                        outgoing.ends_with(expected),
                        "ratio={ratio} parent={flags} trigger={trigger:?} force={force:?}: {head}"
                    );
                    assert_eq!(tracestate_of(&head), Some("vendor=abc"));
                    assert_eq!(
                        header_value(&resp, "x-encore-trace-id"),
                        Some("0af7651916cd43dd8448eb211c80319c")
                    );
                    expected_spans += if expected == "01" { 2 } else { 0 };
                }
            }
        }
        let spans = wait_for_spans(&recorded, expected_spans).await;
        assert_eq!(spans.len(), expected_spans);
        for span in spans.iter().filter(|s| s.kind == edge_testing::SERVER) {
            assert_eq!(hex(&span.parent_span_id), "b7ad6b7169203331");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_roots_force_only_with_true_header() {
    for (ratio, flags) in [(0.0, "00"), (1.0, "01")] {
        let (telemetry, recorded) = edge_testing::tracer(ratio);
        let mut setup = Setup::new().await;
        setup.telemetry = Some(telemetry);
        let gw = setup.serve().await;
        let mut expected_spans = 0;
        for parent in [None, Some("malformed")] {
            for trigger in [None, Some("manual"), Some("scheduled")] {
                for (force, expected) in [
                    (None, flags),
                    (Some("true"), "01"),
                    (Some("false"), flags),
                    (Some("True"), flags),
                    (Some("invalid"), flags),
                ] {
                    setup.users.clear();
                    let cron = trigger
                        .map(|t| format!("x-encore-cron-trigger: {t}\r\n"))
                        .unwrap_or_default();
                    let force_header = force
                        .map(|v| format!("x-encore-force-trace-sample: {v}\r\n"))
                        .unwrap_or_default();
                    let resp = send(
                        gw.external,
                        &format!(
                            "{}{cron}{force_header}tracestate: vendor=abc\r\n",
                            from_platform_parent(parent)
                        ),
                    )
                    .await;
                    assert_eq!(status(&resp), "200", "{resp}");
                    let head = setup.users.only();
                    assert!(
                        traceparent_of(&head).ends_with(expected),
                        "ratio={ratio} parent={parent:?} trigger={trigger:?} force={force:?}: {head}"
                    );
                    assert_eq!(tracestate_of(&head), None);
                    assert_eq!(
                        &traceparent_of(&head)[3..35],
                        header_value(&resp, "x-encore-trace-id").unwrap()
                    );
                    expected_spans += if expected == "01" { 2 } else { 0 };
                }
            }
        }
        assert_eq!(
            wait_for_spans(&recorded, expected_spans).await.len(),
            expected_spans
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_roots_use_local_rules_not_unsigned_callee() {
    use encore_runtimecfg::sampling::{
        Head, SamplingRule,
        sampling_rule::{Endpoint, Scope},
    };
    for scope in [None, Some("service"), Some("endpoint")] {
        for (rate, flags) in [(0.0, "00"), (1.0, "01")] {
            let mut rules = vec![SamplingRule {
                scope: Some(Scope::Endpoint(Endpoint {
                    service: "users".into(),
                    endpoint: "Bogus".into(),
                })),
                rate: 1.0 - rate,
            }];
            if scope.is_some() {
                rules.push(SamplingRule {
                    scope: Some(Scope::Service("users".into())),
                    rate: if scope == Some("endpoint") {
                        1.0 - rate
                    } else {
                        rate
                    },
                });
            }
            if scope == Some("endpoint") {
                rules.push(SamplingRule {
                    scope: Some(Scope::Endpoint(Endpoint {
                        service: "users".into(),
                        endpoint: "Get".into(),
                    })),
                    rate,
                });
            }
            let sampler = encore_telemetry::HeadSampler::from_proto(
                &Head {
                    ratio: Some(if scope.is_some() { 1.0 - rate } else { rate }),
                    rules,
                },
                |err| panic!("{err}"),
            )
            .unwrap();
            let (telemetry, _) = edge_testing::tracer(sampler);
            let mut setup = Setup::new().await;
            setup.telemetry =
                Some(telemetry.with_routes(
                    crate::edge::EdgeConfig::from_runtime_config(&setup.slice()).routes,
                ));
            let gw = setup.serve().await;
            for parent in [None, Some("malformed")] {
                for relayed in ["", "x-encore-relayed: 1\r\n"] {
                    for trigger in [None, Some("scheduled"), Some("manual")] {
                        setup.users.clear();
                        let mut request = from_platform("GET", "/users/42", Some("users"));
                        if let Some(parent) = parent {
                            request.push_str(&format!("traceparent: {parent}\r\n"));
                        }
                        let cron = trigger
                            .map(|t| format!("x-encore-cron-trigger: {t}\r\n"))
                            .unwrap_or_default();
                        let resp = send(
                            gw.external,
                            &format!(
                                "{request}{relayed}{cron}\
                                 x-encore-meta-callee: users.Bogus\r\ntracestate: vendor=abc\r\n"
                            ),
                        )
                        .await;
                        assert_eq!(status(&resp), "200", "{resp}");
                        let head = setup.users.only();
                        assert!(
                            traceparent_of(&head).ends_with(flags),
                            "scope={scope:?} parent={parent:?} trigger={trigger:?}: {head}"
                        );
                        assert_eq!(tracestate_of(&head), None);
                    }
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_force_and_cron_headers_cannot_force_sampling() {
    let (telemetry, recorded) = edge_testing::tracer(0.0);
    let mut setup = Setup::new().await;
    setup.telemetry = Some(telemetry);
    let gw = setup.serve().await;
    for trigger in ["manual", "scheduled", "other"] {
        setup.users.clear();
        let resp = send(
            gw.external,
            &format!(
                "GET /users/42 HTTP/1.1\r\nhost: api.example.com\r\n\
             x-encore-cron-trigger: {trigger}\r\nx-encore-meta-caller: encore:platform\r\n\
             x-encore-force-trace-sample: true\r\n\
             traceparent: 00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01\r\n"
            ),
        )
        .await;
        assert_eq!(status(&resp), "200", "{resp}");
        let head = setup.users.only();
        assert!(traceparent_of(&head).ends_with("-00"), "{head}");
        assert!(!head.contains("x-encore-cron-"), "{head}");
    }
    assert!(recorded.spans().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_response_names_the_trace_its_request_is_recorded_in() {
    let mut setup = Setup::new().await;
    // A service naming a trace of its own.
    setup.users = Recorder::sending("users", "x-encore-trace-id: forged\r\n").await;
    let gw = setup.serve().await;

    // Answered by the service, by the gateway, and a call through egress.
    let public = send(
        gw.external,
        "GET /users/42 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&public), "200", "{public}");
    let miss = send(
        gw.external,
        "GET /nope HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&miss), "404", "{miss}");
    let call = send(gw.egress, "GET /users/me HTTP/1.1\r\nhost: 127.0.0.1\r\n").await;
    assert_eq!(status(&call), "200", "{call}");

    // Two server spans with a client span each, and the miss's.
    let spans = edge_spans(&gw, 5).await;
    let mut named = Vec::new();
    for resp in [&public, &miss, &call] {
        let trace = header_value(resp, "x-encore-trace-id")
            .unwrap_or_else(|| panic!("no trace id in {resp}"));
        assert!(
            spans
                .iter()
                .any(|s| s.kind == edge_testing::SERVER && hex(&s.trace_id) == trace),
            "{resp}\n{spans:?}"
        );
        named.push(trace);
    }
    named.sort();
    named.dedup();
    assert_eq!(named.len(), 3, "{named:?}");
}

// --- push and health ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_for_a_service_elsewhere_is_relayed_there() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "POST /__encore/pubsub/push/sub:ship HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n\
         x-encore-meta-caller: api:admin.Purge\r\nx-encore-meta-svc-auth-method: noop\r\n\
         x-encore-auth: v2.AAAA\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.orders.only();
    assert!(
        head.starts_with("post /__encore/pubsub/push/sub:ship "),
        "{head}"
    );
    // The other container's gateway takes it.
    assert!(head.contains("x-encore-service: orders"), "{head}");
    // A push comes from the provider, so it may not claim to be a caller,
    // nor to be from the platform.
    assert!(!head.contains("x-encore-meta-caller"), "{head}");
    assert!(!head.contains("x-encore-auth"), "{head}");

    let resp = send(
        gw.external,
        "POST /__encore/pubsub/push/sub:ghost HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n",
    )
    .await;
    assert_eq!(status(&resp), "404", "{resp}");
    assert_eq!(
        body(&resp),
        error("not_found", "no push subscription with this id")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn healthz_probes_the_local_services() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(gw.external, "GET /__encore/healthz HTTP/1.1\r\nhost: x\r\n").await;
    assert_eq!(status(&resp), "200", "{resp}");
    let body: serde_json::Value = serde_json::from_str(body(&resp)).unwrap();
    assert_eq!(body["code"], "ok", "{resp}");
    assert_eq!(
        body["details"],
        serde_json::json!({
            "app_slug": APP,
            "env_name": ENV,
            "app_revision": "abc123",
            // Without the rollout prefix, which the platform adds back.
            "deploy_id": "d1",
            "services": {"billing": true, "users": true},
        })
    );
    // Probed by connecting, not by request.
    assert_eq!(setup.users.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn healthz_fails_when_a_local_service_is_down() {
    let mut setup = Setup::new().await;
    // Nothing listens where users is said to be.
    setup.users.addr = unreachable();
    let gw = setup.serve().await;
    let resp = send(gw.external, "GET /__encore/healthz HTTP/1.1\r\nhost: x\r\n").await;
    assert_eq!(status(&resp), "503", "{resp}");
    assert!(resp.contains(r#""users":false"#), "{resp}");
}

// --- stopping ---

/// As the supervisor stops a container: it starts the gateway's drain, stops
/// the services once the drain delay is over, and then tells the gateway to
/// stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopping_gateway_drains_then_waits_for_the_requests_in_flight() {
    let release = Arc::new(Notify::new());
    let mut setup = Setup::new().await;
    setup.orders = Recorder::held("orders", Arc::clone(&release)).await;
    let gw = setup.serve().await;

    // Load balancers are told to stop sending traffic, and what still comes
    // is served.
    gw.drain.start();
    let resp = send(gw.external, "GET /__encore/healthz HTTP/1.1\r\nhost: x\r\n").await;
    assert_eq!(status(&resp), "503", "{resp}");
    // Still naming the deployment that is draining.
    assert!(resp.contains(r#""deploy_id":"d1""#), "{resp}");
    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    // A request relayed to the other container, which is still answering it
    // when this one is told to stop.
    let external = gw.external;
    let in_flight = tokio::spawn(async move {
        send(
            external,
            "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n",
        )
        .await
    });
    for _ in 0..100 {
        if setup.orders.count() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(setup.orders.count(), 1, "the request reached orders");

    setup.users.stop();
    setup.billing.stop();
    gw.stop.send(true).unwrap();

    // New connections are refused at once, on both endpoints, while the
    // request in flight is waited for.
    wait_until_refusing(gw.external).await;
    wait_until_refusing(gw.egress).await;
    let mut served = gw.served;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut served)
            .await
            .is_err(),
        "the gateway stopped with a request in flight"
    );

    release.notify_one();
    let resp = tokio::time::timeout(Duration::from_secs(5), in_flight)
        .await
        .expect("the request in flight is answered")
        .unwrap();
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(resp.ends_with("orders"), "{resp}");
    tokio::time::timeout(Duration::from_secs(5), served)
        .await
        .expect("the gateway stops once nothing is in flight")
        .unwrap()
        .unwrap();
}

// --- edge spans ---

/// The edge spans recorded once there are `n`, after the responses: a span
/// ends once its request is logged.
async fn edge_spans(gw: &Running, n: usize) -> Vec<encore_telemetry::otlp::trace::v1::Span> {
    for _ in 0..250 {
        let spans = gw.spans.spans();
        if spans.len() >= n {
            return spans;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("expected {n} edge spans, got {:?}", gw.spans.spans());
}

/// The spans `recorded` holds once there are `n`.
async fn wait_for_spans(
    recorded: &Recorded,
    n: usize,
) -> Vec<encore_telemetry::otlp::trace::v1::Span> {
    for _ in 0..250 {
        let spans = recorded.spans();
        if spans.len() >= n {
            return spans;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("expected {n} spans, got {:?}", recorded.spans());
}

/// The `traceparent` a recorded request head carries.
fn traceparent_of(head: &str) -> &str {
    head.lines()
        .find_map(|l| l.strip_prefix("traceparent:"))
        .map(str::trim)
        .unwrap_or_else(|| panic!("no traceparent in {head}"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn attr<'s>(span: &'s encore_telemetry::otlp::trace::v1::Span, key: &str) -> Option<&'s str> {
    encore_telemetry::testing::str_attr(span, key)
}

fn status_code_of(span: &encore_telemetry::otlp::trace::v1::Span) -> Option<i64> {
    encore_telemetry::testing::i64_attr(span, "http.response.status_code")
}

/// Whether the span's status is an error.
fn is_error(span: &encore_telemetry::otlp::trace::v1::Span) -> bool {
    span.status.as_ref().is_some_and(|s| s.code == 2)
}

/// Whether `span` records any header.
fn has_headers(span: &encore_telemetry::otlp::trace::v1::Span) -> bool {
    span.attributes
        .iter()
        .any(|kv| kv.key.starts_with("http.") && kv.key.contains(".header."))
}

/// How many payload events of each kind, request and response, `recorded`
/// holds, and whether each is in the context of a `SERVER` span under
/// `service`.
fn payloads(recorded: &Recorded, service: &str) -> (usize, usize, bool) {
    use encore_telemetry::otlp::common::v1::any_value::Value;
    let logs = recorded.logs();
    let spans = recorded.spans();
    let kind = |k: &str| {
        logs.iter()
            .filter(|r| {
                r.attributes.iter().any(|kv| {
                    kv.key == "encore.payload.kind"
                        && matches!(
                            kv.value.as_ref().and_then(|v| v.value.as_ref()),
                            Some(Value::StringValue(s)) if s == k
                        )
                })
            })
            .count()
    };
    let placed = logs.iter().all(|r| {
        spans.iter().any(|s| {
            s.span_id == r.span_id
                && s.kind == edge_testing::SERVER
                && recorded.service_of(s).as_deref() == Some(service)
        })
    });
    (kind("request"), kind("response"), placed)
}

/// Sends a raw HTTP/1.1 request with `body`, returning the raw response.
async fn send_with_body(addr: SocketAddr, head: &str, body: impl AsRef<[u8]>) -> String {
    let body = body.as_ref();
    let mut conn = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "{head}content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    conn.write_all(&[head.as_bytes(), body].concat())
        .await
        .unwrap();
    let mut resp = Vec::new();
    conn.read_to_end(&mut resp).await.unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

/// The one `CLIENT` span of `spans`: the request sent upstream.
fn client(
    spans: &[encore_telemetry::otlp::trace::v1::Span],
) -> &encore_telemetry::otlp::trace::v1::Span {
    let [client] = clients(spans)[..] else {
        panic!("not one client span: {spans:?}")
    };
    client
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_request_starts_its_trace_at_the_edge_span() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/42?full=1 HTTP/1.1\r\nhost: api.example.com\r\nuser-agent: curl/8\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    let spans = edge_spans(&gw, 2).await;
    let span = server(&spans);
    assert_eq!(span.name, "GET /users/{id}");
    assert!(span.parent_span_id.is_empty(), "a new trace's root");
    assert_eq!(attr(span, "http.route"), Some("/users/{id}"));
    assert_eq!(gw.spans.service_of(span).as_deref(), Some("api"));
    assert_eq!(attr(span, "url.path"), Some("/users/42"));
    assert_eq!(attr(span, "server.address"), Some("api.example.com"));
    assert_eq!(attr(span, "client.address"), Some("127.0.0.1"));
    assert_eq!(attr(span, "user_agent.original"), Some("curl/8"));
    assert_eq!(status_code_of(span), Some(200));

    // The request sent to the service, under the edge span.
    let sent = client(&spans);
    assert_eq!(sent.name, "GET /users/{id}");
    assert_eq!(sent.parent_span_id, span.span_id);
    assert_eq!(gw.spans.service_of(sent).as_deref(), Some("api"));
    assert_eq!(
        attr(sent, "url.full"),
        Some(format!("{}/users/42?full=1", setup.users.url()).as_str())
    );
    assert_eq!(attr(sent, "server.address"), Some("127.0.0.1"));
    assert_eq!(status_code_of(sent), Some(200));
    // Its service is here: the endpoint it reaches, and its headers.
    assert_eq!(attr(span, "encore.endpoint.name"), None);
    assert_eq!(attr(sent, "encore.endpoint.name"), Some("Get"));
    assert!(has_headers(span));
    assert!(!has_headers(sent));

    // The service continues the trace under it.
    let head = setup.users.only();
    assert_eq!(
        traceparent_of(&head),
        format!("00-{}-{}-01", hex(&sent.trace_id), hex(&sent.span_id))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clients_trace_is_continued_and_its_tracestate_passed_through() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;
    let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
    let client_span = "00f067aa0ba902b7";

    // The client did not sample; the gateway, at ratio 1, does.
    let resp = send(
        gw.external,
        &format!(
            "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
             traceparent: 00-{trace}-{client_span}-00\r\ntracestate: vendor=abc\r\n"
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    let spans = edge_spans(&gw, 2).await;
    let span = server(&spans);
    assert_eq!(hex(&span.trace_id), trace);
    assert_eq!(hex(&span.parent_span_id), client_span);
    let head = setup.users.only();
    assert_eq!(
        traceparent_of(&head),
        format!("00-{trace}-{}-01", hex(&client(&spans).span_id))
    );
    assert!(head.contains("tracestate: vendor=abc"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_trace_drops_the_clients_tracestate() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
         traceparent: garbage\r\ntracestate: vendor=abc\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    let spans = edge_spans(&gw, 2).await;
    assert!(
        server(&spans).parent_span_id.is_empty(),
        "a new trace's root"
    );
    let head = setup.users.only();
    assert!(!head.contains("tracestate"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsampled_trace_propagates_and_records_nothing() {
    let mut setup = Setup::new().await;
    let (tracer, spans) = edge_testing::tracer(0.0);
    setup.telemetry = Some(tracer);
    let gw = setup.serve().await;
    let trace = "4bf92f3577b34da6a3ce929d0e0e4736";

    let resp = send(
        gw.external,
        &format!(
            "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
             traceparent: 00-{trace}-00f067aa0ba902b7-01\r\n"
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    let head = setup.users.only();
    let traceparent = traceparent_of(&head);
    assert!(traceparent.starts_with(&format!("00-{trace}-")), "{head}");
    assert!(traceparent.ends_with("-00"), "{head}");
    assert!(!traceparent.contains("00f067aa0ba902b7"), "{head}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(spans.items().is_empty(), "{:?}", spans.items());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejections_are_recorded_with_their_error_type() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    for (head, want_status, error_type) in [
        (
            "GET /nope HTTP/1.1\r\nhost: api.example.com\r\n",
            "404",
            "route_not_found",
        ),
        (
            "DELETE /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
            "405",
            "method_not_allowed",
        ),
        (
            "GET /users/1 HTTP/1.1\r\nhost: other.example.com\r\n",
            "421",
            "host_not_found",
        ),
        (
            "OPTIONS /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
             origin: https://evil.example.com\r\naccess-control-request-method: GET\r\n",
            "200",
            "cors_rejected",
        ),
        (
            "OPTIONS /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
             origin: https://app.example.com\r\naccess-control-request-method: GET\r\n\
             access-control-request-headers: x-custom\r\n",
            "200",
            "cors_rejected",
        ),
        (
            "OPTIONS /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
             origin: https://app.example.com\r\naccess-control-request-method: GET\r\n\
             access-control-request-private-network: true\r\n",
            "200",
            "cors_rejected",
        ),
    ] {
        gw.spans.drain();
        let resp = send(gw.external, head).await;
        assert_eq!(status(&resp), want_status, "{resp}");
        let spans = edge_spans(&gw, 1).await;
        let span = server(&spans);
        assert!(clients(&spans).is_empty(), "never sent upstream: {spans:?}");
        assert_eq!(attr(span, "error.type"), Some(error_type), "{head}");
        assert_eq!(attr(span, "http.route"), None, "{head}");
        assert_eq!(span.name, head.split_whitespace().next().unwrap());
        // Under the gateway's name, when known.
        let service = if error_type == "host_not_found" {
            "encore-gateway"
        } else {
            "api"
        };
        assert_eq!(
            gw.spans.service_of(span).as_deref(),
            Some(service),
            "{head}"
        );
        assert_eq!(status_code_of(span), want_status.parse().ok(), "{head}");
        assert!(!is_error(span), "a rejection is not the gateway's error");
        // Its headers, and no bodies: the gateway answered it.
        assert!(has_headers(span), "{head}");
        assert!(gw.spans.logs().is_empty(), "{head}");
    }
    assert_eq!(setup.users.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_checks_and_allowed_preflights_are_not_recorded() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(gw.external, "GET /__encore/healthz HTTP/1.1\r\nhost: x\r\n").await;
    assert_eq!(status(&resp), "200", "{resp}");
    let resp = send(
        gw.external,
        "OPTIONS /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
         origin: https://app.example.com\r\naccess-control-request-method: GET\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let resp = send(
        gw.external,
        "OPTIONS /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
         origin: https://app.example.com\r\naccess-control-request-method: PUT\r\n\
         access-control-request-headers: Content-Type, x-request-id\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    // A request that is recorded, after them.
    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    let spans = edge_spans(&gw, 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let spans_now = gw.spans.spans();
    assert_eq!(spans_now.len(), 2, "{spans_now:?}");
    assert_eq!(server(&spans).name, "GET /users/{id}");
}

/// The span of a request the gateway's CORS policy refuses says why: a
/// preflight's, answered here, and a request's, sent on all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cors_refusal_is_recorded_on_the_span() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "OPTIONS /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
         origin: https://app.example.com\r\naccess-control-request-method: GET\r\n\
         access-control-request-headers: x-secret\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let spans = edge_spans(&gw, 1).await;
    let span = server(&spans);
    assert_eq!(attr(span, "error.type"), Some("cors_rejected"));
    assert_eq!(
        attr(span, "encore.cors.refusal"),
        Some("headers x-secret not allowed")
    );

    gw.spans.drain();
    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\norigin: https://evil.example\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let spans = edge_spans(&gw, 1).await;
    let span = server(&spans);
    assert_eq!(attr(span, "error.type"), None);
    assert_eq!(
        attr(span, "encore.cors.refusal"),
        Some("origin not allowed")
    );
    assert_eq!(setup.users.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upstream_failures_are_errors() {
    let mut setup = Setup::new().await;
    // Nothing listens where users is said to be; orders answers 504.
    setup.users.addr = unreachable();
    setup.orders = Recorder::answering("orders", "504 Gateway Timeout").await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "502", "{resp}");
    let spans = edge_spans(&gw, 2).await;
    let span = server(&spans);
    assert_eq!(span.name, "GET /users/{id}");
    assert_eq!(status_code_of(span), Some(502));
    assert_eq!(attr(span, "error.type"), Some("ConnectRefused"));
    assert!(is_error(span));
    let sent = client(&spans);
    assert_eq!(sent.parent_span_id, span.span_id);
    assert_eq!(status_code_of(sent), None);
    assert_eq!(attr(sent, "error.type"), Some("ConnectRefused"));
    assert!(is_error(sent));

    gw.spans.drain();
    let resp = send(
        gw.external,
        "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n",
    )
    .await;
    assert_eq!(status(&resp), "504", "{resp}");
    let spans = edge_spans(&gw, 2).await;
    for span in [server(&spans), client(&spans)] {
        assert_eq!(status_code_of(span), Some(504));
        assert_eq!(attr(span, "error.type"), Some("504"));
        assert!(is_error(span));
    }
    assert_eq!(server(&spans).name, "POST /orders");
}

// --- service-to-service spans ---

const CALLER_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const CALLER_SPAN: &str = "00f067aa0ba902b7";

/// A verified call to billing from another container, with `trace` headers.
fn verified_call(trace: &str) -> String {
    let headers = signed(1, "inbound", &[("x-encore-service", "billing")]);
    format!("POST /charge HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n{trace}{headers}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verified_call_is_recorded_under_its_service_in_the_callers_trace() {
    let mut setup = Setup::signing().await;
    // The caller's flag is honoured, whatever the ratio.
    let (tracer, recorded) = edge_testing::tracer(0.0);
    setup.telemetry = Some(tracer);
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        &verified_call(&format!(
            "traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-01\r\ntracestate: vendor=abc\r\n"
        )),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    let spans = wait_for_spans(&recorded, 2).await;
    let span = server(&spans);
    assert_eq!(span.name, "ingress for billing");
    assert_eq!(attr(span, "http.request.method"), Some("POST"));
    assert_eq!(hex(&span.trace_id), CALLER_TRACE);
    assert_eq!(hex(&span.parent_span_id), CALLER_SPAN);
    assert_eq!(attr(span, "url.path"), Some("/charge"));
    assert_eq!(attr(span, "error.type"), None);
    assert_eq!(status_code_of(span), Some(200));
    let sent = client(&spans);
    assert_eq!(sent.name, "forward to billing");
    assert_eq!(attr(sent, "http.request.method"), Some("POST"));
    assert_eq!(sent.parent_span_id, span.span_id);
    // Under the service it is handed to.
    for span in [span, sent] {
        assert_eq!(recorded.scope_of(span), "encore.runtime");
        assert_eq!(recorded.service_of(span).as_deref(), Some("billing"));
    }
    assert_eq!(
        attr(sent, "url.full"),
        Some(format!("{}/charge", setup.billing.url()).as_str())
    );
    let head = setup.billing.only();
    assert_eq!(
        traceparent_of(&head),
        format!("00-{CALLER_TRACE}-{}-01", hex(&sent.span_id))
    );
    assert!(head.contains("tracestate: vendor=abc"), "{head}");
}

/// The trace of an external request for a service in another container:
/// this gateway's span and its request on, then that container's span, under
/// the service, and its request to the service, in one trace, sampled as
/// this gateway decided.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_request_for_another_container_is_recorded_at_both_hops() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;
    // The client did not sample; this gateway, at ratio 1, does.
    let resp = send_with_body(
        gw.external,
        &format!(
            "POST /orders HTTP/1.1\r\nhost: api.example.com\r\n\
             x-forwarded-for: 203.0.113.7\r\n\
             traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-00\r\ntracestate: vendor=abc\r\n"
        ),
        "hi",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(header_value(&resp, "x-encore-trace-id"), Some(CALLER_TRACE));

    // The entry's: under the gateway, with no headers, payloads, or
    // endpoint, which are the target container's to record.
    let spans = edge_spans(&gw, 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(gw.spans.spans().len(), 2, "{:?}", gw.spans.spans());
    let entry = server(&spans);
    let sent = client(&spans);
    assert_eq!(entry.name, "POST /orders");
    assert_eq!(gw.spans.scope_of(entry), encore_telemetry::scope::RUNTIME);
    assert_eq!(attr(entry, "encore.gateway.name"), Some("api"));
    assert_eq!(gw.spans.scope_of(sent), encore_telemetry::scope::RUNTIME);
    assert_eq!(attr(sent, "encore.gateway.name"), Some("api"));
    assert_eq!(attr(sent, "encore.target.service.name"), Some("orders"));
    assert_eq!(hex(&entry.trace_id), CALLER_TRACE);
    assert_eq!(hex(&entry.parent_span_id), CALLER_SPAN);
    assert_eq!(attr(entry, "client.address"), Some("203.0.113.7"));
    assert_eq!(sent.name, "POST /orders");
    assert_eq!(sent.parent_span_id, entry.span_id);
    for span in [entry, sent] {
        assert_eq!(gw.spans.service_of(span).as_deref(), Some("api"));
        assert!(!has_headers(span), "{span:?}");
        assert_eq!(attr(span, "encore.endpoint.name"), None);
    }
    assert!(gw.spans.logs().is_empty(), "{:?}", gw.spans.logs());
    let relayed = setup.orders.only();
    assert_eq!(
        traceparent_of(&relayed),
        format!("00-{CALLER_TRACE}-{}-01", hex(&sent.span_id))
    );
    assert!(relayed.contains("tracestate: vendor=abc"), "{relayed}");
    let forwarded_for = header_value(&relayed, "x-forwarded-for")
        .unwrap()
        .to_string();

    // That container, which this one stands in for, records it under the
    // service, continuing this one's decision whatever its ratio.
    let mut there = Setup::signing().await;
    let (tracer, recorded) = edge_testing::tracer(0.0);
    let routes = crate::edge::EdgeConfig::from_runtime_config(&there.slice()).routes;
    there.telemetry = Some(tracer.with_routes(routes));
    let callee = there.serve().await;
    let headers = signed(1, "inbound", &[("x-encore-service", "billing")]);
    let resp = send_with_body(
        callee.external,
        &format!(
            "POST /charge HTTP/1.1\r\nhost: container-b\r\ntraceparent: {}\r\n\
             tracestate: vendor=abc\r\nx-forwarded-for: {forwarded_for}\r\n{headers}",
            traceparent_of(&relayed)
        ),
        "hi",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(header_value(&resp, "x-encore-trace-id"), Some(CALLER_TRACE));
    let spans = wait_for_spans(&recorded, 2).await;
    let hop = server(&spans);
    let handed = client(&spans);
    assert_eq!(hop.name, "ingress for billing");
    assert_eq!(handed.name, "forward to billing");
    assert_eq!(hex(&hop.trace_id), CALLER_TRACE);
    assert_eq!(hop.parent_span_id, sent.span_id);
    assert_eq!(attr(hop, "client.address"), Some("203.0.113.7"));
    assert_eq!(attr(hop, "http.route"), Some("/charge"));
    assert!(has_headers(hop), "{hop:?}");
    assert_eq!(handed.parent_span_id, hop.span_id);
    assert_eq!(attr(handed, "encore.target.service.name"), Some("billing"));
    for span in [hop, handed] {
        assert_eq!(recorded.scope_of(span), encore_telemetry::scope::RUNTIME);
        assert_eq!(attr(span, "encore.gateway.name"), None);
        assert_eq!(recorded.service_of(span).as_deref(), Some("billing"));
        assert_eq!(attr(span, "encore.endpoint.name"), Some("Charge"));
    }
    // Its payloads, once, there.
    assert_eq!(payloads(&recorded, "billing"), (1, 1, true));
    let head = there.billing.only();
    assert_eq!(
        traceparent_of(&head),
        format!("00-{CALLER_TRACE}-{}-01", hex(&handed.span_id))
    );
}

/// Each request's bodies are recorded once, by the hop handing it to its
/// service, and never by one that answers it itself or sends it on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_payload_is_recorded_once_where_its_service_is() {
    let mut setup = Setup::signing().await;
    // A call refused, and one to a container that cannot be reached.
    setup.orders_url = Some(format!("http://{}", unreachable()));
    let gw = setup.serve().await;

    // External, its service here: the entry's.
    let resp = send_with_body(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
        "q",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    edge_spans(&gw, 2).await;
    assert_eq!(payloads(&gw.spans, "api"), (1, 1, true));
    gw.spans.drain();

    // A call within the container: egress's.
    let resp = send_with_body(
        gw.egress,
        "POST /billing/charge HTTP/1.1\r\nhost: 127.0.0.1\r\n",
        "x",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    edge_spans(&gw, 2).await;
    assert_eq!(payloads(&gw.spans, "billing"), (1, 1, true));
    gw.spans.drain();

    // None: a call egress sends to another container, a request the
    // gateway answers, a call refused, and a request it fails to send on.
    let resp = send_with_body(
        gw.egress,
        "POST /orders/x HTTP/1.1\r\nhost: 127.0.0.1\r\n",
        "x",
    )
    .await;
    assert_eq!(status(&resp), "502", "{resp}");
    let resp = send_with_body(
        gw.external,
        "POST /nope HTTP/1.1\r\nhost: api.example.com\r\n",
        "x",
    )
    .await;
    assert_eq!(status(&resp), "404", "{resp}");
    let resp = send_with_body(
        gw.external,
        "POST /charge HTTP/1.1\r\nhost: container-b\r\nx-encore-service: billing\r\n",
        "x",
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    let resp = send_with_body(
        gw.external,
        "POST /orders HTTP/1.1\r\nhost: api.example.com\r\n",
        "x",
    )
    .await;
    assert_eq!(status(&resp), "502", "{resp}");
    // The answered and refused requests' spans, and the failed relay's two.
    edge_spans(&gw, 4).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gw.spans.logs().is_empty(), "{:?}", gw.spans.logs());
    let relay = gw
        .spans
        .spans()
        .into_iter()
        .find(|s| s.kind == edge_testing::SERVER && s.name == "POST /orders")
        .expect("the failed relay's span");
    assert_eq!(gw.spans.service_of(&relay).as_deref(), Some("api"));
    assert_eq!(status_code_of(&relay), Some(502));
    assert!(attr(&relay, "error.type").is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verified_call_in_an_unsampled_trace_propagates_and_records_nothing() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        &verified_call(&format!(
            "traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-00\r\n"
        )),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    let head = setup.billing.only();
    let traceparent = traceparent_of(&head);
    assert!(
        traceparent.starts_with(&format!("00-{CALLER_TRACE}-")),
        "{head}"
    );
    assert!(traceparent.ends_with("-00"), "not decided again: {head}");
    assert!(!traceparent.contains(CALLER_SPAN), "{head}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gw.spans.items().is_empty(), "{:?}", gw.spans.items());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verified_call_without_a_trace_starts_one_at_the_ratio() {
    for ratio in [0.0, 1.0] {
        let mut setup = Setup::signing().await;
        let (tracer, recorded) = edge_testing::tracer(ratio);
        setup.telemetry = Some(tracer);
        let gw = setup.serve().await;

        let resp = send(gw.external, &verified_call("tracestate: vendor=abc\r\n")).await;
        assert_eq!(status(&resp), "200", "{resp}");
        let head = setup.billing.only();
        let traceparent = traceparent_of(&head).to_string();
        assert!(!head.contains("tracestate"), "dropped: {head}");

        if ratio == 1.0 {
            let spans = wait_for_spans(&recorded, 2).await;
            assert!(
                server(&spans).parent_span_id.is_empty(),
                "a new trace's root"
            );
            let sent = client(&spans);
            assert_eq!(
                traceparent,
                format!("00-{}-{}-01", hex(&sent.trace_id), hex(&sent.span_id))
            );
        } else {
            assert!(traceparent.ends_with("-00"), "{traceparent}");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(recorded.items().is_empty(), "{:?}", recorded.items());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_and_misdirected_calls_are_recorded_with_their_error_type() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    // Whatever service it names, here, elsewhere, or none.
    for named in ["billing", "orders", "nope"] {
        let resp = send(
            gw.external,
            &format!(
                "POST /charge HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n\
                 x-encore-service: {named}\r\n"
            ),
        )
        .await;
        assert_eq!(status(&resp), "401", "{resp}");
        let spans = edge_spans(&gw, 1).await;
        assert!(clients(&spans).is_empty(), "{spans:?}");
        let span = spans[0].clone();
        assert_eq!(
            span.name,
            if named == "billing" {
                "POST /charge"
            } else {
                "POST"
            }
        );
        // Refused names share the gateway resource.
        assert_eq!(
            gw.spans.service_of(&span).as_deref(),
            Some("encore-gateway")
        );
        assert_eq!(attr(&span, "error.type"), Some("unauthenticated"));
        assert_eq!(status_code_of(&span), Some(401));
        assert!(!is_error(&span));
        gw.spans.drain();
    }

    // Addressed to no usable service: a call all the same.
    let resp = send(
        gw.external,
        "POST /charge HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n\
         x-encore-service: \r\n",
    )
    .await;
    assert_eq!(status(&resp), "400", "{resp}");
    let span = edge_spans(&gw, 1).await.remove(0);
    assert_eq!(
        gw.spans.service_of(&span).as_deref(),
        Some("encore-gateway")
    );
    assert_eq!(attr(&span, "error.type"), Some("invalid_request"));
    gw.spans.drain();

    let headers = signed(1, "inbound", &[("x-encore-service", "orders")]);
    let resp = send(
        gw.external,
        &format!("GET /status HTTP/1.1\r\nhost: container-b\r\n{headers}"),
    )
    .await;
    assert_eq!(status(&resp), "421", "{resp}");
    let span = edge_spans(&gw, 1).await.remove(0);
    assert_eq!(span.name, "GET");
    assert_eq!(gw.spans.service_of(&span).as_deref(), Some("orders"));
    assert_eq!(attr(&span, "error.type"), Some("misdirected"));
    assert_eq!(status_code_of(&span), Some(421));
    assert_eq!(setup.billing.count() + setup.orders.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_records_calls_to_local_and_remote_services() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;
    let traceparent = format!("00-{CALLER_TRACE}-{CALLER_SPAN}-01");

    // The outbound relay injects its CLIENT context.
    let resp = send(
        gw.egress,
        &format!(
            "GET /orders/status HTTP/1.1\r\nhost: 127.0.0.1\r\ntraceparent: {traceparent}\r\n"
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let spans = edge_spans(&gw, 2).await;
    let (hop, sent) = (server(&spans), client(&spans));
    assert_eq!(hex(&hop.parent_span_id), CALLER_SPAN);
    assert_eq!(sent.parent_span_id, hop.span_id);
    assert_eq!(hop.name, "egress to orders");
    assert_eq!(sent.name, "relay to orders");
    assert_eq!(attr(sent, "encore.target.service.name"), Some("orders"));
    assert_eq!(attr(hop, "url.path"), None);
    assert_eq!(attr(sent, "url.full"), None);
    assert_eq!(
        traceparent_of(&setup.orders.only()),
        format!("00-{CALLER_TRACE}-{}-01", hex(&sent.span_id))
    );
    gw.spans.drain();

    // To a service here: recorded once, under it.
    let resp = send(
        gw.egress,
        &format!(
            "POST /billing/charge?amount=3 HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\n\
             traceparent: {traceparent}\r\n"
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let spans = edge_spans(&gw, 2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(gw.spans.spans().len(), 2, "{:?}", gw.spans.spans());
    let span = server(&spans);
    assert_eq!(span.name, "egress to billing");
    assert_eq!(attr(span, "http.route"), Some("/charge"));
    assert_eq!(attr(span, "url.path"), Some("/billing/charge"));
    assert_eq!(hex(&span.parent_span_id), CALLER_SPAN);
    assert_eq!(status_code_of(span), Some(200));
    let sent = client(&spans);
    assert_eq!(sent.name, "forward to billing");
    assert_eq!(sent.parent_span_id, span.span_id);
    for span in [span, sent] {
        assert_eq!(gw.spans.service_of(span).as_deref(), Some("billing"));
        assert_eq!(attr(span, "encore.endpoint.name"), Some("Charge"));
    }
    assert_eq!(
        attr(sent, "url.full"),
        Some(format!("{}/charge?amount=3", setup.billing.url()).as_str())
    );
    assert_eq!(status_code_of(sent), Some(200));
    assert_eq!(
        traceparent_of(&setup.billing.only()),
        format!("00-{CALLER_TRACE}-{}-01", hex(&sent.span_id))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_records_a_remote_dns_failure_on_the_client_span() {
    let mut setup = Setup::new().await;
    setup.orders_url = Some("http://orders.invalid:8080".into());
    let gw = setup.serve().await;

    let resp = send(
        gw.egress,
        &format!(
            "GET /orders/status HTTP/1.1\r\nhost: 127.0.0.1\r\n\
             traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-01\r\n"
        ),
    )
    .await;
    assert_eq!(status(&resp), "502", "{resp}");

    gw.stop.send(true).unwrap();
    gw.served.await.unwrap().unwrap();
    let spans = gw.spans.spans();
    let (hop, attempt) = (server(&spans), client(&spans));
    assert_eq!(hex(&hop.parent_span_id), CALLER_SPAN);
    assert_eq!(attempt.parent_span_id, hop.span_id);
    assert_eq!(attempt.trace_id, hop.trace_id);
    assert_eq!(attr(attempt, "encore.target.service.name"), Some("orders"));
    assert_eq!(attr(attempt, "error.type"), Some("ConnectNoRoute"));
    assert!(is_error(attempt));
    assert_eq!(status_code_of(attempt), None);
    assert_eq!(status_code_of(hop), Some(502));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relayed_push_keeps_its_trace_and_is_not_recorded() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;
    let traceparent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    let resp = send(
        gw.external,
        &format!(
            "POST /__encore/pubsub/push/sub:ship HTTP/1.1\r\nhost: container-b\r\n\
             content-length: 0\r\ntraceparent: {traceparent}\r\n"
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(traceparent_of(&setup.orders.only()), traceparent);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gw.spans.items().is_empty());
}

/// An OTLP/gRPC trace receiver, recording what it is sent, each span with
/// its resource's `service.name` and its scope's name.
#[derive(Default, Clone)]
struct Receiver {
    spans: Arc<Mutex<Vec<(String, String, encore_telemetry::otlp::trace::v1::Span)>>>,
}

#[tonic::async_trait]
impl encore_telemetry::otlp::collector::trace::v1::trace_service_server::TraceService for Receiver {
    async fn export(
        &self,
        request: tonic::Request<
            encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest,
        >,
    ) -> Result<
        tonic::Response<encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceResponse>,
        tonic::Status,
    > {
        use encore_telemetry::otlp::common::v1::any_value::Value;
        let mut spans = self.spans.lock().unwrap();
        for rs in request.into_inner().resource_spans {
            let service = rs
                .resource
                .iter()
                .flat_map(|r| &r.attributes)
                .find(|kv| kv.key == "service.name")
                .and_then(|kv| match kv.value.as_ref()?.value.as_ref()? {
                    Value::StringValue(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            for ss in rs.scope_spans {
                let scope = ss.scope.map(|s| s.name).unwrap_or_default();
                for span in ss.spans {
                    spans.push((service.clone(), scope.clone(), span));
                }
            }
        }
        Ok(tonic::Response::new(Default::default()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protocol_spans_export_with_and_without_endpoint_schema() {
    use encore_telemetry::{semconv::attr as keys, testing::i64_attr};

    for (protocol, path) in [("graphql", "/graphql"), ("grpc", "/orders.Orders/Get")] {
        for schema in [true, false] {
            let receiver = Receiver::default();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let incoming = tonic::transport::server::TcpIncoming::from(listener);
            let collecting = tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(
                        encore_telemetry::otlp::collector::trace::v1::trace_service_server::TraceServiceServer::new(
                            receiver.clone(),
                        ),
                    )
                    .serve_with_incoming(incoming),
            );
            let mut setup = Setup::signing().await;
            setup.public = false;
            setup.users = if protocol == "graphql" {
                Recorder::sending(
                    r#"{"data":{"order":null},"errors":[{"message":"not found"}]}"#,
                    "content-type: application/graphql-response+json\r\n",
                )
                .await
            } else {
                Recorder::grpc_not_found().await
            };
            if schema {
                setup.users_routes = vec![(
                    route(path, "POST", "users"),
                    service_route(path, "POST", "orders.Get"),
                )];
            }
            let mut slice = setup.slice();
            slice.deployment.as_mut().unwrap().observability = Some(pb::Observability {
                tracing: vec![pb::TracingProvider::from(pb::TelemetryDestination {
                    rid: "traces".into(),
                    kind: Some(pb::telemetry_destination::Kind::OtlpGrpc(pb::OtlpGrpc {
                        endpoint,
                        ..Default::default()
                    })),
                })],
                ..Default::default()
            });
            setup.telemetry = Some(
                crate::edge::EdgeConfig::from_runtime_config(&slice)
                    .start(&tokio::runtime::Handle::current()),
            );
            let gw = setup.serve().await;
            let auth = signed(1, "inbound", &[("x-encore-service", "users")]);
            if protocol == "graphql" {
                let resp = send_with_body(
                    gw.external,
                    &format!("POST {path} HTTP/1.1\r\nhost: container-b\r\ncontent-type: application/json\r\n{auth}"),
                    br#"{"query":"query GetOrder { order { id } }","operationName":"GetOrder"}"#,
                )
                .await;
                assert_eq!(status(&resp), "200", "{resp}");
                assert!(resp.contains(r#""message":"not found""#), "{resp}");
            } else {
                let tcp = TcpStream::connect(gw.external).await.unwrap();
                let (mut http2, connection) = h2::client::handshake(tcp).await.unwrap();
                let client_task = tokio::spawn(connection);
                let mut req = http::Request::builder()
                    .method("POST")
                    .uri(format!("http://container-b{path}"))
                    .header("content-type", "application/grpc")
                    .header("te", "trailers");
                for line in auth.lines() {
                    let (name, value) = line.split_once(':').unwrap();
                    req = req.header(name, value.trim());
                }
                let (response, mut body) =
                    http2.send_request(req.body(()).unwrap(), false).unwrap();
                body.send_data(grpc_frame(&[]).into(), true).unwrap();
                let response = response.await.unwrap();
                assert_eq!(response.status(), 200);
                let mut body = response.into_body();
                while let Some(data) = body.data().await {
                    assert!(data.unwrap().is_empty());
                }
                assert_eq!(body.trailers().await.unwrap().unwrap()["grpc-status"], "5");
                assert_eq!(setup.users.only_raw(), path);
                client_task.abort();
            }
            gw.stop.send(true).unwrap();
            gw.served.await.unwrap().unwrap();
            collecting.abort();
            let received = receiver.spans.lock().unwrap();
            assert_eq!(received.len(), 2, "{received:?}");
            let (service, scope, span) = received
                .iter()
                .find(|(_, _, span)| span.kind == edge_testing::SERVER)
                .unwrap();
            assert_eq!(service, "users");
            assert_eq!(scope, "encore.runtime");
            assert_eq!(span.name, "ingress for users");
            assert_eq!(attr(span, keys::HTTP_ROUTE), schema.then_some(path));
            assert_eq!(attr(span, keys::ENCORE_REQUEST_PROTOCOL), Some(protocol));
            assert_eq!(status_code_of(span), Some(200));
            let grpc_status = i64_attr(span, keys::ENCORE_GRPC_STATUS_CODE);
            let graphql_name = attr(span, keys::ENCORE_GRAPHQL_OPERATION_NAME);
            let graphql_type = attr(span, keys::ENCORE_GRAPHQL_OPERATION_TYPE);
            let graphql_errors = i64_attr(span, keys::ENCORE_GRAPHQL_ERROR_COUNT);
            if protocol == "graphql" {
                assert_eq!(graphql_name, Some("GetOrder"));
                assert_eq!(graphql_type, Some("query"));
                assert_eq!(graphql_errors, Some(1));
            } else {
                assert_eq!(grpc_status, Some(5));
            }
            eprintln!(
                "{protocol} schema={schema}: span={:?}, route={:?}, grpc_status={grpc_status:?}, graphql_name={graphql_name:?}, graphql_type={graphql_type:?}, graphql_errors={graphql_errors:?}",
                span.name,
                attr(span, keys::HTTP_ROUTE),
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edge_spans_reach_the_traces_destination() {
    let receiver = Receiver::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let incoming = tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(
                encore_telemetry::otlp::collector::trace::v1::trace_service_server::TraceServiceServer::new(
                    receiver.clone(),
                ),
            )
            .serve_with_incoming(incoming),
    );

    let mut setup = Setup::new().await;
    let mut slice = setup.slice();
    slice
        .deployment
        .as_mut()
        .unwrap()
        .observability
        .get_or_insert_with(Default::default)
        .tracing = (vec![
        // Unusable, so skipped.
        pb::TelemetryDestination {
            rid: "no-kind".into(),
            kind: None,
        },
        pb::TelemetryDestination {
            rid: "traces".into(),
            kind: Some(pb::telemetry_destination::Kind::OtlpGrpc(pb::OtlpGrpc {
                auth: None,
                endpoint,
                ..Default::default()
            })),
        },
    ])
    .into_iter()
    .map(pb::TracingProvider::from)
    .collect();
    setup.telemetry = Some(
        crate::edge::EdgeConfig::from_runtime_config(&slice)
            .start(&tokio::runtime::Handle::current()),
    );
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/7 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    // Stopping exports what is still queued.
    gw.stop.send(true).unwrap();
    gw.served.await.unwrap().unwrap();

    let received = receiver.spans.lock().unwrap().clone();
    for (service, scope, _) in &received {
        assert_eq!(service, "api");
        assert_eq!(scope, "encore.runtime");
    }
    let spans: Vec<_> = received.into_iter().map(|(_, _, s)| s).collect();
    assert_eq!(spans.len(), 2, "{spans:?}");
    let finished = server(&spans);
    assert_ne!(finished.end_time_unix_nano, 0);
    assert_eq!(finished.name, "GET /users/{id}");
    let sent = client(&spans);
    assert_ne!(sent.end_time_unix_nano, 0);
    assert_eq!(
        traceparent_of(&setup.users.only()),
        format!("00-{}-{}-01", hex(&sent.trace_id), hex(&sent.span_id))
    );
}

/// The request durations recorded once there are `n`, each with its
/// resource's `service.name` and attributes, sorted.
async fn wait_for_durations(
    recorded: &Recorded,
    n: usize,
) -> Vec<(String, std::collections::BTreeMap<String, String>)> {
    for _ in 0..250 {
        let mut durations: Vec<_> = recorded
            .durations()
            .iter()
            .map(|(service, point)| {
                assert_eq!(point.value.count, 1, "{service}: {point:?}");
                (
                    service.clone(),
                    encore_telemetry::testing::point_attrs(point),
                )
            })
            .collect();
        if durations.len() >= n {
            durations.sort();
            return durations;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("expected {n} durations, got {:?}", recorded.durations());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn request_durations_are_recorded_with_the_service_handling_them() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    let public = "GET /users/42 HTTP/1.1\r\nhost: api.example.com\r\n";
    assert_eq!(status(&send(gw.external, public).await), "200");
    let call = verified_call("");
    assert_eq!(status(&send(gw.external, &call).await), "200");
    let egress = "GET /users/me HTTP/1.1\r\nhost: 127.0.0.1\r\n";
    assert_eq!(status(&send(gw.egress, egress).await), "200");
    let miss = "GET /nope HTTP/1.1\r\nhost: api.example.com\r\n";
    assert_eq!(status(&send(gw.external, miss).await), "404");
    let refused = "POST /charge HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n\
                   x-encore-service: billing\r\n";
    assert_eq!(status(&send(gw.external, refused).await), "401");

    let got = wait_for_durations(&gw.spans, 5).await;
    let want = |service: &str, method: &str, status: &str, extra: &[(&str, &str)]| {
        let mut attrs: std::collections::BTreeMap<String, String> = [
            ("http.request.method", method),
            ("http.response.status_code", status),
            ("network.protocol.version", "1.1"),
            ("url.scheme", "http"),
        ]
        .iter()
        .chain(extra)
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        attrs.retain(|_, v| !v.is_empty());
        (service.to_string(), attrs)
    };
    let mut want = vec![
        want(
            "api",
            "GET",
            "404",
            &[
                ("encore.gateway.name", "api"),
                ("error.type", "route_not_found"),
            ],
        ),
        want(
            "api",
            "GET",
            "200",
            &[
                ("encore.gateway.name", "api"),
                ("encore.target.service.name", "users"),
                ("http.route", "/users/{id}"),
            ],
        ),
        // A call matching an endpoint its service declares, under it; the
        // egress call to `/me` matches none.
        want(
            "billing",
            "POST",
            "200",
            &[
                ("encore.endpoint.name", "Charge"),
                ("encore.target.service.name", "billing"),
                ("http.route", "/charge"),
            ],
        ),
        want(
            "encore-gateway",
            "POST",
            "401",
            &[
                ("error.type", "unauthenticated"),
                ("encore.endpoint.name", "Charge"),
                ("http.route", "/charge"),
            ],
        ),
        want(
            "users",
            "GET",
            "200",
            &[("encore.target.service.name", "users")],
        ),
    ];
    want.sort();
    assert_eq!(got, want);
}

mod front;
mod frontend;
mod grpc_web;
mod middleware;
mod noop;
mod push;
mod relay;

// --- the propagation check ---

/// The `tracestate` a recorded request head carries, if any.
fn tracestate_of(head: &str) -> Option<&str> {
    head.lines()
        .find_map(|l| l.strip_prefix("tracestate:"))
        .map(str::trim)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_check_on_what_a_service_is_handed_is_marked() {
    let mut setup = Setup::signing().await;
    setup.check_propagation = true;
    let gw = setup.serve().await;

    // A public request: its client's tracestate, after the mark. A client
    // cannot set Request Context, so it is a request without.
    let resp = send(
        gw.external,
        &format!(
            "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n\
             traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-01\r\n\
             tracestate: vendor=abc,encore=rc\r\nx-encore-meta-ctx-user: e30\r\n"
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    // A new trace: the mark alone.
    let resp = send(
        gw.external,
        "GET /users/2 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let seen = setup.users.seen.lock().unwrap().clone();
    assert_eq!(
        seen.iter().map(|h| tracestate_of(h)).collect::<Vec<_>>(),
        vec![Some("encore=r,vendor=abc"), Some("encore=r")]
    );

    // A verified call, with Request Context it is signed with.
    let headers = signed(
        1,
        "inbound",
        &[
            ("x-encore-service", "billing"),
            ("x-encore-meta-ctx-user", "eyJpZCI6MX0"),
        ],
    );
    let call = format!(
        "POST /charge HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n\
         traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-01\r\ntracestate: encore=r\r\n{headers}"
    );
    let resp = send(gw.external, &call).await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.billing.only();
    assert_eq!(tracestate_of(&head), Some("encore=rc"), "{head}");
    assert!(head.contains("x-encore-meta-ctx-user: eyj"), "{head}");

    // Through egress, to a service here: marked anew. To another container:
    // as sent, for its external listener to mark.
    let egress = |path: &str| {
        format!(
            "GET {path} HTTP/1.1\r\nhost: 127.0.0.1\r\n\
             traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-01\r\ntracestate: encore=rc\r\n\
             x-encore-meta-ctx-user: e30\r\n"
        )
    };
    assert_eq!(status(&send(gw.egress, &egress("/users/3")).await), "200");
    assert_eq!(status(&send(gw.egress, &egress("/orders/4")).await), "200");
    let seen = setup.users.seen.lock().unwrap().clone();
    assert_eq!(tracestate_of(&seen[2]), Some("encore=rc"), "{}", seen[2]);
    let head = setup.orders.only();
    assert_eq!(tracestate_of(&head), Some("encore=rc"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_judges_each_call_by_its_requests_mark() {
    let mut setup = Setup::new().await;
    setup.check_propagation = true;
    let gw = setup.serve().await;
    let logs = crate::tests::captured_logs();

    let traceparent = format!("traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-01\r\n");
    let calls = [
        ("/untraced", String::new(), "untraced"),
        ("/detached", traceparent.clone(), "detached"),
        (
            "/dropped",
            format!("{traceparent}tracestate: encore=rc\r\n"),
            "context_dropped",
        ),
        (
            "/kept",
            format!("{traceparent}tracestate: encore=rc\r\nx-encore-meta-ctx-user: e30\r\n"),
            "propagated",
        ),
        (
            "/plain",
            format!("{traceparent}tracestate: rojo=1,encore=r\r\n"),
            "propagated",
        ),
    ];
    for (path, headers, _) in &calls {
        let head = format!(
            "GET /billing{path} HTTP/1.1\r\nhost: 127.0.0.1\r\n\
             x-encore-meta-caller: api:users.Get\r\n{headers}"
        );
        // Never refused.
        assert_eq!(status(&send(gw.egress, &head).await), "200");
    }

    let spans = edge_spans(&gw, 2 * calls.len()).await;
    for (path, _, verdict) in &calls {
        let span = spans
            .iter()
            .find(|s| {
                s.kind == edge_testing::SERVER
                    && attr(s, "url.path").and_then(|path| path.strip_prefix("/billing"))
                        == Some(*path)
            })
            .unwrap_or_else(|| panic!("no span of {path}"));
        assert_eq!(attr(span, "encore.propagation"), Some(*verdict), "{path}");
    }
    let line = crate::tests::wait_for_log(&logs, &["callee=billing", "path=/dropped"]).await;
    assert!(line.contains("WARN"), "{line}");
    assert!(line.contains("verdict=context_dropped"), "{line}");
    assert!(line.contains("caller=\"api:users.Get\""), "{line}");
    assert!(line.contains("count=1"), "{line}");

    // Counted by verdict, under the callee's resource.
    let counted: Vec<(String, String, u64)> = gw
        .spans
        .broken_calls()
        .into_iter()
        .map(|(service, attrs, n)| (service, attrs["encore.propagation"].clone(), n))
        .collect();
    assert_eq!(
        counted,
        vec![
            ("billing".to_string(), "context_dropped".to_string(), 1),
            ("billing".to_string(), "detached".to_string(), 1),
            ("billing".to_string(), "untraced".to_string(), 1),
        ]
    );

    // A call to another container is judged too; it has no span here.
    let resp = send(gw.egress, "GET /orders/x HTTP/1.1\r\nhost: 127.0.0.1\r\n").await;
    assert_eq!(status(&resp), "200", "{resp}");
    crate::tests::wait_for_log(&logs, &["callee=orders", "path=/x", "verdict=untraced"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_the_check_off_nothing_is_marked_or_judged() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(tracestate_of(&setup.users.only()), None);
    let call = format!(
        "GET /billing/charge HTTP/1.1\r\nhost: 127.0.0.1\r\n\
         traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-01\r\ntracestate: vendor=abc\r\n"
    );
    assert_eq!(status(&send(gw.egress, &call).await), "200");
    assert_eq!(tracestate_of(&setup.billing.only()), Some("vendor=abc"));

    let spans = edge_spans(&gw, 4).await;
    for span in &spans {
        assert_eq!(attr(span, "encore.propagation"), None, "{}", span.name);
    }
    assert!(gw.spans.broken_calls().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_platform_requests_duration_is_named_as_a_calls_is() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    let public = "GET /users/42 HTTP/1.1\r\nhost: api.example.com\r\n".to_string();
    let call = format!(
        "GET /users/42 HTTP/1.1\r\nhost: container-b\r\ncontent-length: 0\r\n{}",
        signed(1, "inbound", &[("x-encore-service", "users")])
    );
    let platform = from_platform("GET", "/users/42", Some("users"));
    let scheduled = format!("{platform}x-encore-cron-trigger: scheduled\r\n");
    let relayed = relayed_from_platform("GET", "/users/42", "users");
    for req in [public, call, platform, scheduled, relayed] {
        assert_eq!(status(&send(gw.external, &req).await), "200", "{req}");
    }

    // Each collection holds what was recorded since the previous one.
    let mut got = std::collections::BTreeMap::new();
    for _ in 0..250 {
        for (service, point) in gw.spans.durations() {
            let key = (service, encore_telemetry::testing::point_attrs(&point));
            *got.entry(key).or_insert(0) += point.value.count;
        }
        if got.values().sum::<u64>() >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let attrs = |extra: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
        [
            ("http.request.method", "GET"),
            ("http.response.status_code", "200"),
            ("http.route", "/users/{id}"),
            ("network.protocol.version", "1.1"),
            ("url.scheme", "http"),
        ]
        .iter()
        .chain(extra)
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    };
    // The call and the platform requests, relayed or not, are one series,
    // under the service, naming its endpoint; the public request has its
    // route, under its gateway.
    let want = std::collections::BTreeMap::from([
        (
            (
                "api".to_string(),
                attrs(&[
                    ("encore.gateway.name", "api"),
                    ("encore.target.service.name", "users"),
                ]),
            ),
            1,
        ),
        (
            (
                "users".to_string(),
                attrs(&[
                    ("encore.endpoint.name", "Get"),
                    ("encore.target.service.name", "users"),
                ]),
            ),
            4,
        ),
    ]);
    assert_eq!(got, want);
}

// --- redaction ---

/// A gRPC message frame of `payload`.
fn grpc_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0];
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// A length-delimited protobuf field `number` holding `value`.
fn proto_string(number: u8, value: &str) -> Vec<u8> {
    let mut out = vec![(number << 3) | 2, value.len() as u8];
    out.extend_from_slice(value.as_bytes());
    out
}

/// The payload events `recorded` holds once there are `n`.
async fn wait_for_logs(
    recorded: &Recorded,
    n: usize,
) -> Vec<encore_telemetry::otlp::logs::v1::LogRecord> {
    for _ in 0..250 {
        let logs = recorded.logs();
        if logs.len() >= n {
            return logs;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("expected {n} payload events, got {:?}", recorded.logs());
}

/// A payload event's body, as bytes.
fn payload_bytes(record: &encore_telemetry::otlp::logs::v1::LogRecord) -> Vec<u8> {
    use encore_telemetry::otlp::common::v1::any_value::Value;
    match record.body.as_ref().and_then(|b| b.value.as_ref()) {
        Some(Value::StringValue(s)) => s.as_bytes().to_vec(),
        Some(Value::BytesValue(b)) => b.clone(),
        other => panic!("want a body, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grpc_methods_sensitive_values_are_redacted_and_a_sensitive_methods_kept_out() {
    use pb::redaction_rules::Rules;
    use pb::{FieldPath, FieldPathElement, FieldType, ProtobufRules, RedactionRules};
    let mut setup = Setup::new().await;
    let method = |path: &str, endpoint: &str, sensitive: bool, request| {
        let declared = match sensitive {
            true => with_recording(
                path,
                "POST",
                endpoint,
                pb::endpoint::Recording::Sensitive(pb::Sensitive {}),
            ),
            false => declared(
                path,
                "POST",
                endpoint,
                pb::Redaction {
                    request,
                    ..Default::default()
                },
            ),
        };
        (route(path, "POST", "users"), declared)
    };
    let login = method(
        "/users.Users/Login",
        "users.Users.Login",
        false,
        vec![RedactionRules {
            rules: Some(Rules::Protobuf(ProtobufRules {
                paths: vec![FieldPath {
                    elements: vec![FieldPathElement {
                        field_number: 2,
                        field_type: FieldType::String.into(),
                        value_type: None,
                    }],
                }],
            })),
        }],
    );
    let reset = method("/users.Users/Reset", "users.Users.Reset", true, vec![]);
    setup.users_routes = vec![login, reset];
    let gw = setup.serve().await;

    let message = [proto_string(1, "ann"), proto_string(2, "hunter2")].concat();
    let sent = grpc_frame(&message);
    let head = "POST /users.Users/Login HTTP/1.1\r\nhost: api.example.com\r\n\
                content-type: application/grpc\r\nx-trace-me: yes\r\n";
    let resp = send_with_body(gw.external, head, &sent).await;
    assert_eq!(status(&resp), "200", "{resp}");

    let logs = wait_for_logs(&gw.spans, 2).await;
    let kind = |r: &&encore_telemetry::otlp::logs::v1::LogRecord| {
        r.attributes
            .iter()
            .find(|kv| kv.key == "encore.payload.kind")
            .and_then(|kv| kv.value.clone()?.value)
    };
    use encore_telemetry::otlp::common::v1::any_value::Value;
    let request = logs
        .iter()
        .find(|r| kind(r) == Some(Value::StringValue("request".into())))
        .expect("a request event");
    let redacted = [proto_string(1, "ann"), proto_string(2, "[REDACTED]")].concat();
    assert_eq!(payload_bytes(request), grpc_frame(&redacted));
    let spans = edge_spans(&gw, 2).await;
    assert_eq!(gw.spans.service_of(server(&spans)).as_deref(), Some("api"));
    assert!(
        server(&spans)
            .attributes
            .iter()
            .any(|kv| kv.key == "http.request.header.x-trace-me")
    );

    // A Sensitive Endpoint: none of it.
    gw.spans.drain();
    let resp = send_with_body(
        gw.external,
        "POST /users.Users/Reset HTTP/1.1\r\nhost: api.example.com\r\n\
         content-type: application/grpc\r\nx-trace-me: yes\r\n",
        &sent,
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let spans = edge_spans(&gw, 2).await;
    let span = server(&spans);
    assert_eq!(span.name, "POST /users.Users/Reset");
    assert!(
        !span
            .attributes
            .iter()
            .any(|kv| kv.key.starts_with("http.request.header.")
                || kv.key.starts_with("http.response.header.")),
        "{span:?}"
    );
    assert!(gw.spans.logs().is_empty(), "{:?}", gw.spans.logs());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_openapi_operations_sensitive_values_are_redacted_where_it_is_served() {
    use pb::redaction_rules::Rules;
    use pb::{JsonRules, RedactionRules};
    let mut setup = Setup::new().await;
    let json = vec![RedactionRules {
        rules: Some(Rules::Json(JsonRules {
            paths: vec![encore_runtimecfg::scrub::fields(&["card"])],
        })),
    }];
    let declared = declared(
        "/accounts/{account}",
        "POST",
        "users.Pay",
        pb::Redaction {
            request: json,
            request_headers: vec!["x-api-key".into()],
            query: vec!["otp".into()],
            path_params: vec!["account".into()],
            ..Default::default()
        },
    );
    setup.users_routes = vec![(route("/accounts/{account}", "POST", "users"), declared)];
    let gw = setup.serve().await;

    let body = br#"{"card": "4242", "amount": 1}"#;
    let head = "POST /accounts/acc-7?otp=9&page=2 HTTP/1.1\r\nhost: api.example.com\r\n\
                content-type: application/json\r\nx-api-key: k-1\r\n";
    let resp = send_with_body(gw.external, head, body).await;
    assert_eq!(status(&resp), "200", "{resp}");

    let logs = wait_for_logs(&gw.spans, 1).await;
    let request = logs
        .iter()
        .find(|r| {
            r.attributes.iter().any(|kv| {
                kv.key == "encore.payload.kind"
                    && kv.value.as_ref().and_then(|v| v.value.as_ref())
                        == Some(
                            &encore_telemetry::otlp::common::v1::any_value::Value::StringValue(
                                "request".into(),
                            ),
                        )
            })
        })
        .expect("a request event");
    assert_eq!(
        payload_bytes(request),
        br#"{"card": "[REDACTED]", "amount": 1}"#
    );
    let spans = edge_spans(&gw, 2).await;
    let span = server(&spans);
    let attr = |key: &str| {
        span.attributes
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.clone()?.value)
    };
    use encore_telemetry::otlp::common::v1::any_value::Value;
    assert_eq!(
        attr("url.path"),
        Some(Value::StringValue("/accounts/REDACTED".into()))
    );
    let header = format!("{:?}", attr("http.request.header.x-api-key"));
    assert!(
        header.contains("[REDACTED]") && !header.contains("k-1"),
        "{header}"
    );
    let full = format!("{spans:?}");
    assert!(!full.contains("acc-7") && !full.contains("otp=9"), "{full}");
}

/// A route that rewrites (an expose rule's `src` and `dst`) sends the public
/// request to the service at the path its route names, filled from its
/// parameters, the query kept. What is recorded of it is the endpoint's
/// served there: its sensitive values redacted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rewritten_route_reaches_the_service_at_its_service_path() {
    use pb::redaction_rules::Rules;
    use pb::{JsonRules, RedactionRules};
    let mut setup = Setup::new().await;
    let declared = declared(
        "/accounts/{account}",
        "POST",
        "users.Pay",
        pb::Redaction {
            request: vec![RedactionRules {
                rules: Some(Rules::Json(JsonRules {
                    paths: vec![encore_runtimecfg::scrub::fields(&["card"])],
                })),
            }],
            ..Default::default()
        },
    );
    let rewriting = Route {
        methods: Vec::new(),
        service_path: "/accounts/{account}".into(),
        ..route("/v2/pay/{account}/now", "POST", "users")
    };
    setup.users_routes = vec![(rewriting, declared)];
    let gw = setup.serve().await;

    let body = br#"{"card": "4242", "amount": 1}"#;
    let head = "POST /v2/pay/acc-7/now?page=2 HTTP/1.1\r\nhost: api.example.com\r\n\
                content-type: application/json\r\n";
    let resp = send_with_body(gw.external, head, body).await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(resp.ends_with("users"), "{resp}");
    let seen = setup.users.only();
    assert!(seen.starts_with("post /accounts/acc-7?page=2 "), "{seen}");

    let logs = wait_for_logs(&gw.spans, 1).await;
    let request = logs
        .iter()
        .find(|r| {
            r.attributes.iter().any(|kv| {
                kv.key == "encore.payload.kind"
                    && kv.value.as_ref().and_then(|v| v.value.as_ref())
                        == Some(
                            &encore_telemetry::otlp::common::v1::any_value::Value::StringValue(
                                "request".into(),
                            ),
                        )
            })
        })
        .expect("a request event");
    assert_eq!(
        payload_bytes(request),
        br#"{"card": "[REDACTED]", "amount": 1}"#
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_openapi_operations_form_is_redacted_where_it_is_served() {
    use pb::redaction_rules::Rules;
    use pb::{FormRules, JsonRules, RedactionRules};
    let mut setup = Setup::new().await;
    let request = vec![
        RedactionRules {
            rules: Some(Rules::Json(JsonRules::default())),
        },
        RedactionRules {
            rules: Some(Rules::Form(FormRules {
                fields: vec!["card".into()],
                ..Default::default()
            })),
        },
    ];
    let declared = declared(
        "/pay",
        "POST",
        "users.Pay",
        pb::Redaction {
            request,
            ..Default::default()
        },
    );
    setup.users_routes = vec![(route("/pay", "POST", "users"), declared)];
    let gw = setup.serve().await;

    let body = b"card%5Bnumber%5D=4242&amount=1";
    let head = "POST /pay HTTP/1.1\r\nhost: api.example.com\r\n\
                content-type: application/x-www-form-urlencoded\r\n";
    let resp = send_with_body(gw.external, head, body).await;
    assert_eq!(status(&resp), "200", "{resp}");

    let logs = wait_for_logs(&gw.spans, 1).await;
    let recorded: Vec<Vec<u8>> = logs.iter().map(payload_bytes).collect();
    assert!(
        recorded.contains(&b"card%5Bnumber%5D=REDACTED&amount=1".to_vec()),
        "{recorded:?}"
    );
}

/// A service of one WebSocket: it accepts the handshake and answers what it
/// is sent, shouting. Returns its address and the handshake's head.
async fn shouting() -> (SocketAddr, tokio::sync::oneshot::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        tx.send(String::from_utf8_lossy(&buf[..n]).into_owned())
            .unwrap();
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\n\
                  connection: upgrade\r\nsec-websocket-protocol: encore-ws\r\n\r\n",
            )
            .await
            .unwrap();
        while let Ok(n @ 1..) = stream.read(&mut buf).await {
            let shout = buf[..n].to_ascii_uppercase();
            if stream.write_all(&shout).await.is_err() {
                return;
            }
        }
    });
    (addr, rx)
}

/// A WebSocket's handshake for `GET /users/1`, with `headers`.
fn handshake(headers: &str) -> String {
    format!(
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\nconnection: Upgrade\r\n\
         upgrade: websocket\r\nsec-websocket-version: 13\r\n\
         sec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\n{headers}"
    )
}

/// A page's WebSocket passes through both ways, its headers unpacked from its
/// subprotocol before Middleware, the service or a span sees them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_websocket_passes_through_with_its_headers_unpacked() {
    use crate::middleware::Hooks;
    use crate::middleware::testing::Scripted;
    use base64::Engine as _;

    let (addr, head) = shouting().await;
    let log = Arc::default();
    let auth = Arc::new(Scripted::new("auth", &log));
    let mut setup = Setup::new().await;
    setup.users.addr = addr;
    setup.middleware = vec![auth.spec(Hooks::REQUEST, r#"{"headers": ["authorization"]}"#)];
    let gw = setup.serve().await;

    let packed = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(r#"{"authorization":"Bearer t0ken"}"#);
    let mut conn = TcpStream::connect(gw.external).await.unwrap();
    // Of the gateway's own host, so its credentials are its own.
    conn.write_all(
        handshake(&format!(
            "origin: https://api.example.com\r\n\
             sec-websocket-protocol: encore-ws, encore.dev.headers.{packed}\r\n\r\n"
        ))
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut got = String::new();
    let mut buf = [0u8; 4096];
    let mut said = false;
    while !got.ends_with("HELLO") {
        let n = tokio::time::timeout(Duration::from_secs(5), conn.read(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("timed out after {got}"))
            .unwrap();
        assert!(n > 0, "closed after {got}");
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
        if !said && got.contains("\r\n\r\n") {
            assert_eq!(status(&got), "101", "{got}");
            conn.write_all(b"hello").await.unwrap();
            said = true;
        }
    }
    let seen = auth.seen.lock().unwrap()[0].clone();
    assert_eq!(
        seen.headers,
        [("authorization".to_string(), "Bearer t0ken".to_string())]
    );
    let head = head.await.unwrap().to_lowercase();
    assert!(head.contains("authorization: bearer t0ken\r\n"), "{head}");
    assert!(
        head.contains("sec-websocket-protocol: encore-ws\r\n"),
        "{head}"
    );
    drop(conn);
    let spans = edge_spans(&gw, 2).await;
    assert_eq!(status_code_of(server(&spans)), Some(101));
    let recorded = format!("{spans:?}");
    assert!(!recorded.contains("t0ken") && !recorded.contains(&packed));
}

/// The gateway holds a page's WebSocket to its CORS policy, which no browser
/// does, before Middleware or the service is asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_websocket_of_a_page_not_allowed_is_refused() {
    use crate::middleware::Hooks;
    use crate::middleware::testing::Scripted;

    let log = Arc::default();
    let auth = Arc::new(Scripted::new("auth", &log));
    let mut setup = Setup::new().await;
    setup.middleware = vec![auth.spec(Hooks::REQUEST, "{}")];
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        &handshake("origin: https://evil.example\r\ncookie: session=1\r\n"),
    )
    .await;
    assert_eq!(status(&resp), "403", "{resp}");
    assert_eq!(
        body(&resp),
        error(
            "permission_denied",
            "the gateway does not let this page open a WebSocket: origin not allowed with \
             credentials, which the request carries (Authorization or Cookie)"
        )
    );
    let spans = edge_spans(&gw, 1).await;
    let span = server(&spans);
    assert_eq!(attr(span, "error.type"), Some("cors_rejected"));
    assert!(attr(span, "encore.cors.refusal").is_some());
    assert_eq!(attr(span, "http.route"), Some("/users/{id}"));
    assert_eq!(setup.users.count(), 0);
    assert!(auth.seen.lock().unwrap().is_empty());

    // A page cannot pass itself off as the gateway's own, as a proxy's client
    // would: its headers are refused.
    let packed = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        r#"{"x-forwarded-host":"evil.example"}"#,
    );
    let resp = send(
        gw.external,
        &handshake(&format!(
            "origin: https://evil.example\r\n\
             sec-websocket-protocol: encore.dev.headers.{packed}\r\n"
        )),
    )
    .await;
    assert_eq!(status(&resp), "400", "{resp}");
    assert_eq!(setup.users.count(), 0);
}

/// A service's stream to another, through the container's egress.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_services_websocket_passes_through_egress() {
    let (addr, head) = shouting().await;
    let mut setup = Setup::new().await;
    setup.users.addr = addr;
    let gw = setup.serve().await;

    let mut conn = TcpStream::connect(gw.egress).await.unwrap();
    let request = handshake("x-token: t\r\n").replace("/users/1", "/users/chat") + "\r\n";
    conn.write_all(request.as_bytes()).await.unwrap();
    let mut got = String::new();
    let mut buf = [0u8; 4096];
    let mut said = false;
    while !got.ends_with("HELLO") {
        let n = tokio::time::timeout(Duration::from_secs(5), conn.read(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("timed out after {got}"))
            .unwrap();
        assert!(n > 0, "closed after {got}");
        got.push_str(&String::from_utf8_lossy(&buf[..n]));
        if !said && got.contains("\r\n\r\n") {
            assert_eq!(status(&got), "101", "{got}");
            conn.write_all(b"hello").await.unwrap();
            said = true;
        }
    }
    let head = head.await.unwrap();
    assert!(head.starts_with("GET /chat HTTP/1.1"), "{head}");
}
