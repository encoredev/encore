//! The external listener as the front of a gateway program (build ADR 0007):
//! the `edge` gateway is served by a fake program on a unix socket, recording
//! what it is passed, beside the setup's `api` gateway, served inline.

use std::path::PathBuf;

use bytes::Bytes;
use tokio::net::UnixListener;

use super::*;
use crate::CLIENT_IP_HEADER;

/// A gateway program: records each request head it is passed, as sent, and
/// answers `200 program`, over HTTP/1.1 or, to a client speaking it,
/// HTTP/2.
struct Program {
    socket: PathBuf,
    seen: Arc<Mutex<Vec<String>>>,
    accepting: JoinHandle<()>,
}

impl Program {
    async fn start(dir: &std::path::Path) -> Program {
        let socket = dir.join("edge.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let accepting = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(answer(stream, Arc::clone(&log)));
            }
        });
        Program {
            socket,
            seen,
            accepting,
        }
    }

    /// Stops taking connections, as a program that has exited does.
    fn stop(&self) {
        self.accepting.abort();
        let _ = std::fs::remove_file(&self.socket);
    }

    /// The single request head it was passed, lowercased for matching.
    fn only(&self) -> String {
        let seen = self.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "expected one request, got {seen:?}");
        seen[0].to_lowercase()
    }
}

/// Answers the connection `stream`: HTTP/2 if it opens with the HTTP/2
/// preface, else HTTP/1.1.
async fn answer(mut stream: tokio::net::UnixStream, log: Arc<Mutex<Vec<String>>>) {
    const PREFACE: &[u8] = b"PRI * HTTP/2.0";
    let mut peek = vec![0u8; 8192];
    let n = stream.read(&mut peek).await.unwrap_or(0);
    if n == 0 {
        return;
    }
    let read = Bytes::copy_from_slice(&peek[..n]);
    if !read.starts_with(PREFACE) {
        log.lock()
            .unwrap()
            .push(String::from_utf8_lossy(&read).into_owned());
        let resp = "HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\nprogram";
        let _ = stream.write_all(resp.as_bytes()).await;
        return;
    }
    let Ok(mut conn) = h2::server::handshake(Replayed { read, stream }).await else {
        return;
    };
    while let Some(Ok((req, mut respond))) = conn.accept().await {
        let mut head = format!(
            "{} {} {:?}\r\n:authority: {}\r\n",
            req.method(),
            req.uri().path(),
            req.version(),
            req.uri().authority().map_or("", |a| a.as_str())
        );
        for (name, value) in req.headers() {
            head.push_str(&format!("{name}: {}\r\n", value.to_str().unwrap_or("")));
        }
        log.lock().unwrap().push(head);
        let resp = http::Response::builder().status(200).body(()).unwrap();
        if let Ok(mut body) = respond.send_response(resp, false) {
            let _ = body.send_data(Bytes::from_static(b"program"), true);
        }
    }
}

/// A stream whose first bytes, already read, are read again.
struct Replayed {
    read: Bytes,
    stream: tokio::net::UnixStream,
}

