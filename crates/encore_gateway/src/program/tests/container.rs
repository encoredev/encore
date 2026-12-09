//! A gateway program in a container, against real sockets: its slice cut by
//! `encore_runtimecfg::slice` from a deployer's config, the supervisor's
//! signing service serving the supervisor's slice, with real keys, and fake
//! services recording what they are sent.
//!
//! The container runs `users` beside the program of `edge`; `orders` runs in
//! another container. Calls from other containers are signed with key 1
//! (`inbound`), calls to `orders` with key 2 (`orders`), and requests from the
//! platform with the platform's key 3 (`platform`).

use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use encore_call_signing::{Client, Clients, SigningServer};
use encore_pubsub_push::testing::{BODY, Google, Process};
use encore_reqauth::svcauth::{self, ServiceAuthMethod};
use encore_runtimecfg::slice::{self as slicing, Addresses, ProgramPort};
use pb::pub_sub_subscription::{GcpConfig, ProviderConfig};
use pb::service_auth::{AuthMethod, EncoreAuth, NoopAuth};
use tokio::net::UnixStream;
use tokio::sync::oneshot;

use super::*;
use crate::container::behind_front::Front;
use crate::middleware::testing::{Log, Scripted};
use crate::middleware::{Continue, Hooks, MiddlewareSpec};

const APP: &str = "app";
const ENV: &str = "prod";

/// The service account pushes are made by, and the audience their tokens
/// are for.
const PUSHER: &str = "pusher@app.iam.gserviceaccount.com";
const AUDIENCE: &str = "https://push.example.com";

/// A Request Context value, `{"id":42}`, as a Middleware sets it.
const USER: &str = "eyJpZCI6NDJ9";

/// The key the platform signs its requests with.
const PLATFORM_KEY_ID: u32 = 3;
const PLATFORM_KEY: &str = "platform";

/// A service recording each request head it is sent, as sent, answering
/// `200 <name>`, over HTTP/1.1 or, to a client speaking it, HTTP/2.
struct Recorder {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
    async fn start(name: &'static str) -> Recorder {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer(name, stream, Arc::clone(&log)));
            }
        });
        Recorder { addr, seen }
    }

    /// The one request it was sent, as sent: a signature does not survive
    /// lowercasing.
    fn only(&self) -> String {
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

/// Answers the connection `stream` as `name`: HTTP/2 if it opens with the
/// HTTP/2 preface, else HTTP/1.1.
async fn answer(name: &'static str, mut stream: TcpStream, log: Arc<Mutex<Vec<String>>>) {
    let mut buf = vec![0u8; 8192];
    let n = stream.peek(&mut buf).await.unwrap_or(0);
    if n == 0 {
        return;
    }
    if !buf.starts_with(b"PRI * HTTP/2.0") {
        let n = stream.read(&mut buf).await.unwrap_or(0);
        log.lock()
            .unwrap()
            .push(String::from_utf8_lossy(&buf[..n]).into_owned());
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{name}",
            name.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        return;
    }
    let Ok(mut conn) = h2::server::handshake(stream).await else {
        return;
    };
    while let Some(Ok((req, mut respond))) = conn.accept().await {
        let mut head = format!(
            "{} {} {:?}\r\n",
            req.method(),
            req.uri().path(),
            req.version()
        );
        for (key, value) in req.headers() {
            head.push_str(&format!("{key}: {}\r\n", value.to_str().unwrap_or("")));
        }
        log.lock().unwrap().push(head);
        let resp = http::Response::builder().status(200).body(()).unwrap();
        if let Ok(mut body) = respond.send_response(resp, false) {
            let _ = body.send_data(bytes::Bytes::from_static(name.as_bytes()), true);
        }
    }
}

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
    svcauth::EncoreAuth::for_environment(
        APP.into(),
        ENV.into(),
        vec![svcauth::EncoreAuthKey {
            key_id: id,
            data: Box::new(key.as_bytes().to_vec()),
        }],
    )
}

/// The headers of a raw request head.
fn headers_of(head: &str) -> http::HeaderMap {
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
    headers
}

/// The value of the header `name` in a raw request head, if it is there.
fn header<'h>(head: &'h str, name: &str) -> Option<&'h str> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

/// `meta` signed with key `id`, as another container's gateway signs a call,
/// as raw header lines.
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

/// A request from the platform, `method target` for `service`, signed with
/// its key, as a raw head.
fn from_platform(method: &str, target: &str, service: &str) -> String {
    from_platform_with_traceparent(method, target, service, None)
}

