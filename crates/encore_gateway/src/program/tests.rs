use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pb::service_discovery::Location;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::Route;
use crate::middleware::testing::{Log, Scripted, set};
use crate::middleware::{Continue, Hooks};

fn env(listen: &str) -> ProgramEnv {
    ProgramEnv {
        listen: listen.parse().unwrap(),
        signing_socket: None,
        behind_front: false,
    }
}

/// The slice of a program hosting the gateway `edge`, routing `GET
/// /users/{id}` to `users`, with each of `services` at its base URL.
fn slice(hosted: &[&str], services: &[(&str, &str)]) -> pb::RuntimeConfig {
    let gateway = pb::Gateway {
        rid: "gw:edge".to_string(),
        encore_name: "edge".to_string(),
        routes: vec![Route {
            path: "/users/{id}".to_string(),
            methods: vec!["GET".to_string()],
            service: "users".to_string(),
            service_path: String::new(),
        }],
        ..Default::default()
    };
    let services: HashMap<String, Location> = services
        .iter()
        .map(|(name, url)| {
            (
                name.to_string(),
                Location {
                    base_url: url.to_string(),
                    auth_methods: Vec::new(),
                },
            )
        })
        .collect();
    pb::RuntimeConfig {
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                gateways: vec![gateway],
                ..Default::default()
            }),
            credentials: None,
        }),
        deployment: Some(pb::Deployment {
            hosted_gateways: hosted.iter().map(|h| h.to_string()).collect(),
            service_discovery: Some(pb::ServiceDiscovery {
                services,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn the_environment_says_where_to_listen() {
    let lookup = |vars: &'static [(&'static str, &'static str)]| {
        ProgramEnv::from_lookup(move |key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        })
    };
    assert_eq!(
        lookup(&[(LISTEN_ENV, "tcp:127.0.0.1:4000")]).unwrap(),
        ProgramEnv {
            listen: Listen::Tcp(SocketAddr::from(([127, 0, 0, 1], 4000))),
            signing_socket: None,
            behind_front: false,
        }
    );
    assert_eq!(
        lookup(&[
            (LISTEN_ENV, "unix:/run/encore/edge.sock"),
            (SIGNING_SOCKET_ENV, "/run/encore/signing.sock"),
            (BEHIND_FRONT_ENV, "1"),
        ])
        .unwrap(),
        ProgramEnv {
            listen: Listen::Unix(PathBuf::from("/run/encore/edge.sock")),
            signing_socket: Some(PathBuf::from("/run/encore/signing.sock")),
            behind_front: true,
        }
    );
    // A name resolves.
    assert!(matches!(
        lookup(&[(LISTEN_ENV, "tcp:localhost:4000")]).unwrap().listen,
        Listen::Tcp(addr) if addr.port() == 4000
    ));

    assert!(matches!(lookup(&[]), Err(ProgramError::NoListen)));
    // Empty is unset.
    assert!(matches!(
        lookup(&[(LISTEN_ENV, "")]),
        Err(ProgramError::NoListen)
    ));
    for listen in ["127.0.0.1:4000", "tcp:", "tcp:nowhere", "unix:", "http://x"] {
        let vars: &'static [(&'static str, &'static str)] =
            Box::leak(Box::new([(LISTEN_ENV, listen)]));
        assert!(
            matches!(lookup(vars), Err(ProgramError::InvalidListen(_))),
            "{listen}"
        );
    }
    assert!(matches!(
        lookup(&[
            (LISTEN_ENV, "tcp:127.0.0.1:4000"),
            (BEHIND_FRONT_ENV, "yes")
        ]),
        Err(ProgramError::InvalidBehindFront(_))
    ));
}

#[test]
fn a_program_owning_the_port_drains_for_kubernetes_grace_period_at_most() {
    assert_eq!(drain_budget_of(Some("45")), Duration::from_secs(45));
    assert_eq!(drain_budget_of(None), DEFAULT_DRAIN_BUDGET);
    assert_eq!(drain_budget_of(Some("soon")), DEFAULT_DRAIN_BUDGET);
}

#[test]
fn a_program_serves_the_one_gateway_its_slice_hosts() {
    let services = [("users", "http://127.0.0.1:9400/users")];
    assert_eq!(
        hosted_gateway(&slice(&["edge"], &services))
            .unwrap()
            .encore_name,
        "edge"
    );
    // Hosted gateways may be named by rid.
    assert_eq!(
        hosted_gateway(&slice(&["gw:edge"], &services))
            .unwrap()
            .encore_name,
        "edge"
    );
    assert!(matches!(
        hosted_gateway(&slice(&[], &services)),
        Err(ProgramError::NoGateway)
    ));
    assert!(matches!(
        hosted_gateway(&slice(&["edge", "api"], &services)),
        Err(ProgramError::SeveralGateways(names)) if names == "edge, api"
    ));
    assert!(matches!(
        hosted_gateway(&slice(&["api"], &services)),
        Err(ProgramError::UnknownGateway(name)) if name == "api"
    ));
}

#[test]
fn locally_every_service_is_behind_the_runtime_proxy() {
    let upstream = local_upstream(&slice(
        &["edge"],
        &[
            ("users", "http://127.0.0.1:9400/users"),
            ("billing", "http://127.0.0.1:9400/billing"),
        ],
    ))
    .unwrap();
    assert_eq!(upstream.addr, SocketAddr::from(([127, 0, 0, 1], 9400)));
    assert_eq!(upstream.host.as_deref(), Some("127.0.0.1"));
    assert!(!upstream.tls);

    // Services in other places are container mode's.
    let err = local_upstream(&slice(
        &["edge"],
        &[
            ("users", "http://127.0.0.1:9400/users"),
            ("billing", "http://billing.internal:8080"),
        ],
    ))
    .unwrap_err();
    assert!(matches!(err, ProgramError::SeveralProxies { .. }), "{err}");
    assert!(matches!(
        local_upstream(&slice(&["edge"], &[])),
        Err(ProgramError::NoServices)
    ));
    assert!(matches!(
        local_upstream(&slice(&["edge"], &[("users", "ftp://x")])),
        Err(ProgramError::InvalidServiceUrl { .. })
    ));
}

#[tokio::test]
async fn behind_the_front_and_only_there_a_program_listens_on_a_unix_socket() {
    let cfg = slice(&["edge"], &[("users", "http://127.0.0.1:9400/users")]);
    let refused = |env: ProgramEnv| {
        Program::bind(&cfg, &env, Vec::new())
            .err()
            .expect("an error")
    };
    let err = refused(env("unix:/tmp/edge.sock"));
    assert!(
        matches!(err, GatewayError::Program(ProgramError::FrontListen { .. })),
        "{err}"
    );
    let err = refused(ProgramEnv {
        behind_front: true,
        ..env("tcp:127.0.0.1:0")
    });
    assert!(
        matches!(err, GatewayError::Program(ProgramError::FrontListen { .. })),
        "{err}"
    );
    // Behind the front is in a container, whose supervisor signs.
    let err = refused(ProgramEnv {
        behind_front: true,
        ..env("unix:/tmp/edge.sock")
    });
    assert!(
        matches!(err, GatewayError::Program(ProgramError::NoSigningService)),
        "{err}"
    );
}

#[test]
fn binding_needs_a_runtime() {
    let cfg = slice(&["edge"], &[("users", "http://127.0.0.1:9400/users")]);
    let err = Program::bind(&cfg, &env("tcp:127.0.0.1:0"), Vec::new())
        .err()
        .expect("an error");
    assert!(
        matches!(err, GatewayError::Program(ProgramError::NoRuntime(_))),
        "{err}"
    );
}

/// An upstream recording the head of each request it is sent, answering
/// `200 upstream`.
async fn recording_upstream(seen: Arc<Mutex<Vec<String>>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_lowercase());
                let resp =
                    "HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\nupstream";
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

async fn request(addr: SocketAddr, head: &str) -> String {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(head.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    conn.read_to_end(&mut resp).await.unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_serves_its_gateway_with_its_middleware() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let proxy = recording_upstream(seen.clone()).await;
    let cfg = slice(
        &["edge"],
        &[
            ("users", &format!("http://{proxy}/users")),
            ("billing", &format!("http://{proxy}/billing")),
        ],
    );
    let log = Log::default();
    let auth = Arc::new(Scripted::new("auth", &log).continuing(Continue {
        header_edits: vec![set("x-user", "42")],
        ..Default::default()
    }));
    let specs = vec![auth.spec(
        Hooks::REQUEST | Hooks::COMPLETE,
        r#"{"headers": ["authorization"]}"#,
    )];

    let program = Program::bind(&cfg, &env("tcp:127.0.0.1:0"), specs).unwrap();
    assert_eq!(program.name(), "edge");
    let Listen::Tcp(addr) = *program.listen() else {
        panic!("listening on {}", program.listen());
    };
    assert_ne!(addr.port(), 0);
    // Locally there is no load balancer to drain from.
    assert!(program.drain_handle().is_none());
    let (stop, stopped) = watch::channel(false);
    let served = tokio::spawn(program.serve(stopped));

    // Listening once bound, before it serves.
    let resp = request(
        addr,
        "GET /users/7 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer t\r\n\
         connection: close\r\n\r\n",
    )
    .await;
    assert!(resp.contains("200"), "{resp}");
    assert!(resp.ends_with("upstream"), "{resp}");

    let forwarded = seen.lock().unwrap().clone();
    assert_eq!(forwarded.len(), 1, "{forwarded:?}");
    assert!(forwarded[0].starts_with("get /users/7 "), "{forwarded:?}");
    assert!(
        forwarded[0].contains("x-encore-service: users"),
        "{forwarded:?}"
    );
    assert!(forwarded[0].contains("x-user: 42"), "{forwarded:?}");

    let viewed = auth.seen.lock().unwrap().clone();
    assert_eq!(viewed.len(), 1);
    assert_eq!(viewed[0].gateway, "edge");
    assert_eq!(viewed[0].service, "users");
    assert_eq!(
        viewed[0].headers,
        [("authorization".to_string(), "Bearer t".to_string())]
    );
    let done = auth.completed(1).await;
    assert_eq!(done[0].status, 200);

    // An unrouted path never reaches the proxy or the Middleware.
    let resp = request(
        addr,
        "GET /billing HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(resp.contains("404"), "{resp}");
    assert_eq!(seen.lock().unwrap().len(), 1);

    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(15), served)
        .await
        .expect("the program stops")
        .unwrap()
        .unwrap();
    assert!(log.lock().unwrap().contains(&"auth:finish".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn locally_a_program_logs_no_line_per_request() {
    let logs = crate::tests::captured_logs();
    let proxy = recording_upstream(Arc::new(Mutex::new(Vec::new()))).await;
    let cfg = slice(&["edge"], &[("users", &format!("http://{proxy}/users"))]);
    let log = Log::default();
    let billing = Arc::new(Scripted::new("billing", &log));
    let specs = vec![billing.spec(Hooks::COMPLETE, "{}")];
    let program = Program::bind(&cfg, &env("tcp:127.0.0.1:0"), specs).unwrap();
    let Listen::Tcp(addr) = *program.listen() else {
        panic!("listening on {}", program.listen());
    };
    let (stop, stopped) = watch::channel(false);
    let served = tokio::spawn(program.serve(stopped));

    let resp = request(
        addr,
        "GET /users/quietly HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(resp.contains("200"), "{resp}");
    // Its `complete` hook is called after the line would have been logged.
    billing.completed(1).await;
    let text = String::from_utf8_lossy(&logs.lock().unwrap()).into_owned();
    let about = |what: &str| {
        text.lines()
            .any(|l| l.contains(what) && l.contains("path=/users/quietly"))
    };
    assert!(about("starting request"), "its lines are captured:\n{text}");
    assert!(!about("request completed"), "{text}");

    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(15), served)
        .await
        .expect("the program stops")
        .unwrap()
        .unwrap();
}

mod container;