impl tokio::io::AsyncRead for Replayed {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if !self.read.is_empty() {
            let n = self.read.len().min(buf.remaining());
            let chunk = self.read.split_to(n);
            buf.put_slice(&chunk);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for Replayed {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// The setup's slice, also hosting `edge` for `edge.example.com`, a gateway
/// with code that exposes `users` and lets `https://app.example.com` in.
fn with_edge(setup: &Setup) -> pb::RuntimeConfig {
    let mut slice = setup.slice();
    let resources = slice.infra.as_mut().unwrap().resources.as_mut().unwrap();
    let mut edge = resources.gateways[0].clone();
    edge.rid = "gw:edge".into();
    edge.encore_name = "edge".into();
    edge.origins = vec!["https://edge.example.com".into()];
    edge.routes = vec![route("/users/{id}", "GET", "users")];
    resources.gateways.push(edge);
    let deployment = slice.deployment.as_mut().unwrap();
    deployment.hosted_gateways.push("gw:edge".into());
    slice
}

/// Serves the setup with `edge` served as `serve` says, returning the
/// running gateway.
async fn front(
    setup: &Setup,
    serve: impl FnOnce(ContainerGateway) -> Result<ContainerGateway, GatewayError>,
) -> Running {
    let (recording, spans) = edge_testing::tracer(1.0);
    let (gateway, _) = ContainerGateway::new(&with_edge(setup));
    let gateway = serve(gateway.with_telemetry(recording)).unwrap();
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

const FORGED: &str = "x-encore-client-ip: 203.0.113.9\r\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_programs_request_is_passed_to_it_as_it_came() {
    let setup = Setup::new().await;
    let dir = tempfile::tempdir().unwrap();
    let program = Program::start(dir.path()).await;
    let gw = front(&setup, |gw| gw.with_program("edge", &program.socket)).await;

    let resp = send(
        gw.external,
        &format!(
            "GET /users/42?full=1 HTTP/1.1\r\nhost: Edge.example.com:8080\r\n\
             origin: https://app.example.com\r\n\
             x-encore-meta-caller: api:admin.Root\r\n{FORGED}"
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "program", "{resp}");
    // CORS is the program's to apply.
    assert!(
        !resp.to_lowercase().contains("access-control-allow-origin"),
        "{resp}"
    );

    let head = program.only();
    assert!(head.starts_with("get /users/42?full=1 "), "{head}");
    assert!(head.contains("host: edge.example.com:8080"), "{head}");
    // What the program's own gateway judges is passed on untouched...
    assert!(
        head.contains("x-encore-meta-caller: api:admin.root"),
        "{head}"
    );
    assert!(head.contains("origin: https://app.example.com"), "{head}");
    assert!(!head.contains("x-forwarded-for"), "{head}");
    // ...but for who sent it, which only the front knows.
    assert!(
        head.contains(&format!("{CLIENT_IP_HEADER}: 127.0.0.1\r\n")),
        "{head}"
    );
    assert!(!head.contains("203.0.113.9"), "{head}");

    // The front routes nothing, and records nothing: the program does.
    assert_eq!(setup.users.count(), 0);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gw.spans.spans().is_empty(), "{:?}", gw.spans.spans());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_from_the_platform_stays_at_the_front() {
    let setup = Setup::new().await;
    let dir = tempfile::tempdir().unwrap();
    let program = Program::start(dir.path()).await;
    let gw = front(&setup, |gw| gw.with_program("edge", &program.socket)).await;

    // For a host the program serves: verified here, before any gateway is
    // picked by host, and sent to its service, as anywhere.
    let request = from_platform("POST", "/internal/cleanup", Some("users"))
        .replace("myenv-myapp.encr.app", "edge.example.com");
    let resp = send(gw.external, &request).await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "users", "{resp}");
    let head = setup.users.only();
    assert!(
        head.contains("x-encore-meta-caller: encore:platform"),
        "{head}"
    );
    assert!(program.seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_other_gateways_are_served_here_without_the_clients_claim() {
    let setup = Setup::new().await;
    let dir = tempfile::tempdir().unwrap();
    let program = Program::start(dir.path()).await;
    let gw = front(&setup, |gw| gw.with_program("edge", &program.socket)).await;

    let resp = send(
        gw.external,
        &format!("GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n{FORGED}"),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(resp.ends_with("users"), "{resp}");
    let head = setup.users.only();
    assert!(!head.contains(CLIENT_IP_HEADER), "{head}");
    assert!(program.seen.lock().unwrap().is_empty());
    edge_spans(&gw, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_cannot_be_reached_is_unavailable() {
    let setup = Setup::new().await;
    let dir = tempfile::tempdir().unwrap();
    let program = Program::start(dir.path()).await;
    let gw = front(&setup, |gw| gw.with_program("edge", &program.socket)).await;
    program.stop();

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: edge.example.com\r\n\
         origin: https://app.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "503", "{resp}");
    assert_eq!(
        body(&resp),
        error("unavailable", "the gateway is starting or unavailable")
    );
    assert!(
        !resp.to_lowercase().contains("access-control-allow-origin"),
        "{resp}"
    );

    // The other gateways are served still.
    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_whose_program_runs_elsewhere_is_never_served_here() {
    let setup = Setup::new().await;
    let gw = front(&setup, |gw| gw.with_missing_program("edge")).await;

    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: edge.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "503", "{resp}");
    assert_eq!(
        body(&resp),
        error("unavailable", "the gateway is starting or unavailable")
    );
    assert_eq!(setup.users.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_hosted_gateway_has_a_program() {
    let setup = Setup::new().await;
    let (gateway, _) = ContainerGateway::new(&with_edge(&setup));
    let err = gateway
        .with_program("ghost", "/tmp/ghost.sock")
        .err()
        .expect("no gateway named ghost is hosted");
    assert!(matches!(err, GatewayError::UnknownGateway(name) if name == "ghost"));
}

/// A browser's gRPC-Web call is bridged here, at the gateway it reaches: the
/// program, its Middleware among it, gets a gRPC call, over HTTP/2 although
/// it came over HTTP/1.1 (ADR 0011).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grpc_web_call_reaches_the_program_as_grpc() {
    let setup = Setup::new().await;
    let dir = tempfile::tempdir().unwrap();
    let program = Program::start(dir.path()).await;
    let gw = front(&setup, |gw| gw.with_program("edge", &program.socket)).await;

    let mut conn = TcpStream::connect(gw.external).await.unwrap();
    conn.write_all(
        b"POST /greet.v1.Greeter/Greet HTTP/1.1\r\nhost: edge.example.com\r\n\
          content-type: application/grpc-web+proto\r\ncontent-length: 5\r\n\
          connection: close\r\n\r\n\0\0\0\0\0",
    )
    .await
    .unwrap();
    let mut resp = Vec::new();
    conn.read_to_end(&mut resp).await.unwrap();
    let resp = String::from_utf8_lossy(&resp);
    assert_eq!(status(&resp), "200", "{resp}");

    let head = program.only();
    assert!(
        head.starts_with("post /greet.v1.greeter/greet http/2.0"),
        "{head}"
    );
    assert!(
        head.contains("content-type: application/grpc+proto\r\n"),
        "{head}"
    );
    assert!(head.contains("te: trailers\r\n"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http2_reaches_the_program_as_http2() {
    let setup = Setup::new().await;
    let dir = tempfile::tempdir().unwrap();
    let program = Program::start(dir.path()).await;
    let gw = front(&setup, |gw| gw.with_program("edge", &program.socket)).await;

    // Cleartext HTTP/2 with prior knowledge, as a gRPC client speaks it.
    let tcp = TcpStream::connect(gw.external).await.unwrap();
    let (mut client, conn) = h2::client::handshake(tcp).await.unwrap();
    tokio::spawn(conn);
    let req = http::Request::builder()
        .method("GET")
        .uri("http://edge.example.com/users/7")
        .header(CLIENT_IP_HEADER, "203.0.113.9")
        .body(())
        .unwrap();
    let (resp, _) = client.send_request(req, true).unwrap();
    let resp = resp.await.unwrap();
    assert_eq!(resp.status(), 200);
    let mut body = resp.into_body();
    let data = body.data().await.unwrap().unwrap();
    assert_eq!(&data[..], b"program");

    let head = program.only();
    assert!(head.starts_with("get /users/7 http/2.0"), "{head}");
    assert!(head.contains(":authority: edge.example.com"), "{head}");
    assert!(
        head.contains(&format!("{CLIENT_IP_HEADER}: 127.0.0.1\r\n")),
        "{head}"
    );
    assert!(!head.contains("203.0.113.9"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn egress_alone_is_served_on_a_listener_bound_already() {
    // As the supervisor serves it when a gateway program owns the external
    // port: the port it bound before starting anything, and nothing else.
    let setup = Setup::new().await;
    let (gateway, _) = ContainerGateway::new(&setup.slice());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let egress = listener.local_addr().unwrap();
    let (stop, stopped) = watch::channel(false);
    let served = tokio::spawn(gateway.serve_listeners(None, Some(listener), stopped));

    let resp = send(
        egress,
        "POST /billing/charge HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(setup.billing.only().starts_with("post /charge "));

    stop.send(true).unwrap();
    served.await.unwrap().unwrap();
    wait_until_refusing(egress).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_another_container_relayed_reaches_the_program_from_its_client() {
    let setup = Setup::signing().await;
    let dir = tempfile::tempdir().unwrap();
    let program = Program::start(dir.path()).await;
    let gw = front(&setup, |gw| gw.with_program("edge", &program.socket)).await;

    let headers = relay_headers(1, "inbound", "edge", "edge.example.com", "203.0.113.9");
    let resp = send(
        gw.external,
        &format!("GET /users/42 HTTP/1.1\r\nhost: container-a:8080\r\n{headers}"),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "program", "{resp}");

    // The client the relaying gateway names, which its signature vouches for.
    let head = program.only();
    assert!(
        head.contains(&format!("{CLIENT_IP_HEADER}: 203.0.113.9\r\n")),
        "{head}"
    );
    assert!(!head.contains("x-encore-gateway"), "{head}");
    // For the host it was first sent to, not the container it was relayed to.
    assert!(head.contains("host: edge.example.com\r\n"), "{head}");
    assert!(!head.contains("container-a"), "{head}");
}