fn from_platform_with_traceparent(
    method: &str,
    target: &str,
    service: &str,
    parent: Option<&str>,
) -> String {
    use encore_reqauth::platform;
    let date = httpdate::fmt_http_date(SystemTime::now());
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (target, None),
    };
    let signed = platform::Signed {
        date: &date,
        method,
        service: Some(service),
        path,
        query,
    };
    let mac = platform::sign(PLATFORM_KEY_ID, PLATFORM_KEY.as_bytes(), &signed);
    let mut request = format!(
        "{method} {target} HTTP/1.1\r\nhost: container-b\r\ndate: {date}\r\n\
         x-encore-service: {service}\r\nx-encore-auth: {mac}\r\n"
    );
    if let Some(parent) = parent {
        request.push_str(&format!("traceparent: {parent}\r\n"));
    }
    request
}

/// The container: its services, the supervisor's signing service, and the
/// sockets of its processes.
struct Container {
    users: Recorder,
    orders: Recorder,
    /// The deployment's methods, which calls arriving are verified with.
    auth_methods: Vec<pb::ServiceAuth>,
    dir: tempfile::TempDir,
    /// The supervisor's signing service, until stopped.
    signing: Option<oneshot::Sender<()>>,
}

impl Container {
    async fn start() -> Container {
        Container::start_with(vec![keyed(1, "inbound")]).await
    }

    /// A container whose calls arriving are verified with `auth_methods`.
    async fn start_with(auth_methods: Vec<pb::ServiceAuth>) -> Container {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut container = Container {
            users: Recorder::start("users").await,
            orders: Recorder::start("orders").await,
            auth_methods,
            dir,
            signing: None,
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let clients = Clients::new();
        // This test is the program the supervisor started.
        clients.register(
            std::process::id(),
            Client {
                gateway: "edge".into(),
                service: "edge".into(),
            },
        );
        let edge_slice = slicing::for_gateway(&container.injected(), &container.addresses());
        let (server, warnings) = SigningServer::new(&edge_slice, clients);
        assert!(warnings.is_empty(), "{warnings:?}");
        let serve = server
            .bind(container.signing_socket(), async {
                let _ = stopped.await;
            })
            .unwrap();
        tokio::spawn(serve);
        container.signing = Some(stop);
        container
    }

    fn signing_socket(&self) -> PathBuf {
        self.dir.path().join("signing.sock")
    }

    fn push_socket(&self, service: &str) -> PathBuf {
        self.dir.path().join(format!("{service}.push"))
    }

    fn front_socket(&self) -> PathBuf {
        self.dir.path().join("gateway-edge.sock")
    }

    /// Stops the signing service, as a supervisor that is gone.
    fn stop_signing(&mut self) {
        let _ = self.signing.take().unwrap().send(());
        let socket = self.signing_socket();
        for _ in 0..100 {
            if !socket.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the signing service never stopped");
    }

    /// The config a deployer injects into the container.
    fn injected(&self) -> pb::RuntimeConfig {
        let sub = |rid: &str, service: &str| pb::PubSubSubscription {
            rid: rid.into(),
            push_only: true,
            service_name: service.into(),
            provider_config: Some(ProviderConfig::GcpConfig(GcpConfig {
                project_id: APP.into(),
                push_service_account: Some(PUSHER.into()),
                push_jwt_audience: Some(AUDIENCE.into()),
            })),
            ..Default::default()
        };
        let cors = pb::gateway::Cors {
            allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                allowed_origins: vec!["https://app.example.com".into()],
            }),
            ..Default::default()
        };
        pb::RuntimeConfig {
            environment: Some(pb::Environment {
                app_slug: APP.into(),
                env_name: ENV.into(),
                ..Default::default()
            }),
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways: vec![pb::Gateway {
                        rid: "gw:edge".into(),
                        encore_name: "edge".into(),
                        origins: vec!["https://edge.example.com".into()],
                        cors: Some(cors),
                        routes: vec![
                            Route {
                                path: "/users/{id}".into(),
                                methods: vec!["GET".into()],
                                service: "users".into(),
                                service_path: String::new(),
                            },
                            Route {
                                path: "/orders".into(),
                                methods: vec!["POST".into()],
                                service: "orders".into(),
                                service_path: String::new(),
                            },
                        ],

                        ..Default::default()
                    }],
                    pubsub_clusters: vec![pb::PubSubCluster {
                        subscriptions: vec![sub("sub:audit", "users"), sub("sub:own", "edge")],
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                credentials: None,
            }),
            deployment: Some(pb::Deployment {
                deploy_id: "roll_d1".into(),
                hosted_gateways: vec!["gw:edge".into()],
                hosted_services: ["users", "edge"]
                    .into_iter()
                    .map(|name| pb::HostedService {
                        name: name.into(),
                        ..Default::default()
                    })
                    .collect(),
                auth_methods: self.auth_methods.clone(),
                service_discovery: Some(pb::ServiceDiscovery {
                    services: HashMap::from([(
                        "orders".to_string(),
                        Location {
                            base_url: format!("http://{}", self.orders.addr),
                            auth_methods: vec![keyed(2, "orders")],
                        },
                    )]),
                    ..Default::default()
                }),
                observability: Some(pb::Observability {
                    telemetry: Some(pb::Telemetry {
                        check_propagation: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            encore_platform: Some(pb::EncorePlatform {
                platform_signing_keys: vec![pb::EncoreAuthKey {
                    id: PLATFORM_KEY_ID,
                    data: Some(pb::SecretData {
                        source: Some(pb::secret_data::Source::Embedded(
                            PLATFORM_KEY.as_bytes().to_vec(),
                        )),
                        ..Default::default()
                    }),
                }],
                encore_cloud: None,
            }),
        }
    }

    /// Where the supervisor put the container's processes.
    fn addresses(&self) -> Addresses {
        Addresses {
            // Not dialled: the program's own code calls through it.
            egress: Some("127.0.0.1:1".into()),
            services: [("users".to_string(), self.users.addr.to_string())].into(),
            routes: [(
                "users".to_string(),
                vec![pb::hosted_service::Route {
                    path: "/users/{id}".into(),
                    methods: vec!["GET".into()],
                    endpoint: Some(pb::Endpoint {
                        name: "Get".into(),
                        handler: String::new(),
                        body_limit: None,
                        recording: None,
                        ..Default::default()
                    }),
                }],
            )]
            .into(),
            push_sockets: ["users", "edge"]
                .into_iter()
                .map(|s| (s.to_string(), self.push_socket(s).display().to_string()))
                .collect(),
            ..Default::default()
        }
    }

    /// The program's slice, taking requests as `port` says.
    fn slice(&self, port: ProgramPort) -> pb::RuntimeConfig {
        slicing::for_gateway_program(&self.injected(), "edge", &self.addresses(), port)
    }

    /// Binds the program behind the front, which is `front`, with `specs`.
    async fn behind(&self, front: Front, specs: Vec<MiddlewareSpec>) -> Running {
        let env = ProgramEnv {
            listen: Listen::Unix(self.front_socket()),
            signing_socket: Some(self.signing_socket()),
            behind_front: true,
        };
        let program =
            Program::bind_behind(&self.slice(ProgramPort::BehindFront), &env, specs, front)
                .unwrap();
        assert_eq!(program.listen(), &env.listen);
        // The Front drains, not the program.
        assert!(program.drain_handle().is_none());
        Running::serve(program)
    }

    /// Binds the program on the external port, with `specs`, taking pushes
    /// verified with `google`'s keys.
    async fn on_the_port(
        &self,
        google: &Google,
        specs: Vec<MiddlewareSpec>,
    ) -> (Running, SocketAddr) {
        let (program, addr) = self.bound_on_the_port(google, specs);
        (Running::serve(program), addr)
    }

    /// [`Self::on_the_port`], not yet serving.
    fn bound_on_the_port(
        &self,
        google: &Google,
        specs: Vec<MiddlewareSpec>,
    ) -> (Program, SocketAddr) {
        let env = ProgramEnv {
            listen: Listen::Tcp(SocketAddr::from(([127, 0, 0, 1], 0))),
            signing_socket: Some(self.signing_socket()),
            behind_front: false,
        };
        let program = Program::bind(&self.slice(ProgramPort::External), &env, specs)
            .unwrap()
            .with_pusher(encore_pubsub_push::Pusher::with_certs(
                google.url.clone(),
                google.url.clone(),
            ));
        let Listen::Tcp(addr) = *program.listen() else {
            panic!("listening on {}", program.listen());
        };
        (program, addr)
    }
}

/// A program, serving.
struct Running {
    stop: watch::Sender<bool>,
    served: tokio::task::JoinHandle<Result<(), GatewayError>>,
}

impl Running {
    fn serve(program: Program) -> Running {
        let (stop, stopped) = watch::channel(false);
        let served = tokio::spawn(program.serve(stopped));
        Running { stop, served }
    }

    async fn stop(self) {
        self.stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(15), self.served)
            .await
            .expect("the program stops")
            .unwrap()
            .unwrap();
    }
}

/// Sends a raw HTTP/1.1 request over the front's socket at `socket`.
async fn through_front(socket: &Path, head: &str) -> String {
    let mut conn = UnixStream::connect(socket).await.unwrap();
    let request = format!("{head}connection: close\r\n\r\n");
    conn.write_all(request.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    let _ = conn.read_to_end(&mut resp).await;
    String::from_utf8_lossy(&resp).into_owned()
}

/// Sends a raw HTTP/1.1 request to `addr`.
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

fn body(resp: &str) -> &str {
    resp.split_once("\r\n\r\n").map_or("", |(_, body)| body)
}

/// A Middleware setting the Request Context field `user`.
fn authenticating(log: &Log) -> Arc<Scripted> {
    Arc::new(Scripted::new("auth", log).continuing(Continue {
        context: vec![("user".to_string(), Some(USER.to_string()))],
        ..Default::default()
    }))
}

// --- behind the front ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn behind_the_front_the_client_is_the_one_the_front_names() {
    let container = Container::start().await;
    let log = Log::default();
    let auth = authenticating(&log);
    let program = container
        .behind(
            Front::Process(std::process::id()),
            vec![auth.spec(Hooks::REQUEST, "{}")],
        )
        .await;

    // As the front passes it on: the client's address beside its own
    // forwarding headers, and call metadata a client set.
    let resp = through_front(
        &container.front_socket(),
        "GET /users/7 HTTP/1.1\r\nhost: edge.example.com\r\n\
         x-encore-client-ip: 203.0.113.9\r\nx-forwarded-for: 198.51.100.1\r\n\
         x-encore-meta-caller: api:admin.Root\r\n\
         traceparent: 00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "users");

    let seen = container.users.only();
    assert_eq!(
        header(&seen, "x-forwarded-for"),
        Some("198.51.100.1, 203.0.113.9")
    );
    assert_eq!(header(&seen, "x-forwarded-host"), Some("edge.example.com"));
    // The front's to set, and no one else's to see.
    assert_eq!(header(&seen, "x-encore-client-ip"), None, "{seen}");
    // A public request: a client names no caller, and the service is told
    // nothing is vouched for.
    assert_eq!(header(&seen, "x-encore-meta-caller"), None, "{seen}");
    assert_eq!(header(&seen, "x-encore-meta-svc-auth-method"), None);
    // The Request Context its Middleware set, and the mark saying it is.
    assert_eq!(header(&seen, "x-encore-meta-ctx-user"), Some(USER));
    let tracestate = header(&seen, "tracestate").unwrap_or_default();
    assert!(tracestate.contains("encore=rc"), "{seen}");
    // The Middleware sees the client, too.
    let viewed = auth.seen.lock().unwrap().clone();
    assert_eq!(viewed[0].client_ip, Some("203.0.113.9".parse().unwrap()));

    program.stop().await;
    assert!(
        !container.front_socket().exists(),
        "a stopped program leaves no socket behind"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_for_another_container_is_signed_by_the_signing_service() {
    let container = Container::start().await;
    let log = Log::default();
    let auth = authenticating(&log);
    let program = container
        .behind(
            Front::Process(std::process::id()),
            vec![auth.spec(Hooks::REQUEST, "{}")],
        )
        .await;

    let resp = through_front(
        &container.front_socket(),
        "POST /orders HTTP/1.1\r\nhost: edge.example.com\r\ncontent-length: 0\r\n\
         x-encore-client-ip: 203.0.113.9\r\nx-encore-meta-userid: root\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "orders");

    let seen = container.orders.only();
    // Named for the other container's edge, with its Request Context, and
    // signed with the key calls to it are signed with, which only the
    // supervisor holds.
    assert_eq!(header(&seen, "x-encore-service"), Some("orders"));
    assert_eq!(header(&seen, "x-encore-meta-ctx-user"), Some(USER));
    assert_eq!(
        header(&seen, "x-encore-meta-svc-auth-method"),
        Some("encore-auth")
    );
    let headers = headers_of(&seen);
    encore_auth(2, "orders")
        .verify(&headers, SystemTime::now())
        .unwrap_or_else(|err| panic!("{err:#}: {seen}"));
    // A forwarded request names no caller, and keeps none a client set.
    assert_eq!(header(&seen, "x-encore-meta-caller"), None, "{seen}");
    assert_eq!(header(&seen, "x-encore-meta-userid"), None, "{seen}");
    assert_eq!(header(&seen, "x-encore-client-ip"), None, "{seen}");
    // The mark is the other container's edge's to give.
    assert_eq!(header(&seen, "tracestate"), None, "{seen}");

    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_signing_service_a_request_for_another_container_is_unavailable() {
    let mut container = Container::start().await;
    let program = container
        .behind(Front::Process(std::process::id()), Vec::new())
        .await;
    container.stop_signing();

    let resp = through_front(
        &container.front_socket(),
        "POST /orders HTTP/1.1\r\nhost: edge.example.com\r\ncontent-length: 0\r\n",
    )
    .await;
    assert_eq!(status(&resp), "503", "{resp}");
    assert!(body(&resp).contains(r#""code":"unavailable""#), "{resp}");
    assert_eq!(container.orders.count(), 0);

    // Services here need no signature.
    let resp = through_front(
        &container.front_socket(),
        "GET /users/1 HTTP/1.1\r\nhost: edge.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");

    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn behind_the_front_only_the_front_is_served() {
    let container = Container::start().await;
    // A front that is not this process: every connection this test opens is
    // another process's.
    let program = container
        .behind(
            Front::Process(std::os::unix::process::parent_id()),
            Vec::new(),
        )
        .await;

    let resp = through_front(
        &container.front_socket(),
        "GET /users/7 HTTP/1.1\r\nhost: edge.example.com\r\nx-encore-client-ip: 203.0.113.9\r\n",
    )
    .await;
    assert_eq!(resp, "", "closed unanswered");
    assert_eq!(container.users.count(), 0);

    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn behind_the_front_nothing_but_the_gateways_requests_is_served() {
    let container = Container::start().await;
    let program = container
        .behind(Front::Process(std::process::id()), Vec::new())
        .await;
    let front = container.front_socket();

    // Healthz is the front's, so it is routed as any path is.
    let resp = through_front(
        &front,
        "GET /__encore/healthz HTTP/1.1\r\nhost: edge.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "404", "{resp}");

    // A call naming a service is not one from another container: the front
    // verified those. It is a public request, and routed as one.
    let call = signed(
        1,
        "inbound",
        &[
            ("x-encore-service", "users"),
            ("x-encore-meta-caller", "api:billing.charge"),
        ],
    );
    let resp = through_front(
        &front,
        &format!("GET /users/3 HTTP/1.1\r\nhost: edge.example.com\r\n{call}"),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let seen = container.users.only();
    assert_eq!(header(&seen, "x-encore-meta-caller"), None, "{seen}");
    assert_eq!(
        header(&seen, "x-encore-meta-svc-auth-method"),
        None,
        "{seen}"
    );

    // Its gateway serves whatever host the front picked it by.
    container.users.clear();
    let resp = through_front(&front, "GET /users/4 HTTP/1.1\r\nhost: other.example\r\n").await;
    assert_eq!(status(&resp), "200", "{resp}");

    program.stop().await;
}

// --- on the external port ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_healthz_probes_the_services_beside_the_program() {
    let container = Container::start().await;
    let google = Google::start().await;
    let (program, addr) = container.on_the_port(&google, Vec::new()).await;

    let resp = send(addr, "GET /__encore/healthz HTTP/1.1\r\nhost: anything\r\n").await;
    assert_eq!(status(&resp), "200", "{resp}");
    let details: serde_json::Value = serde_json::from_str(body(&resp)).unwrap();
    // Not its own service, which is the program answering.
    assert_eq!(
        details["details"]["services"],
        serde_json::json!({"users": true})
    );
    assert_eq!(details["details"]["deploy_id"], "d1");

    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_a_draining_program_fails_healthz_and_still_serves() {
    let container = Container::start().await;
    let google = Google::start().await;
    let (program, addr) = container.bound_on_the_port(&google, Vec::new());
    let drain = program
        .drain_handle()
        .expect("a program owning the port drains");
    let program = Running::serve(program);

    drain.start();
    // Load balancers see it going, and the requests still sent its way are
    // served.
    let resp = send(addr, "GET /__encore/healthz HTTP/1.1\r\nhost: anything\r\n").await;
    assert_eq!(status(&resp), "503", "{resp}");
    let resp = send(addr, "GET /users/7 HTTP/1.1\r\nhost: edge.example.com\r\n").await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(container.users.count(), 1);

    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_a_call_from_another_container_is_verified_by_the_signing_service() {
    let container = Container::start().await;
    let google = Google::start().await;
    let (program, addr) = container.on_the_port(&google, Vec::new()).await;

    let call = signed(
        1,
        "inbound",
        &[
            ("x-encore-service", "users"),
            ("x-encore-meta-caller", "api:billing.charge"),
            ("x-encore-meta-callee", "users.get"),
        ],
    );
    let resp = send(
        addr,
        &format!("GET /users/9 HTTP/1.1\r\nhost: container-b\r\n{call}"),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let seen = container.users.only();
    // Verified: the caller it names reaches the service, marked verified,
    // without the signature, and with the mark of a request handed it.
    assert_eq!(
        header(&seen, "x-encore-meta-caller"),
        Some("api:billing.charge")
    );
    assert_eq!(header(&seen, "x-encore-meta-svc-auth-method"), Some("noop"));
    assert_eq!(header(&seen, "x-encore-meta-svc-auth"), None, "{seen}");
    assert!(
        header(&seen, "tracestate").is_some_and(|t| t.contains("encore=r")),
        "{seen}"
    );

    // Signed with a key the deployment does not accept: refused.
    let forged = signed(
        1,
        "forged",
        &[
            ("x-encore-service", "users"),
            ("x-encore-meta-caller", "api:admin.root"),
        ],
    );
    let resp = send(
        addr,
        &format!("GET /users/9 HTTP/1.1\r\nhost: container-b\r\n{forged}"),
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(container.users.count(), 1);

    program.stop().await;
}

/// A program on the port serves its gateway's public, so under `noop`
/// nothing vouches for a call that is not signed (ADR 0007): it is a public
/// request, reaching only what the gateway routes, as no caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_under_noop_an_unsigned_call_is_a_public_request() {
    let noop = pb::ServiceAuth {
        auth_method: Some(AuthMethod::Noop(NoopAuth {})),
    };
    let container = Container::start_with(vec![noop]).await;
    let google = Google::start().await;
    let (program, addr) = container.on_the_port(&google, Vec::new()).await;

    let call = "x-encore-service: users\r\nx-encore-meta-caller: api:billing.charge\r\n\
                x-encore-meta-svc-auth-method: noop\r\n";
    // `users`' endpoints beyond `/users/{id}` are on no route: neither at
    // the container's own host nor at the gateway's is one reached.
    for (host, want) in [("container-b", "421"), ("edge.example.com", "404")] {
        let resp = send(
            addr,
            &format!(
                "POST /internal/purge HTTP/1.1\r\nhost: {host}\r\ncontent-length: 0\r\n{call}"
            ),
        )
        .await;
        assert_eq!(status(&resp), want, "{host}: {resp}");
    }
    assert_eq!(container.users.count(), 0);

    let resp = send(
        addr,
        &format!("GET /users/9 HTTP/1.1\r\nhost: edge.example.com\r\n{call}"),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let seen = container.users.only();
    assert_eq!(header(&seen, "x-encore-meta-caller"), None, "{seen}");

    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_a_call_cannot_be_verified_without_the_signing_service() {
    let mut container = Container::start().await;
    let google = Google::start().await;
    let (program, addr) = container.on_the_port(&google, Vec::new()).await;
    container.stop_signing();

    let call = signed(
        1,
        "inbound",
        &[
            ("x-encore-service", "users"),
            ("x-encore-meta-caller", "api:billing.charge"),
        ],
    );
    let resp = send(
        addr,
        &format!("GET /users/9 HTTP/1.1\r\nhost: container-b\r\n{call}"),
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(container.users.count(), 0);

    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_a_request_from_the_platform_is_verified_by_the_signing_service() {
    let container = Container::start().await;
    // The supervisor's signing service holds the platform's keys; the
    // program, none.
    assert_eq!(container.slice(ProgramPort::External).encore_platform, None);
    let google = Google::start().await;
    let (program, addr) = container.on_the_port(&google, Vec::new()).await;

    let request = from_platform("POST", "/internal/cleanup", "users");
    let resp = send(addr, &request).await;
    assert_eq!(status(&resp), "200", "{resp}");
    // As the edge hands it a service: from the platform, marked verified,
    // without the platform's MAC.
    let seen = container.users.only();
    assert_eq!(
        header(&seen, "x-encore-meta-caller"),
        Some("encore:platform")
    );
    assert_eq!(header(&seen, "x-encore-meta-svc-auth-method"), Some("noop"));
    assert_eq!(header(&seen, "x-encore-auth"), None, "{seen}");

    // Sent to a path the platform did not sign: refused.
    let elsewhere = request.replacen("/internal/cleanup", "/internal/purge", 1);
    let resp = send(addr, &elsewhere).await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(container.users.count(), 1);

    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_platform_force_requires_true_header() {
    let container = Container::start().await;
    for ratio in [0.0, 1.0] {
        let mut cfg = container.slice(ProgramPort::External);
        assert_eq!(cfg.encore_platform, None);
        cfg.deployment
            .as_mut()
            .unwrap()
            .observability
            .as_mut()
            .unwrap()
            .tracing = vec![pb::TracingProvider {
            sampling_config: encore_runtimecfg::sampling::Head {
                ratio: Some(ratio),
                rules: Vec::new(),
            }
            .to_rules(),
            ..Default::default()
        }];
        let env = ProgramEnv {
            listen: Listen::Tcp(SocketAddr::from(([127, 0, 0, 1], 0))),
            signing_socket: Some(container.signing_socket()),
            behind_front: false,
        };
        let program = Program::bind(&cfg, &env, Vec::new()).unwrap();
        let Listen::Tcp(addr) = *program.listen() else {
            panic!("expected TCP listener");
        };
        let program = Running::serve(program);
        for (parent_flags, normal) in [
            (None, if ratio == 1.0 { "01" } else { "00" }),
            (Some("malformed"), if ratio == 1.0 { "01" } else { "00" }),
            (Some("00"), "00"),
            (Some("01"), "01"),
        ] {
            let parent = parent_flags.map(|flags| {
                if flags == "malformed" {
                    flags.to_string()
                } else {
                    format!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-{flags}")
                }
            });
            let request = from_platform_with_traceparent(
                "POST",
                "/internal/cleanup",
                "users",
                parent.as_deref(),
            );
            for trigger in [None, Some("scheduled"), Some("manual")] {
                for (force, expected) in [
                    (None, normal),
                    (Some("true"), "01"),
                    (Some("false"), normal),
                    (Some("True"), normal),
                ] {
                    container.users.clear();
                    let cron = trigger
                        .map(|t| format!("x-encore-cron-trigger: {t}\r\n"))
                        .unwrap_or_default();
                    let force_header = force
                        .map(|v| format!("x-encore-force-trace-sample: {v}\r\n"))
                        .unwrap_or_default();
                    let resp = send(
                        addr,
                        &format!("{request}{cron}{force_header}tracestate: vendor=abc\r\n"),
                    )
                    .await;
                    assert_eq!(status(&resp), "200", "{resp}");
                    let seen = container.users.only();
                    let outgoing = header(&seen, "traceparent").unwrap();
                    assert!(
                        outgoing.ends_with(expected),
                        "ratio={ratio} parent={parent_flags:?} trigger={trigger:?} force={force:?}: {seen}"
                    );
                    assert_eq!(header(&resp, "x-encore-trace-id"), Some(&outgoing[3..35]));
                    if matches!(parent_flags, Some("00" | "01")) {
                        assert_eq!(&outgoing[3..35], "0af7651916cd43dd8448eb211c80319c");
                        assert_ne!(&outgoing[36..52], "b7ad6b7169203331");
                        assert_eq!(header(&seen, "tracestate"), Some("encore=r,vendor=abc"));
                    } else {
                        assert_eq!(header(&seen, "tracestate"), Some("encore=r"));
                    }
                    assert_eq!(
                        header(&seen, "x-encore-meta-caller"),
                        Some("encore:platform")
                    );
                    assert_eq!(header(&seen, "x-encore-auth"), None);
                    assert_eq!(header(&seen, "x-encore-cron-trigger"), trigger);
                }
            }
        }
        container.users.clear();
        let request = from_platform("POST", "/internal/cleanup", "users");
        let resp = send(
            addr,
            &format!(
                "{}x-encore-force-trace-sample: true\r\n",
                request.replace("POST /internal/cleanup", "GET /internal/cleanup")
            ),
        )
        .await;
        assert_eq!(status(&resp), "401", "{resp}");
        assert_eq!(container.users.count(), 0);
        program.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_a_request_from_the_platform_cannot_be_verified_without_the_signing_service() {
    let mut container = Container::start().await;
    let google = Google::start().await;
    let (program, addr) = container.on_the_port(&google, Vec::new()).await;
    container.stop_signing();

    let resp = send(addr, &from_platform("POST", "/internal/cleanup", "users")).await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(container.users.count(), 0);

    program.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_a_client_is_who_connected_whatever_it_says() {
    let container = Container::start().await;
    let google = Google::start().await;
    let log = Log::default();
    let auth = authenticating(&log);
    let (program, addr) = container
        .on_the_port(&google, vec![auth.spec(Hooks::REQUEST, "{}")])
        .await;

    let resp = send(
        addr,
        "GET /users/7 HTTP/1.1\r\nhost: edge.example.com\r\nx-encore-client-ip: 203.0.113.9\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let seen = container.users.only();
    assert_eq!(header(&seen, "x-forwarded-for"), Some("127.0.0.1"));
    assert_eq!(header(&seen, "x-encore-client-ip"), None, "{seen}");
    assert_eq!(header(&seen, "x-encore-meta-ctx-user"), Some(USER));
    let viewed = auth.seen.lock().unwrap().clone();
    assert_eq!(viewed[0].client_ip, Some("127.0.0.1".parse().unwrap()));

    // As the container's one gateway, it answers only for its hosts.
    let resp = send(addr, "GET /users/7 HTTP/1.1\r\nhost: other.example\r\n").await;
    assert_eq!(status(&resp), "421", "{resp}");

    program.stop().await;
}

/// A push of one message to `rid`, as GCP sends it, with `token`.
async fn push(addr: SocketAddr, rid: &str, token: &str) -> String {
    let request = format!(
        "POST /__encore/pubsub/push/{rid} HTTP/1.1\r\nhost: container\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n\
         authorization: Bearer {token}\r\nconnection: close\r\n\r\n{BODY}",
        BODY.len()
    );
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(request.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    conn.read_to_end(&mut resp).await.unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_the_port_pushes_reach_the_processes_of_their_services() {
    let container = Container::start().await;
    let google = Google::start().await;
    let users = Process::start(&container.push_socket("users"), None);
    let own = Process::start(&container.push_socket("edge"), None);
    let (program, addr) = container.on_the_port(&google, Vec::new()).await;
    let token = google.token(PUSHER, AUDIENCE);

    let resp = push(addr, "sub:audit", &token).await;
    assert_eq!(status(&resp), "204", "{resp}");
    assert_eq!(users.seen().len(), 1);
    // The program's own service takes its pushes on its own socket.
    let resp = push(addr, "sub:own", &token).await;
    assert_eq!(status(&resp), "204", "{resp}");
    assert_eq!(own.seen().len(), 1);
    assert_eq!(own.seen()[0].subscription_rid, "sub:own");
    assert_eq!(container.users.count(), 0);

    program.stop().await;
}

// --- with the front ---

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grpc_call_reaches_a_service_through_the_front_and_the_program() {
    let container = Container::start().await;
    let program = container
        .behind(Front::Process(std::process::id()), Vec::new())
        .await;
    // The supervisor's edge, the program's front, as it is planned for a
    // container with several gateways.
    let edge_slice = slicing::for_gateway(&container.injected(), &container.addresses());
    let (front, _) = ContainerGateway::new(&edge_slice);
    let front = front
        .with_program("edge", container.front_socket())
        .unwrap();
    let external = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = external.local_addr().unwrap();
    let (stop, stopped) = watch::channel(false);
    let served = tokio::spawn(front.serve_listeners(Some(external), None, stopped));

    // Cleartext HTTP/2 with prior knowledge, as a gRPC client speaks it,
    // claiming to be someone it is not.
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut client, conn) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(conn);
    let req = http::Request::builder()
        .method("GET")
        .uri("http://edge.example.com/users/7")
        .header("x-encore-client-ip", "203.0.113.9")
        .body(())
        .unwrap();
    let (resp, _) = client.send_request(req, true).unwrap();
    let resp = resp.await.unwrap();
    assert_eq!(resp.status(), 200);
    let data = resp.into_body().data().await.unwrap().unwrap();
    assert_eq!(&data[..], b"users");

    // HTTP/2 end to end, and the client the front saw.
    let seen = container.users.only();
    assert!(seen.starts_with("GET /users/7 HTTP/2.0"), "{seen}");
    assert_eq!(
        header(&seen, "x-forwarded-for"),
        Some("127.0.0.1"),
        "{seen}"
    );
    assert_eq!(header(&seen, "x-encore-client-ip"), None, "{seen}");
    assert!(!seen.contains("203.0.113.9"), "{seen}");

    stop.send(true).unwrap();
    served.await.unwrap().unwrap();
    program.stop().await;
}
