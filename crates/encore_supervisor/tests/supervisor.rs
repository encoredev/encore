//! Runs the `encore-supervisor` binary against a container spec whose
//! processes are this test binary, in a fixture role, and talks to the edge
//! it serves. Unix-only: it signals processes by pid.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use encore_runtimecfg::{encoding, pb};
use pb::process::Role;
use prost::Message;

const TIMEOUT: Duration = Duration::from_secs(20);

/// Lines a fixture service prints on SIGTERM, right before it exits.
const LAST_WORDS: usize = 20_000;

/// What a fixture service writes about itself once it listens.
#[derive(Debug, Clone)]
struct Report {
    pid: u32,
    listen: SocketAddr,
    hosted: Vec<String>,
    discovery: BTreeMap<String, String>,
    leaked: Vec<String>,
    /// The push socket its slice names, which it listens on, and the mode
    /// of the directory it is in.
    push_socket: Option<(String, u32)>,
}

/// A fixture process, run by the supervisor under test.
#[test]
#[ignore = "subprocess fixture; run by the supervisor under test"]
fn fixture() {
    let Ok(role) = std::env::var("ENCORE_FIXTURE_ROLE") else {
        return;
    };
    let dir = PathBuf::from(std::env::var("ENCORE_FIXTURE_DIR").unwrap());
    match role.as_str() {
        "service" => serve(&dir),
        "http" => http_service(&dir),
        "program" => program(&dir),
        "gateway" => gateway_program(&dir),
        "crash" => std::process::exit(3),
        "panic" => {
            eprintln!("panicked: boom");
            std::process::exit(101)
        }
        other => panic!("unknown fixture role {other}"),
    }
}

/// Stands in for a gateway program: listens where `ENCORE_GATEWAY_LISTEN`
/// says, answering every request `200 program`, and reports how it was
/// configured, and whether the signing service answers it.
fn program(dir: &Path) {
    let service = std::env::var("ENCORE_SERVICE").unwrap();
    let listen = std::env::var("ENCORE_GATEWAY_LISTEN").unwrap();
    let signing = std::env::var("ENCORE_SIGNING_SOCKET").unwrap();
    let cfg = encoding::decode_env_value(&std::env::var("ENCORE_RUNTIME_CONFIG").unwrap()).unwrap();
    let deployment = cfg.deployment.unwrap_or_default();

    // Registered as it was spawned, so it is answered.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let verdict = runtime.block_on(async {
        encore_call_signing::SigningClient::new(&signing)
            .verify(&http::HeaderMap::new())
            .await
            .map(|verdict| format!("{verdict:?}"))
            .unwrap_or_else(|err| format!("error: {err}"))
    });

    // On the external port, it drains as the way in: the first SIGTERM
    // starts its drain, the second stops it.
    if listen.starts_with("tcp:") {
        let (draining, stopped) = (
            dir.join(format!("{service}.draining")),
            dir.join(format!("{service}.stopped")),
        );
        let (runtime, mut term) = on_sigterm();
        std::thread::spawn(move || {
            runtime.block_on(async move {
                term.recv().await;
                std::fs::write(&draining, now()).unwrap();
                term.recv().await;
                std::fs::write(&stopped, now()).unwrap();
                std::process::exit(0);
            })
        });
    } else {
        install_sigterm(&service, dir.join(format!("{service}.stopped")));
    }
    let keys: Vec<&str> = ["ENCORE_TEST_SIGNING_KEY"]
        .into_iter()
        .filter(|var| std::env::var_os(var).is_some())
        .collect();
    let report = serde_json::json!({
        "pid": std::process::id(),
        "listen": listen,
        "behind_front": std::env::var("ENCORE_GATEWAY_BEHIND_FRONT").ok(),
        "hosted_gateways": deployment.hosted_gateways,
        "signing": verdict,
        "keys": keys,
    });
    let path = dir.join(format!("{service}.json"));
    let write_report = || {
        std::fs::write(path.with_extension("tmp"), report.to_string()).unwrap();
        std::fs::rename(path.with_extension("tmp"), &path).unwrap();
    };
    match listen.split_once(':') {
        Some(("unix", socket)) => {
            let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
            write_report();
            for mut conn in listener.incoming().flatten() {
                answer(&mut conn);
            }
        }
        Some(("tcp", addr)) => {
            let listener = TcpListener::bind(addr).unwrap();
            write_report();
            for mut conn in listener.incoming().flatten() {
                answer(&mut conn);
            }
        }
        _ => panic!("ENCORE_GATEWAY_LISTEN is {listen:?}"),
    }
}

/// A gateway program as the SDK core serves one: `encore_gateway::program`,
/// configured as its supervisor says, with no Middleware. Stops on SIGTERM,
/// recording that it did; on the external port, it drains first, until the
/// second, recording when it began and what healthz answered then.
fn gateway_program(dir: &Path) {
    use encore_gateway::program::{Listen, Program, ProgramEnv};

    let service = std::env::var("ENCORE_SERVICE").unwrap();
    let cfg = encoding::decode_env_value(&std::env::var("ENCORE_RUNTIME_CONFIG").unwrap()).unwrap();
    let env = ProgramEnv::from_env().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let stopped = dir.join(format!("{service}.stopped"));
    let draining = dir.join(format!("{service}.draining"));
    let healthz = dir.join(format!("{service}.healthz"));
    runtime.block_on(async move {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap();
        let program = Program::bind(&cfg, &env, Vec::new()).unwrap();
        let drain = program.drain_handle().zip(match program.listen() {
            Listen::Tcp(addr) => Some(SocketAddr::from(([127, 0, 0, 1], addr.port()))),
            Listen::Unix(_) => None,
        });
        let report = serde_json::json!({
            "pid": std::process::id(),
            "listen": program.listen().to_string(),
        });
        let path = dir.join(format!("{service}.json"));
        std::fs::write(path.with_extension("tmp"), report.to_string()).unwrap();
        std::fs::rename(path.with_extension("tmp"), &path).unwrap();

        let (stop, shutdown) = tokio::sync::watch::channel(false);
        tokio::spawn(async move {
            term.recv().await;
            if let Some((drain, addr)) = drain {
                drain.start();
                std::fs::write(&draining, now()).unwrap();
                let (status, _) = tokio::task::spawn_blocking(move || {
                    get(addr, "anything.example.com", "/__encore/healthz")
                })
                .await
                .unwrap();
                std::fs::write(&healthz, status).unwrap();
                term.recv().await;
            }
            let _ = stop.send(true);
        });
        program.serve(shutdown).await.unwrap();
        std::fs::write(&stopped, now()).unwrap();
    });
    std::process::exit(0);
}

/// A service speaking HTTP/1.1: answers every request `200`, with the head
/// it was sent as its body.
fn http_service(dir: &Path) {
    let service = std::env::var("ENCORE_SERVICE").unwrap();
    let listen: SocketAddr = std::env::var("ENCORE_LISTEN_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    install_sigterm(&service, dir.join(format!("{service}.stopped")));
    let listener = TcpListener::bind(listen).unwrap();
    let report = serde_json::json!({"pid": std::process::id(), "listen": listen.to_string()});
    let path = dir.join(format!("{service}.json"));
    std::fs::write(path.with_extension("tmp"), report.to_string()).unwrap();
    std::fs::rename(path.with_extension("tmp"), &path).unwrap();
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        std::thread::spawn(move || echo(conn));
    }
}

/// Answers the request on `conn` with its head, once read.
fn echo(mut conn: impl Read + Write) {
    let head = read_head(&mut conn);
    let answer = format!(
        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{head}",
        head.len()
    );
    let _ = conn.write_all(answer.as_bytes());
}

/// The head of the request on `conn`, lowercased.
fn read_head(conn: &mut impl Read) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match conn.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&head).to_lowercase()
}

/// Answers a request on `conn` with `200 program`, once its head is read.
fn answer(conn: &mut (impl Read + Write)) {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match conn.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let _ =
        conn.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\nprogram");
}

/// Nanoseconds since the epoch, as text: when a marker was written.
fn now() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        .to_string()
}

fn serve(dir: &Path) {
    let service = std::env::var("ENCORE_SERVICE").unwrap();
    let listen: SocketAddr = std::env::var("ENCORE_LISTEN_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    let cfg = encoding::decode_env_value(&std::env::var("ENCORE_RUNTIME_CONFIG").unwrap()).unwrap();
    let deployment = cfg.deployment.unwrap_or_default();
    let leaked: Vec<String> = [
        "ENCORE_RUNTIME_CONFIG_PATH",
        "ENCORE_PROCESS_CONFIG",
        "ENCORE_CONTAINER_SPEC_PATH",
        "ENCORE_K8S_GRACE_TERMINATION_SECONDS",
    ]
    .into_iter()
    .filter(|var| std::env::var_os(var).is_some())
    .map(String::from)
    .collect();

    // Lines of other loggers' JSON (the second `tracing_subscriber`'s,
    // flattened), one raw line.
    println!(r#"{{"msg":"hello from {service}","n":1}}"#);
    println!(
        r#"{{"timestamp":"2024-01-02T03:04:05.000006Z","level":"INFO","message":"tracing from {service}","target":"fixture"}}"#
    );
    eprintln!("raw line from {service}");

    // Before reporting, so that a service that has reported always records
    // being stopped.
    install_sigterm(&service, dir.join(format!("{service}.stopped")));
    let listener = TcpListener::bind(listen).unwrap();
    // As the SDK core listens on it, replacing what an earlier run left.
    let push_socket = deployment.hosted_services[0].push_socket.clone();
    let _push_listener = push_socket.as_ref().map(|socket| {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::remove_file(socket);
        let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
        let dir = Path::new(socket).parent().unwrap();
        let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        (listener, (socket.clone(), mode))
    });
    let push_socket = _push_listener.as_ref().map(|(_, report)| report.clone());
    let report = serde_json::json!({
        "pid": std::process::id(),
        "listen": listen.to_string(),
        "hosted": deployment.hosted_services.iter().map(|h| h.name.clone()).collect::<Vec<_>>(),
        "discovery": deployment
            .service_discovery
            .unwrap_or_default()
            .services
            .into_iter()
            .map(|(name, loc)| (name, loc.base_url))
            .collect::<BTreeMap<_, _>>(),
        "leaked": leaked,
        "push_socket": push_socket,
        // An env var the tests give some services and the container.
        "greeting": std::env::var("APP_GREETING").ok(),
    });
    // Written whole and then renamed, so a reader never sees half of it.
    let path = dir.join(format!("{service}.json"));
    std::fs::write(path.with_extension("tmp"), report.to_string()).unwrap();
    std::fs::rename(path.with_extension("tmp"), &path).unwrap();

    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        let _ = conn.write_all(format!("{service}\n").as_bytes());
    }
}

/// A runtime, and SIGTERM handled by it from now on: until then, SIGTERM
/// kills the fixture.
fn on_sigterm() -> (tokio::runtime::Runtime, tokio::signal::unix::Signal) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let term = {
        let _ctx = runtime.enter();
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).unwrap()
    };
    (runtime, term)
}

/// On SIGTERM, print [`LAST_WORDS`] lines in one write, record that the
/// service stopped and exit cleanly.
fn install_sigterm(service: &str, marker: PathBuf) {
    let service = service.to_owned();
    let (runtime, mut term) = on_sigterm();
    std::thread::spawn(move || {
        runtime.block_on(async move {
            term.recv().await;
            // At once, as a panic prints its report.
            let words: String = (0..LAST_WORDS)
                .map(|i| format!("{service} stopping {i}\n"))
                .collect();
            std::io::stdout()
                .lock()
                .write_all(words.as_bytes())
                .unwrap();
            std::fs::write(&marker, now()).unwrap();
            std::process::exit(0);
        })
    });
}

// --- harness ---

fn fixture_process(id: &str, role: &str, dir: &Path) -> pb::Process {
    let exe = std::env::current_exe().unwrap();
    pb::Process {
        id: id.into(),
        command: vec![
            exe.to_string_lossy().into_owned(),
            "--exact".into(),
            "fixture".into(),
            "--ignored".into(),
            "--nocapture".into(),
        ],
        env: [
            ("ENCORE_FIXTURE_ROLE".to_string(), role.to_string()),
            (
                "ENCORE_FIXTURE_DIR".to_string(),
                dir.to_string_lossy().into_owned(),
            ),
        ]
        .into(),
        role: Role::Service as i32,
        ..Default::default()
    }
}

/// The gateway program of the gateway `id`, which its service of that name
/// hosts.
fn program_process(id: &str, dir: &Path) -> pb::Process {
    pb::Process {
        role: Role::GatewayProgram as i32,
        ..fixture_process(id, "program", dir)
    }
}

/// [`program_process`], serving the gateway as the SDK core does.
fn gateway_process(id: &str, dir: &Path) -> pb::Process {
    pb::Process {
        role: Role::GatewayProgram as i32,
        ..fixture_process(id, "gateway", dir)
    }
}

/// Where containers' ports come from: below every OS's ephemeral range, so no
/// connection takes one, in blocks of [`BLOCK`].
const PORTS: std::ops::Range<u16> = 20_000..32_000;
const BLOCK: u16 = 16;

/// A block of [`BLOCK`] free ports from `base`, held, across every test binary
/// running, until dropped.
struct Ports {
    base: u16,
    _lock: std::fs::File,
}

impl Ports {
    fn take() -> Ports {
        let dir = std::env::temp_dir().join("encore-supervisor-test-ports");
        std::fs::create_dir_all(&dir).unwrap();
        let blocks = (PORTS.end - PORTS.start) / BLOCK;
        // Binaries start their search apart.
        let first = (std::process::id() % u32::from(blocks)) as u16;
        for block in (0..blocks).map(|i| (first + i) % blocks) {
            let lock = std::fs::File::create(dir.join(block.to_string())).unwrap();
            if lock.try_lock().is_err() {
                continue;
            }
            let base = PORTS.start + block * BLOCK;
            if (base..base + BLOCK).all(|port| TcpListener::bind(("0.0.0.0", port)).is_ok()) {
                return Ports { base, _lock: lock };
            }
        }
        panic!("no free block of {BLOCK} ports in {PORTS:?}")
    }
}

struct Container {
    child: Child,
    dir: tempfile::TempDir,
    _ports: Ports,
    stdout: Option<std::thread::JoinHandle<String>>,
    stderr: Option<std::thread::JoinHandle<String>>,
}

impl Container {
    fn start(
        processes: impl FnOnce(&Path) -> Vec<pb::Process>,
        runtime: Option<&pb::RuntimeConfig>,
    ) -> Self {
        Self::start_with(processes, runtime, &[])
    }

    /// Like [`start`](Self::start), with `env` added to the supervisor's
    /// environment.
    fn start_with(
        processes: impl FnOnce(&Path) -> Vec<pb::Process>,
        runtime: Option<&pb::RuntimeConfig>,
        env: &[(&str, &str)],
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::take();
        let processes = processes(dir.path());
        let spec = pb::ContainerSpec {
            version: 1,
            processes,
            listen: Some(pb::ListenDefaults {
                egress: format!("127.0.0.1:{}", ports.base),
                service_port_base: u32::from(ports.base) + 1,
                ..Default::default()
            }),
            metrics: Vec::new(),
            reqctx_fields: Vec::new(),
            app_configs: Vec::new(),
            gateways_with_code: Vec::new(),
            gateway_cors: Default::default(),
            gateway_paths: Default::default(),
            gateway_csrf: Default::default(),
            worker_subscriptions: Vec::new(),
            topics: Vec::new(),
        };
        let spec_path = dir.path().join("container.pb");
        std::fs::write(&spec_path, spec.encode_to_vec()).unwrap();

        let mut command = Command::new(env!("CARGO_BIN_EXE_encore-supervisor"));
        command
            .env("ENCORE_CONTAINER_SPEC_PATH", &spec_path)
            .env("ENCORE_PROCESS_CONFIG", "leaked")
            .env("PORT", (ports.base + BLOCK - 1).to_string())
            .env_remove("ENCORE_INFRA_CONFIG_PATH")
            .env_remove("ENCORE_RUNTIME_CONFIG")
            .env_remove("ENCORE_RUNTIME_CONFIG_PATH")
            .env_remove("ENCORE_K8S_GRACE_TERMINATION_SECONDS")
            .env_remove("ENCORE_LOG_FORMAT")
            .env_remove("ENCORE_NOLOG")
            .env_remove("ENCORE_SUPERVISOR_LOG_DIR")
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(runtime) = runtime {
            // The variable wins over the path, which children must not inherit
            // either.
            command
                .env("ENCORE_RUNTIME_CONFIG", encoding::encode_env_value(runtime))
                .env("ENCORE_RUNTIME_CONFIG_PATH", "/nonexistent/runtime.pb");
        }
        let mut child = command.spawn().unwrap();
        let stdout = read_all(child.stdout.take().unwrap());
        let stderr = read_all(child.stderr.take().unwrap());
        Container {
            child,
            dir,
            _ports: ports,
            stdout: Some(stdout),
            stderr: Some(stderr),
        }
    }

    /// The container's external port, on loopback.
    fn external(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self._ports.base + BLOCK - 1))
    }

    /// The edge's egress endpoint.
    fn egress(&self) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], self._ports.base))
    }

    fn report(&self, service: &str) -> Option<Report> {
        let text = std::fs::read_to_string(self.dir.path().join(format!("{service}.json"))).ok()?;
        let json: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(Report {
            pid: json["pid"].as_u64()? as u32,
            listen: json["listen"].as_str()?.parse().ok()?,
            hosted: serde_json::from_value(json["hosted"].clone()).ok()?,
            discovery: serde_json::from_value(json["discovery"].clone()).ok()?,
            leaked: serde_json::from_value(json["leaked"].clone()).ok()?,
            push_socket: serde_json::from_value(json["push_socket"].clone()).ok()?,
        })
    }

    /// Wait for `service` to report, with a pid other than `not`.
    fn wait_for_report(&mut self, service: &str, not: Option<u32>) -> Report {
        wait(|| self.report(service).filter(|r| Some(r.pid) != not))
            .unwrap_or_else(|| self.fail(&format!("{service} never reported")))
    }

    /// Wait for `service` to report; it handles SIGTERM by then, so the
    /// container can be drained. The edge has listened since before it
    /// started.
    fn wait_until_up(&mut self, service: &str) -> Report {
        self.wait_for_report(service, None)
    }

    /// What a fixture wrote about itself, as it wrote it.
    fn raw_report(&mut self, id: &str) -> serde_json::Value {
        wait(|| {
            let text = std::fs::read_to_string(self.dir.path().join(format!("{id}.json"))).ok()?;
            serde_json::from_str(&text).ok()
        })
        .unwrap_or_else(|| self.fail(&format!("{id} never reported")))
    }

    fn signal(&self, signal: &str) {
        kill(signal, self.child.id());
    }

    /// Fail with `what` and the supervisor's stderr, stopping it first.
    fn fail(&mut self, what: &str) -> ! {
        self.signal("TERM");
        let (_, stderr) = self.exit();
        panic!("{what}; stderr:\n{stderr}")
    }

    /// Wait for the supervisor to exit, returning its code and stderr. The
    /// directory the fixtures write to outlives it.
    fn exit(&mut self) -> (i32, String) {
        let code = wait(|| self.child.try_wait().unwrap())
            .unwrap_or_else(|| {
                let _ = self.child.kill();
                panic!("the supervisor did not exit")
            })
            .code()
            .expect("exited, not killed by a signal");
        let stderr = self.stderr.take().expect("exit is waited for once");
        (code, stderr.join().unwrap())
    }

    /// What the supervisor printed on stdout, once it has exited.
    fn stdout(&mut self) -> String {
        let stdout = self.stdout.take().expect("stdout is read once");
        stdout.join().unwrap()
    }
}

/// Everything `from` yields, read on a thread of its own.
fn read_all(mut from: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut out = String::new();
        let _ = from.read_to_string(&mut out);
        out
    })
}

/// Each line of `output` as JSON, failing on one that is not.
fn json_lines(output: &str) -> Vec<serde_json::Value> {
    output
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|err| panic!("{err}: {line:?}")))
        .collect()
}

/// The lines of `lines` from `service`.
fn from_service<'a>(
    lines: &'a [serde_json::Value],
    service: &'a str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    lines
        .iter()
        .filter(move |line| line["service.name"] == service)
}

/// When a fixture wrote `marker` in `dir`, if it has.
fn marker_at(dir: &Path, marker: &str) -> Option<u128> {
    std::fs::read_to_string(dir.join(marker)).ok()?.parse().ok()
}

fn kill(signal: &str, pid: u32) {
    let status = Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill -{signal} {pid}");
}

fn wait<T>(mut poll: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if let Some(found) = poll() {
            return Some(found);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

/// The status and body of the answer to `GET path` for `host`, made to
/// `addr`.
fn get(addr: SocketAddr, host: &str, path: &str) -> (String, String) {
    let request = format!("GET {path} HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n");
    let mut conn = TcpStream::connect(addr).unwrap();
    conn.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    conn.read_to_string(&mut answer).unwrap();
    let status = answer.split(' ').nth(1).unwrap_or(&answer).to_string();
    let body = answer
        .split_once("\r\n\r\n")
        .map_or("", |(_, body)| body)
        .to_string();
    (status, body)
}

/// The status of the container's healthz.
fn healthz(container: &Container) -> String {
    get(container.external(), "container", "/__encore/healthz").0
}

/// What a fixture service answers on `addr`.
fn ask(addr: SocketAddr) -> String {
    let mut conn = TcpStream::connect(addr).unwrap();
    let mut answer = String::new();
    conn.read_to_string(&mut answer).unwrap();
    answer.trim().to_string()
}

/// The status of the answer to a push of `method` for `rid`, made to `addr`
/// with no token.
fn push(addr: SocketAddr, method: &str, rid: &str) -> String {
    let body = r#"{"message":{"data":"","messageId":"m-1","publishTime":"2021-02-26T19:13:55Z"}}"#;
    let request = format!(
        "{method} /__encore/pubsub/push/{rid} HTTP/1.1\r\nhost: container\r\n\
         content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let mut conn = TcpStream::connect(addr).unwrap();
    conn.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    conn.read_to_string(&mut answer).unwrap();
    answer.split(' ').nth(1).unwrap_or(&answer).to_string()
}

/// `runtime` with a push subscription of `billing`'s, `sub:welcome`, and
/// one of `orders`', `sub:ship`.
fn with_pushes(mut runtime: pb::RuntimeConfig) -> pb::RuntimeConfig {
    use pb::pub_sub_subscription::{GcpConfig, ProviderConfig};
    let sub = |rid: &str, service: &str| pb::PubSubSubscription {
        rid: rid.into(),
        service_name: service.into(),
        push_only: true,
        provider_config: Some(ProviderConfig::GcpConfig(GcpConfig {
            project_id: "app".into(),
            push_service_account: Some("pusher@app.iam.gserviceaccount.com".into()),
            push_jwt_audience: None,
        })),
        ..Default::default()
    };
    runtime.infra = Some(pb::Infrastructure {
        resources: Some(pb::infrastructure::Resources {
            pubsub_clusters: vec![pb::PubSubCluster {
                subscriptions: vec![sub("sub:welcome", "billing"), sub("sub:ship", "orders")],
                ..Default::default()
            }],
            ..Default::default()
        }),
        credentials: None,
    });
    runtime
}

fn runtime(hosted: &[&str]) -> pb::RuntimeConfig {
    pb::RuntimeConfig {
        deployment: Some(pb::Deployment {
            hosted_services: hosted
                .iter()
                .map(|name| pb::HostedService {
                    name: name.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// `runtime` configuring the gateways `gateways`, each for the host
/// `<name>.example.com`, and hosting those in `hosted`.
fn with_gateways(
    mut runtime: pb::RuntimeConfig,
    gateways: &[&str],
    hosted: &[&str],
) -> pb::RuntimeConfig {
    let resources = runtime
        .infra
        .get_or_insert_default()
        .resources
        .get_or_insert_default();
    resources
        .gateways
        .extend(gateways.iter().map(|name| pb::Gateway {
            rid: format!("gw:{name}"),
            encore_name: name.to_string(),
            origins: vec![format!("https://{name}.example.com")],
            ..Default::default()
        }));
    runtime.deployment.get_or_insert_default().hosted_gateways =
        hosted.iter().map(|name| format!("gw:{name}")).collect();
    runtime
}

/// `runtime`, signing calls between containers with a key read from
/// `ENCORE_TEST_SIGNING_KEY`, which the supervisor is started with.
fn signing(mut runtime: pb::RuntimeConfig) -> pb::RuntimeConfig {
    use pb::service_auth::{AuthMethod, EncoreAuth};
    runtime.deployment.get_or_insert_default().auth_methods = vec![pb::ServiceAuth {
        auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
            auth_keys: vec![pb::EncoreAuthKey {
                id: 1,
                data: Some(pb::SecretData {
                    source: Some(pb::secret_data::Source::Env(
                        "ENCORE_TEST_SIGNING_KEY".into(),
                    )),
                    ..Default::default()
                }),
            }],
        })),
    }];
    runtime
}

// --- tests ---

#[test]
fn a_service_with_push_subscriptions_takes_them_on_a_private_socket() {
    let runtime = with_pushes(runtime(&["users", "billing"]));
    let mut container = Container::start(
        |dir| {
            vec![
                fixture_process("users", "service", dir),
                fixture_process("billing", "service", dir),
            ]
        },
        Some(&runtime),
    );

    let users = container.wait_for_report("users", None);
    let billing = container.wait_for_report("billing", None);
    assert_eq!(users.push_socket, None);
    let (socket, mode) = billing
        .push_socket
        .clone()
        .expect("billing has a push socket");
    // A directory of the supervisor's user's alone.
    assert_eq!(mode, 0o700, "{socket}");

    // A restarted service finds its socket from before, and takes it over.
    kill("KILL", billing.pid);
    let restarted = container.wait_for_report("billing", Some(billing.pid));
    assert_eq!(restarted.push_socket, billing.push_socket);

    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let dir = Path::new(&socket).parent().unwrap();
    assert!(!dir.exists(), "the push sockets outlived the supervisor");
}

#[test]
fn the_edge_takes_pushes_on_the_external_port() {
    let runtime = with_pushes(runtime(&["users", "billing"]));
    let mut container = Container::start(
        |dir| {
            vec![
                fixture_process("users", "service", dir),
                fixture_process("billing", "service", dir),
            ]
        },
        Some(&runtime),
    );
    container.wait_for_report("users", None);
    container.wait_for_report("billing", None);

    // Listening since before the services started, the edge checks each
    // push against the subscription's push config.
    let external = container.external();
    assert_eq!(push(external, "POST", "sub:welcome"), "401");
    assert_eq!(push(external, "GET", "sub:welcome"), "405");
    // For a service elsewhere, which service discovery does not place.
    assert_eq!(push(external, "POST", "sub:ship"), "404");
    assert_eq!(push(external, "POST", "sub:ghost"), "404");

    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(
        TcpStream::connect(external).is_err(),
        "the edge outlived the supervisor"
    );
}

#[test]
fn two_services_run_restart_and_drain() {
    let mut container = Container::start(
        |dir| {
            vec![
                fixture_process("users", "service", dir),
                fixture_process("billing", "service", dir),
            ]
        },
        Some(&runtime(&["users", "billing"])),
    );

    let users = container.wait_for_report("users", None);
    let billing = container.wait_for_report("billing", None);

    // Each answers on its own loopback address, with a slice of its own.
    assert_eq!(ask(users.listen), "users");
    assert_eq!(ask(billing.listen), "billing");
    assert!(users.listen.ip().is_loopback() && users.listen != billing.listen);
    assert_eq!(users.hosted, ["users"]);
    assert_eq!(billing.hosted, ["billing"]);
    assert!(users.leaked.is_empty(), "leaked: {:?}", users.leaked);

    // The edge listens outside, and answers healthz for the services beside
    // it; the services reach each other through its egress endpoint, which
    // reaches them.
    let (status, body) = get(container.external(), "container", "/__encore/healthz");
    assert_eq!(status, "200", "{body}");
    let health: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        health["details"]["services"],
        serde_json::json!({ "billing": true, "users": true })
    );
    let egress = container.egress();
    assert_eq!(
        users.discovery["billing"],
        format!("http://{egress}/billing")
    );

    // A killed service is restarted.
    kill("KILL", users.pid);
    let restarted = container.wait_for_report("users", Some(users.pid));
    assert_ne!(restarted.pid, users.pid);
    assert_eq!(ask(restarted.listen), "users");

    // SIGTERM drains everything, and the supervisor exits cleanly: the
    // services stop, then the edge, within its budget.
    container.signal("TERM");
    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    for service in ["users.stopped", "billing.stopped"] {
        assert!(
            dir.join(service).exists(),
            "no {service}; stderr:\n{stderr}"
        );
    }
    assert!(
        TcpStream::connect(egress).is_err(),
        "egress outlived the supervisor"
    );
    let lines = json_lines(&stderr);
    assert!(
        lines.iter().any(|l| l["message"] == "the edge stopped"),
        "the edge never stopped: {lines:#?}"
    );
}

#[test]
fn each_service_is_given_its_env_vars_over_the_containers() {
    let mut runtime = runtime(&["users", "billing", "orders"]);
    runtime
        .infra
        .get_or_insert_default()
        .resources
        .get_or_insert_default()
        .env_vars = vec![
        pb::EnvVar {
            name: "APP_GREETING".into(),
            services: vec!["users".into()],
            value: Some(pb::SecretData {
                source: Some(pb::secret_data::Source::Embedded(b"hello".to_vec())),
                ..Default::default()
            }),
            template: None,
        },
        pb::EnvVar {
            name: "APP_GREETING".into(),
            services: vec!["billing".into()],
            value: Some(pb::SecretData {
                source: Some(pb::secret_data::Source::Env("APP_SECRETS".into())),
                sub_path: Some(pb::secret_data::SubPath::JsonKey("greeting".into())),
                ..Default::default()
            }),
            template: None,
        },
    ];
    let mut container = Container::start_with(
        |dir| {
            vec![
                fixture_process("users", "service", dir),
                fixture_process("billing", "service", dir),
                fixture_process("orders", "service", dir),
            ]
        },
        Some(&runtime),
        &[
            ("APP_GREETING", "from the container"),
            ("APP_SECRETS", r#"{"greeting": "hej"}"#),
        ],
    );
    for (service, greeting) in [
        ("users", "hello"),
        ("billing", "hej"),
        ("orders", "from the container"),
    ] {
        let report = container.raw_report(service);
        assert_eq!(report["greeting"], greeting, "{service}");
    }

    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
}

#[test]
fn an_env_var_that_does_not_resolve_starts_nothing() {
    let mut runtime = runtime(&["users"]);
    runtime
        .infra
        .get_or_insert_default()
        .resources
        .get_or_insert_default()
        .env_vars = vec![pb::EnvVar {
        name: "APP_GREETING".into(),
        services: vec!["users".into()],
        value: Some(pb::SecretData {
            source: Some(pb::secret_data::Source::Env("APP_UNSET".into())),
            ..Default::default()
        }),
        template: None,
    }];
    let mut container = Container::start(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&runtime),
    );
    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 1, "stderr:\n{stderr}");
    assert!(stderr.contains("APP_GREETING"), "stderr:\n{stderr}");
    assert!(!dir.join("users.json").exists(), "users started");
}

#[test]
fn a_service_that_keeps_crashing_takes_the_container_down() {
    let mut container = Container::start(
        |dir| {
            // Restarts once, a second in, so `users` is well up before it
            // gives up.
            let mut crasher = fixture_process("crasher", "crash", dir);
            crasher.restart = Some(pb::RestartPolicy {
                initial_delay: Some(prost_types::Duration {
                    seconds: 1,
                    nanos: 0,
                }),
                max_restarts: Some(1),
                ..Default::default()
            });
            vec![fixture_process("users", "service", dir), crasher]
        },
        Some(&runtime(&["users", "crasher"])),
    );
    container.wait_for_report("users", None);

    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 1, "stderr:\n{stderr}");
    assert!(stderr.contains("gave up"), "stderr:\n{stderr}");
    // The rest of the container was drained, not abandoned.
    assert!(dir.join("users.stopped").exists(), "stderr:\n{stderr}");
}

#[test]
fn without_a_runtime_config_nothing_starts() {
    let mut container =
        Container::start(|dir| vec![fixture_process("users", "service", dir)], None);
    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 1);
    assert!(stderr.contains("no runtime config"), "stderr:\n{stderr}");
    assert!(!dir.join("users.json").exists());
}

#[test]
fn a_host_that_is_not_in_the_image_is_refused() {
    let mut container = Container::start(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&runtime(&["users", "orders"])),
    );
    let (code, stderr) = container.exit();
    assert_eq!(code, 1);
    assert!(
        stderr.contains(r#"assigns service \"orders\""#),
        "stderr:\n{stderr}"
    );
}

#[test]
fn the_services_keep_serving_while_the_edge_drains() {
    // Of the 23s grace period, the services need 7s to stop, the edge 10s
    // after them, and the logs 3s to drain, which leaves 3s for load balancers
    // to stop routing here.
    const HOLD: Duration = Duration::from_secs(3);
    let mut container = Container::start_with(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&runtime(&["users"])),
        &[("ENCORE_K8S_GRACE_TERMINATION_SECONDS", "23")],
    );
    let users = container.wait_until_up("users");
    assert!(users.leaked.is_empty(), "leaked: {:?}", users.leaked);
    assert_eq!(healthz(&container), "200");

    let (told, told_at) = (Instant::now(), now().parse::<u128>().unwrap());
    container.signal("TERM");
    // Unless this test was held up for most of the hold itself: healthz
    // fails while the services still serve behind it.
    wait(|| (healthz(&container) == "503").then_some(()))
        .unwrap_or_else(|| container.fail("healthz never failed"));
    if told.elapsed() < HOLD - Duration::from_secs(1) {
        assert_eq!(ask(users.listen), "users", "stopped serving with the drain");
    }

    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let stopped = marker_at(&dir, "users.stopped").expect("users was never stopped");
    let held = Duration::from_nanos((stopped - told_at) as u64);
    assert!(
        held >= HOLD,
        "users stopped {held:?} after the signal; stderr:\n{stderr}"
    );
}

#[test]
fn a_second_signal_while_the_services_still_serve_exits_at_once() {
    let mut container = Container::start_with(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&runtime(&["users"])),
        &[("ENCORE_K8S_GRACE_TERMINATION_SECONDS", "60")],
    );
    container.wait_until_up("users");

    container.signal("TERM");
    wait(|| (healthz(&container) == "503").then_some(()))
        .unwrap_or_else(|| container.fail("healthz never failed"));
    let asked = Instant::now();
    container.signal("TERM");
    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 1, "stderr:\n{stderr}");
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "exited {:?} after the second signal",
        asked.elapsed()
    );
    assert!(!dir.join("users.stopped").exists(), "stderr:\n{stderr}");
}

#[test]
#[cfg(target_os = "linux")]
fn the_supervisors_environment_is_hidden_from_its_children() {
    let mut container = Container::start(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&runtime(&["users"])),
    );
    let users = container.wait_until_up("users");

    // Root may read it anyway, with CAP_SYS_PTRACE.
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let supervisor = std::fs::read(format!("/proc/{}/environ", container.child.id()));
        assert_eq!(
            supervisor.map(|_| ()).map_err(|e| e.kind()),
            Err(std::io::ErrorKind::PermissionDenied)
        );
    }
    // The children are dumpable again, having exec'd.
    std::fs::read(format!("/proc/{}/environ", users.pid)).unwrap();

    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
}

#[test]
fn a_process_exit_is_logged_after_its_last_lines() {
    let mut container = Container::start(
        |dir| {
            let mut panicker = fixture_process("panicker", "panic", dir);
            panicker.restart = Some(pb::RestartPolicy {
                initial_delay: Some(prost_types::Duration {
                    seconds: 1,
                    nanos: 0,
                }),
                max_restarts: Some(1),
                ..Default::default()
            });
            vec![fixture_process("users", "service", dir), panicker]
        },
        Some(&runtime(&["users", "panicker"])),
    );
    let (code, stderr) = container.exit();
    assert_eq!(code, 1, "stderr:\n{stderr}");
    let lines = json_lines(&stderr);
    let at = |pred: &dyn Fn(&serde_json::Value) -> bool| lines.iter().position(pred);
    let panic = at(&|l| l["service.name"] == "panicker" && l["message"] == "panicked: boom")
        .unwrap_or_else(|| panic!("no panic line: {lines:#?}"));
    let exit = at(&|l| {
        l["service.name"] == "encore.supervisor"
            && l["message"] == "exited"
            && l["unit"] == "panicker"
    })
    .unwrap_or_else(|| panic!("no exit record: {lines:#?}"));
    assert!(panic < exit, "the exit was logged first: {lines:#?}");
}

#[test]
fn output_is_printed_again_labeled_with_its_process() {
    let mut container = Container::start(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&runtime(&["users"])),
    );
    container.wait_until_up("users");
    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let stdout = json_lines(&container.stdout());
    let stderr = json_lines(&stderr);

    // Another logger's JSON is read in the Encore log format; a raw line is
    // the message. Each is printed on the stream it was printed on.
    let hello = from_service(&stdout, "users")
        .find(|l| l["msg"] == "hello from users")
        .unwrap_or_else(|| panic!("no JSON line from users: {stdout:#?}"));
    assert_eq!(hello["n"], 1);
    assert!(hello.get("message").is_none(), "{hello}");
    assert!(hello.get("level").is_none(), "{hello}");
    let tracing = from_service(&stdout, "users")
        .find(|l| l["target"] == "fixture")
        .unwrap_or_else(|| panic!("no tracing line from users: {stdout:#?}"));
    assert_eq!(tracing["message"], "tracing from users");
    assert_eq!(tracing["level"], "info");
    assert_eq!(tracing["timestamp"], "2024-01-02T03:04:05.000006Z");
    assert!(
        from_service(&stderr, "users").any(|l| l["message"] == "raw line from users"),
        "no raw line from users: {stderr:#?}"
    );

    // The supervisor's own lines are in the same stream. Users is `Active`
    // once its readiness probe passes, which the signal may come before.
    assert!(
        from_service(&stderr, "encore.supervisor").any(|l| l["message"] == "state changed"
            && l["unit"] == "users"
            && l["to"] == "Starting"
            && l["level"] == "info"),
        "no state change from the supervisor: {stderr:#?}"
    );

    // What users printed as it stopped is all there.
    let last: Vec<&str> = from_service(&stdout, "users")
        .filter_map(|l| l["message"].as_str())
        .filter(|m| m.starts_with("users stopping "))
        .collect();
    let want: Vec<String> = (0..LAST_WORDS)
        .map(|i| format!("users stopping {i}"))
        .collect();
    assert_eq!(last, want);
}

#[test]
fn records_reach_the_logs_destination() {
    use encore_telemetry::otlp::collector::logs::v1::logs_service_server::{
        LogsService, LogsServiceServer,
    };
    use encore_telemetry::otlp::collector::logs::v1::{
        ExportLogsServiceRequest, ExportLogsServiceResponse,
    };
    use encore_telemetry::otlp::common::v1::{AnyValue, any_value};
    use pb::OtlpGrpc;
    use pb::telemetry_destination::Kind;
    use std::sync::{Arc, Mutex};

    use encore_telemetry::otlp::collector::trace::v1::{
        ExportTraceServiceRequest, ExportTraceServiceResponse,
        trace_service_server::{TraceService, TraceServiceServer},
    };

    #[derive(Clone, Default)]
    struct Receiver(
        Arc<Mutex<Vec<ExportLogsServiceRequest>>>,
        Arc<Mutex<Vec<ExportTraceServiceRequest>>>,
    );

    #[tonic::async_trait]
    impl TraceService for Receiver {
        async fn export(
            &self,
            request: tonic::Request<ExportTraceServiceRequest>,
        ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
            self.1.lock().unwrap().push(request.into_inner());
            Ok(tonic::Response::new(ExportTraceServiceResponse::default()))
        }
    }

    #[tonic::async_trait]
    impl LogsService for Receiver {
        async fn export(
            &self,
            request: tonic::Request<ExportLogsServiceRequest>,
        ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
            self.0.lock().unwrap().push(request.into_inner());
            Ok(tonic::Response::new(ExportLogsServiceResponse::default()))
        }
    }

    fn string(v: &Option<AnyValue>) -> &str {
        match v.as_ref().and_then(|v| v.value.as_ref()) {
            Some(any_value::Value::StringValue(s)) => s,
            _ => "",
        }
    }

    let receiver = Receiver::default();
    let server = tokio::runtime::Runtime::new().unwrap();
    let addr = server.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming =
            tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(LogsServiceServer::new(receiver.clone()))
                .add_service(TraceServiceServer::new(receiver.clone()))
                .serve_with_incoming(incoming),
        );
        addr
    });

    let metrics = otlp_metrics::Receiver::start();
    let mut config = metrics.runtime(Duration::from_millis(200));
    config.environment = Some(pb::Environment {
        app_id: "app-1".into(),
        app_slug: "shop".into(),
        env_id: "env-1".into(),
        env_name: "e2e".into(),
        env_type: pb::environment::Type::Test as i32,
        ..Default::default()
    });
    config.deployment.as_mut().unwrap().deploy_id = "deploy-1".into();
    config.deployment.as_mut().unwrap().revision = "revision-1".into();
    config
        .deployment
        .as_mut()
        .unwrap()
        .observability
        .as_mut()
        .unwrap()
        .logs = (vec![pb::TelemetryDestination {
        rid: "test".into(),
        kind: Some(Kind::OtlpGrpc(OtlpGrpc {
            auth: None,
            endpoint: format!("http://{addr}"),
            ..Default::default()
        })),
    }])
    .into_iter()
    .map(encore_runtimecfg::pb::LogsProvider::from)
    .collect::<Vec<_>>();
    config
        .deployment
        .as_mut()
        .unwrap()
        .observability
        .as_mut()
        .unwrap()
        .tracing = vec![pb::TracingProvider::from(pb::TelemetryDestination {
        rid: "traces".into(),
        kind: Some(Kind::OtlpGrpc(OtlpGrpc {
            endpoint: format!("http://{addr}"),
            ..Default::default()
        })),
    })];
    let mut container = Container::start_with(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&config),
        &[(
            "OTEL_RESOURCE_ATTRIBUTES",
            "container.id=e2e-container,gcp.project_id=project-1,cloud.provider=gcp,cloud.region=europe-west1,custom.attribute=retained,service.name=spoofed,service.namespace=spoofed,service.version=spoofed,service.instance.id=spoofed,deployment.environment.name=spoofed,encore.env.type=spoofed,encore.deploy.id=spoofed",
        )],
    );
    container.wait_until_up("users");
    // Exercise the real edge, even when it rejects the request before forwarding.
    assert_eq!(
        get(container.external(), "not-hosted.example", "/not-found").0,
        "421"
    );
    let metric_resource =
        wait(|| metrics.supervisor_resource()).expect("process metrics were not exported");
    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");

    let traces = receiver.1.lock().unwrap();
    let (trace_resource, trace, span) = traces
        .iter()
        .flat_map(|batch| &batch.resource_spans)
        .find_map(|rs| {
            let resource = rs.resource.as_ref()?;
            rs.scope_spans
                .iter()
                .filter(|ss| {
                    ss.scope
                        .as_ref()
                        .is_some_and(|s| s.name == "encore.runtime")
                })
                .flat_map(|ss| &ss.spans)
                .find(|s| {
                    s.attributes
                        .iter()
                        .any(|a| a.key == "url.path" && string(&a.value) == "/not-found")
                })
                .map(|s| (&resource.attributes, &s.trace_id, &s.span_id))
        })
        .expect("supervisor trace not exported");
    let trace_instance = trace_resource
        .iter()
        .find(|kv| kv.key == "service.instance.id")
        .map(|kv| string(&kv.value))
        .unwrap();
    assert!(
        trace_resource
            .iter()
            .any(|kv| kv.key == "service.name" && string(&kv.value) == "encore.supervisor")
    );
    assert!(
        trace_resource
            .iter()
            .any(|kv| kv.key == "container.id" && string(&kv.value) == "e2e-container")
    );
    assert_eq!(
        metrics
            .resource_for("encore.supervisor")
            .and_then(|r| r.get("service.instance.id").cloned())
            .as_deref(),
        Some(trace_instance)
    );

    let mut correlated = false;
    let mut got: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for request in receiver.0.lock().unwrap().iter() {
        for rl in &request.resource_logs {
            let attrs = &rl.resource.as_ref().unwrap().attributes;
            let attr = |key: &str| {
                attrs
                    .iter()
                    .find(|kv| kv.key == key)
                    .map(|kv| string(&kv.value).to_owned())
            };
            for (key, want) in [
                ("gcp.project_id", "project-1"),
                ("cloud.provider", "gcp"),
                ("cloud.region", "europe-west1"),
                ("custom.attribute", "retained"),
                ("service.namespace", "shop"),
                ("service.version", "revision-1"),
                ("deployment.environment.name", "e2e"),
                ("encore.env.type", "test"),
                ("encore.deploy.id", "deploy-1"),
            ] {
                assert_eq!(attr(key).as_deref(), Some(want), "{key}; {attrs:?}");
            }
            assert_eq!(attr("encore.env.id"), None);
            assert_eq!(
                metric_resource.get("service.namespace").map(String::as_str),
                Some("shop")
            );
            assert_eq!(
                metric_resource
                    .get("deployment.environment.name")
                    .map(String::as_str),
                Some("e2e")
            );
            assert!(!metric_resource.contains_key("encore.env.id"));
            let instance = attr("service.instance.id").expect("missing instance identity");
            assert!(!instance.is_empty());
            assert_ne!(instance, "spoofed");
            let service = attr("service.name").unwrap();
            if service == "users" {
                assert_eq!(
                    metric_resource.get("service.instance.id"),
                    Some(&instance),
                    "logs and process metrics identify different launches"
                );
            }
            assert!(
                ["users", "encore.supervisor"].contains(&service.as_str()),
                "{attrs:?}"
            );
            assert_eq!(
                attrs.iter().filter(|kv| kv.key == "service.name").count(),
                1
            );
            let supervisor = service == "encore.supervisor";
            if supervisor {
                assert_eq!(instance, trace_instance);
            }
            assert_eq!(attr("container.id").as_deref(), Some("e2e-container"));
            let bodies = got.entry(service).or_default();
            for sl in &rl.scope_logs {
                let scope = sl.scope.as_ref().map(|s| s.name.as_str());
                if supervisor {
                    assert_eq!(scope, Some("encore.runtime"));
                    correlated |= sl
                        .log_records
                        .iter()
                        .any(|r| &r.trace_id == trace && &r.span_id == span);
                } else {
                    assert!(!scope.is_some_and(|s| s.starts_with("encore.platform.")));
                }
                bodies.extend(sl.log_records.iter().map(|r| string(&r.body).to_owned()));
            }
        }
    }
    assert!(correlated, "missing supervisor access log in the trace");
    let users = got.get("users").cloned().unwrap_or_default();
    assert!(
        users.contains(&"raw line from users".to_string()),
        "users sent {users:?}; stderr:\n{stderr}"
    );
    assert!(
        users.contains(&format!("users stopping {}", LAST_WORDS - 1)),
        "users' last words were not sent"
    );
    let supervisor = got.get("encore.supervisor").cloned().unwrap_or_default();
    assert!(
        supervisor.contains(&"received SIGTERM; stopping".to_string()),
        "the supervisor sent {supervisor:?}"
    );
}

mod otlp_metrics {
    use super::*;
    use encore_telemetry::otlp::collector::metrics::v1::metrics_service_server::{
        MetricsService, MetricsServiceServer,
    };
    use encore_telemetry::otlp::collector::metrics::v1::{
        ExportMetricsServiceRequest, ExportMetricsServiceResponse,
    };
    use encore_telemetry::otlp::common::v1::{AnyValue, any_value};
    use pb::OtlpGrpc;
    use pb::telemetry_destination::Kind;
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    /// An OTLP metrics endpoint keeping what is exported to it.
    #[derive(Clone)]
    pub struct Receiver {
        requests: Arc<Mutex<Vec<ExportMetricsServiceRequest>>>,
        pub addr: SocketAddr,
        _server: Arc<tokio::runtime::Runtime>,
    }

    #[derive(Clone)]
    struct Service(Arc<Mutex<Vec<ExportMetricsServiceRequest>>>);

    #[tonic::async_trait]
    impl MetricsService for Service {
        async fn export(
            &self,
            request: tonic::Request<ExportMetricsServiceRequest>,
        ) -> Result<tonic::Response<ExportMetricsServiceResponse>, tonic::Status> {
            self.0.lock().unwrap().push(request.into_inner());
            Ok(tonic::Response::new(ExportMetricsServiceResponse::default()))
        }
    }

    fn string(v: &Option<AnyValue>) -> &str {
        match v.as_ref().and_then(|v| v.value.as_ref()) {
            Some(any_value::Value::StringValue(s)) => s,
            _ => "",
        }
    }

    impl Receiver {
        pub fn start() -> Self {
            let requests = Arc::new(Mutex::new(Vec::new()));
            let service = Service(requests.clone());
            let server = tokio::runtime::Runtime::new().unwrap();
            let addr = server.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let incoming =
                    tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
                tokio::spawn(
                    tonic::transport::Server::builder()
                        .add_service(MetricsServiceServer::new(service))
                        .serve_with_incoming(incoming),
                );
                addr
            });
            Receiver {
                requests,
                addr,
                _server: Arc::new(server),
            }
        }

        /// A runtime config hosting `users`, exporting metrics here every
        /// `interval`.
        pub fn runtime(&self, interval: Duration) -> pb::RuntimeConfig {
            let mut config = runtime(&["users"]);
            config.environment = Some(pb::Environment {
                env_name: "e2e".into(),
                ..Default::default()
            });
            config.deployment.as_mut().unwrap().observability = Some(pb::Observability {
                metrics: vec![pb::MetricsProvider {
                    collection_interval: Some(prost_types::Duration {
                        seconds: interval.as_secs() as i64,
                        nanos: interval.subsec_nanos() as i32,
                    }),
                    ..encore_runtimecfg::pb::MetricsProvider::from(pb::TelemetryDestination {
                        rid: "metrics".into(),
                        kind: Some(Kind::OtlpGrpc(OtlpGrpc {
                            auth: None,
                            endpoint: format!("http://{}", self.addr),
                            ..Default::default()
                        })),
                    })
                }],

                telemetry: Some(pb::Telemetry {
                    ..Default::default()
                }),

                ..Default::default()
            });
            config
        }

        /// Emitted metrics from one instrumentation scope.
        pub fn metrics(
            &self,
            scope: &str,
            name: &str,
        ) -> Vec<encore_telemetry::otlp::metrics::v1::Metric> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .flat_map(|request| &request.resource_metrics)
                .flat_map(|rm| &rm.scope_metrics)
                .filter(|sm| sm.scope.as_ref().is_some_and(|s| s.name == scope))
                .flat_map(|sm| &sm.metrics)
                .filter(|metric| metric.name == name)
                .cloned()
                .collect()
        }

        /// Resource attributes for a process metric exported by the supervisor.
        pub fn supervisor_resource(&self) -> Option<BTreeMap<String, String>> {
            self.resource_for("users")
        }

        pub fn resource_for(&self, name: &str) -> Option<BTreeMap<String, String>> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .flat_map(|request| &request.resource_metrics)
                .find_map(|rm| {
                    let resource = rm.resource.as_ref()?;
                    let attributes: BTreeMap<_, _> = resource
                        .attributes
                        .iter()
                        .map(|kv| (kv.key.clone(), string(&kv.value).to_owned()))
                        .collect();
                    (attributes.get("service.name").map(String::as_str) == Some(name))
                        .then_some(attributes)
                })
        }

        /// What each process's resource names, with the metrics reported
        /// under it.
        pub fn seen(&self) -> BTreeMap<String, BTreeSet<String>> {
            let mut seen: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for request in self.requests.lock().unwrap().iter() {
                for rm in &request.resource_metrics {
                    let attrs = &rm.resource.as_ref().unwrap().attributes;
                    let attr = |key: &str| {
                        attrs
                            .iter()
                            .find(|kv| kv.key == key)
                            .map(|kv| string(&kv.value).to_owned())
                    };
                    assert_eq!(attr("deployment.environment.name").as_deref(), Some("e2e"));
                    let names = seen.entry(attr("service.name").unwrap()).or_default();
                    for sm in &rm.scope_metrics {
                        assert_eq!(sm.scope.as_ref().unwrap().name, "encore.runtime");
                        names.extend(sm.metrics.iter().map(|m| m.name.clone()));
                    }
                }
            }
            seen
        }
    }

    pub fn both() -> BTreeSet<String> {
        BTreeSet::from([
            "encore.process.cpu.time".to_string(),
            "encore.process.memory.usage".to_string(),
        ])
    }
}

#[test]
fn process_cpu_and_memory_reach_the_metrics_provider() {
    let receiver = otlp_metrics::Receiver::start();
    let config = receiver.runtime(Duration::from_millis(200));
    let mut container = Container::start(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&config),
    );
    container.wait_until_up("users");
    let got = wait(|| {
        let seen = receiver.seen();
        let both = |name: &str| seen.get(name).map_or(0, |s| s.len()) == 2;
        both("users").then_some(seen)
    });
    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let got = got.unwrap_or_else(|| panic!("got {:?}; stderr:\n{stderr}", receiver.seen()));
    assert_eq!(got["users"], otlp_metrics::both(), "{got:?}");
    for metric in receiver.metrics("encore.runtime", "encore.process.cpu.time") {
        use encore_telemetry::otlp::metrics::v1::{AggregationTemporality, metric};
        let Some(metric::Data::Sum(sum)) = metric.data else {
            panic!("CPU time is not a counter: {metric:?}");
        };
        assert_eq!(
            sum.aggregation_temporality,
            AggregationTemporality::Cumulative as i32
        );
    }
}

fn assert_cpu_temporality(
    cpu: &[encore_telemetry::otlp::metrics::v1::Metric],
    expected: encore_telemetry::otlp::metrics::v1::AggregationTemporality,
) {
    use encore_telemetry::otlp::metrics::v1::{metric, number_data_point};

    for metric in cpu {
        assert_eq!(metric.unit, "s");
        let Some(metric::Data::Sum(sum)) = &metric.data else {
            panic!("CPU time is not a counter: {metric:?}");
        };
        assert!(sum.is_monotonic);
        assert_eq!(sum.aggregation_temporality, expected as i32);
        assert_eq!(sum.data_points.len(), 2, "user and system CPU: {sum:?}");
        for point in &sum.data_points {
            assert!(point.time_unix_nano > point.start_time_unix_nano);
            let Some(number_data_point::Value::AsDouble(value)) = point.value else {
                panic!("CPU time has no value: {point:?}");
            };
            assert!(value.is_finite() && value >= 0.0, "{point:?}");
        }
    }
}

#[test]
fn cpu_temporality_accepts_idle_process_observations() {
    use encore_telemetry::otlp::common::v1::{AnyValue, KeyValue, any_value};
    use encore_telemetry::otlp::metrics::v1::{
        AggregationTemporality, Metric, NumberDataPoint, Sum, metric, number_data_point,
    };

    for expected in [
        AggregationTemporality::Cumulative,
        AggregationTemporality::Delta,
    ] {
        let cpu: Vec<_> = (1..=2)
            .map(|collection| Metric {
                name: "encore.process.cpu.time".into(),
                unit: "s".into(),
                data: Some(metric::Data::Sum(Sum {
                    data_points: ["user", "system"]
                        .into_iter()
                        .map(|mode| NumberDataPoint {
                            attributes: vec![KeyValue {
                                key: "encore.cpu.mode".into(),
                                value: Some(AnyValue {
                                    value: Some(any_value::Value::StringValue(mode.into())),
                                }),
                            }],
                            start_time_unix_nano: match expected {
                                AggregationTemporality::Delta => collection,
                                _ => 1,
                            },
                            time_unix_nano: collection + 1,
                            value: Some(number_data_point::Value::AsDouble(0.0)),
                            ..Default::default()
                        })
                        .collect(),
                    aggregation_temporality: expected as i32,
                    is_monotonic: true,
                })),
                ..Default::default()
            })
            .collect();
        assert_cpu_temporality(&cpu, expected);
    }
}

#[test]
fn metrics_destinations_independently_select_cumulative_and_delta_temporality() {
    use encore_telemetry::otlp::metrics::v1::{AggregationTemporality, metric};

    let cumulative = otlp_metrics::Receiver::start();
    let delta = otlp_metrics::Receiver::start();
    let interval = Duration::from_millis(200);
    let mut config = with_gateways(cumulative.runtime(interval), &["api"], &["api"]);
    config
        .infra
        .as_mut()
        .unwrap()
        .resources
        .as_mut()
        .unwrap()
        .gateways[0]
        .routes = vec![pb::gateway::Route {
        path: "/hello".into(),
        methods: vec!["GET".into()],
        service: "users".into(),
        service_path: String::new(),
    }];
    let providers = &mut config
        .deployment
        .as_mut()
        .unwrap()
        .observability
        .as_mut()
        .unwrap()
        .metrics;
    providers[0].temporality = pb::metrics_provider::Temporality::Cumulative as i32;
    let mut other = delta
        .runtime(interval)
        .deployment
        .unwrap()
        .observability
        .unwrap()
        .metrics
        .remove(0);
    other.rid = "delta".into();
    other.temporality = pb::metrics_provider::Temporality::Delta as i32;
    providers.push(other);

    let mut container = Container::start_with(
        |dir| vec![fixture_process("users", "http", dir)],
        Some(&config),
        &[
            ("OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE", ""),
            ("OTEL_METRIC_EXPORT_INTERVAL", ""),
        ],
    );
    container.raw_report("users");
    assert_eq!(
        get(container.external(), "api.example.com", "/hello").0,
        "200"
    );
    let exported = wait(|| {
        [&cumulative, &delta]
            .iter()
            .all(|receiver| {
                receiver
                    .metrics("encore.runtime", "encore.process.cpu.time")
                    .len()
                    >= 2
                    && !receiver
                        .metrics("encore.runtime", "http.server.request.duration")
                        .is_empty()
            })
            .then_some(())
    });
    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(
        exported.is_some(),
        "missing CPU or request metrics; stderr:\n{stderr}"
    );

    for (receiver, expected) in [
        (&cumulative, AggregationTemporality::Cumulative),
        (&delta, AggregationTemporality::Delta),
    ] {
        let cpu = receiver.metrics("encore.runtime", "encore.process.cpu.time");
        assert_cpu_temporality(&cpu, expected);
        for metric in receiver.metrics("encore.runtime", "encore.process.memory.usage") {
            let Some(metric::Data::Sum(sum)) = metric.data else {
                panic!("memory usage is not an up-down counter: {metric:?}");
            };
            assert!(!sum.is_monotonic);
            assert_eq!(
                sum.aggregation_temporality,
                AggregationTemporality::Cumulative as i32
            );
        }
        for metric in receiver.metrics("encore.runtime", "http.server.request.duration") {
            let Some(metric::Data::Histogram(histogram)) = metric.data else {
                panic!("request duration is not a histogram: {metric:?}");
            };
            assert_eq!(histogram.aggregation_temporality, expected as i32);
            assert!(histogram.data_points.iter().any(|point| point.count > 0));
        }
    }
}

#[test]
fn supervisor_process_metrics_include_otel_resource_attributes() {
    let receiver = otlp_metrics::Receiver::start();
    let config = receiver.runtime(Duration::from_millis(200));
    let mut container = Container::start_with(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&config),
        &[(
            "OTEL_RESOURCE_ATTRIBUTES",
            "cloud.region=europe-west1,custom.attribute=retained,service.name=must-not-override",
        )],
    );
    container.wait_until_up("users");
    let resource = wait(|| receiver.supervisor_resource());
    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let resource = resource.expect("supervisor process metrics were not exported");
    assert_eq!(
        resource.get("cloud.region").map(String::as_str),
        Some("europe-west1")
    );
    assert_eq!(
        resource.get("custom.attribute").map(String::as_str),
        Some("retained")
    );
    assert_eq!(
        resource.get("service.name").map(String::as_str),
        Some("users")
    );
    assert!(resource.contains_key("service.instance.id"), "{resource:?}");
}

#[test]
fn the_last_process_metrics_are_collected_before_the_processes_stop() {
    let receiver = otlp_metrics::Receiver::start();
    // No collection but the last.
    let config = receiver.runtime(Duration::from_secs(600));
    let mut container = Container::start(
        |dir| vec![fixture_process("users", "service", dir)],
        Some(&config),
    );
    container.wait_until_up("users");
    // Past a status poll, so the supervisor knows the processes' pids.
    std::thread::sleep(Duration::from_millis(1500));
    container.signal("TERM");
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let got = receiver.seen();
    assert_eq!(
        got.get("users"),
        Some(&otlp_metrics::both()),
        "{got:?}; stderr:\n{stderr}"
    );
}

// --- gateway programs ---

#[test]
fn the_edge_fronts_a_gateway_program_and_serves_the_other_gateways() {
    let runtime = signing(with_gateways(
        runtime(&["users", "edge"]),
        &["api", "edge"],
        &["api", "edge"],
    ));
    let mut container = Container::start_with(
        |dir| {
            vec![
                fixture_process("users", "service", dir),
                program_process("edge", dir),
            ]
        },
        Some(&runtime),
        &[("ENCORE_TEST_SIGNING_KEY", "secret")],
    );
    container.wait_until_up("users");
    let program = container.raw_report("edge");

    // Behind the front, on a socket of its own, serving its own gateway.
    assert!(
        program["listen"].as_str().unwrap().starts_with("unix:"),
        "{program}"
    );
    assert_eq!(program["behind_front"], "1");
    assert_eq!(program["hosted_gateways"], serde_json::json!(["gw:edge"]));
    // The signing service answers it, and it holds no key.
    let verdict = program["signing"].as_str().unwrap();
    assert!(verdict.starts_with("Refused"), "{verdict}");
    assert_eq!(program["keys"], serde_json::json!([]));

    // The front passes it its gateway's requests, and serves the others.
    let external = container.external();
    assert_eq!(
        get(external, "edge.example.com", "/anything"),
        ("200".to_string(), "program".to_string())
    );
    let (status, body) = get(external, "api.example.com", "/anything");
    assert_eq!(status, "404", "{body}");

    container.signal("TERM");
    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(dir.join("edge.stopped").exists(), "stderr:\n{stderr}");
}

#[test]
fn a_lone_gateway_program_owns_the_external_port_and_drains_first() {
    let runtime = with_gateways(runtime(&["users", "edge"]), &["api", "edge"], &["edge"]);
    let mut container = Container::start(
        |dir| {
            vec![
                fixture_process("users", "service", dir),
                program_process("edge", dir),
            ]
        },
        Some(&runtime),
    );
    container.wait_until_up("users");
    let program = container.raw_report("edge");
    let external = container.external();
    assert_eq!(
        program["listen"],
        format!("tcp:0.0.0.0:{}", external.port())
    );
    assert_eq!(program["behind_front"], serde_json::Value::Null);

    // Everything on the port is the program's, healthz too; the edge still
    // serves egress.
    assert_eq!(
        get(external, "anything.example.com", "/__encore/healthz"),
        ("200".to_string(), "program".to_string())
    );
    assert!(TcpStream::connect(container.egress()).is_ok());

    // It is told to drain first, and stopped after the services.
    container.signal("TERM");
    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let at = |marker: &str| -> u128 {
        marker_at(&dir, marker).unwrap_or_else(|| panic!("no {marker}; stderr:\n{stderr}"))
    };
    assert!(at("edge.draining") < at("users.stopped"));
    assert!(at("users.stopped") < at("edge.stopped"));
}

// --- gateway programs serving with the gateway core ---

/// `runtime`, `edge` routing `GET /hello` to `users` and `POST /orders` to
/// `orders`, in another container at `orders`, whose calls are signed with
/// the key from `ENCORE_TEST_SIGNING_KEY`.
fn with_edge_routes(mut runtime: pb::RuntimeConfig, orders: SocketAddr) -> pb::RuntimeConfig {
    let route = |path: &str, method: &str, service: &str| pb::gateway::Route {
        path: path.into(),
        methods: vec![method.into()],
        service: service.into(),
        service_path: String::new(),
    };
    let resources = runtime
        .infra
        .get_or_insert_default()
        .resources
        .get_or_insert_default();
    let edge = resources
        .gateways
        .iter_mut()
        .find(|g| g.encore_name == "edge")
        .unwrap();
    edge.routes = vec![
        route("/hello", "GET", "users"),
        route("/orders", "POST", "orders"),
    ];
    let deployment = runtime.deployment.get_or_insert_default();
    let key = signing(pb::RuntimeConfig::default())
        .deployment
        .unwrap()
        .auth_methods;
    deployment
        .service_discovery
        .get_or_insert_default()
        .services
        .insert(
            "orders".into(),
            pb::service_discovery::Location {
                base_url: format!("http://{orders}"),
                auth_methods: key,
            },
        );
    runtime
}

/// A service in another container: answers each request `200`, with its
/// head as the body, sending each head it took on.
fn other_container() -> (SocketAddr, std::sync::mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (heads, seen) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            let head = read_head(&mut conn);
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{head}",
                head.len()
            );
            let _ = conn.write_all(answer.as_bytes());
            let _ = heads.send(head);
        }
    });
    (addr, seen)
}

/// The status and body of the answer to `request`, a head without its
/// `connection` header, made to `addr`.
fn send(addr: SocketAddr, request: &str) -> (String, String) {
    let mut conn = TcpStream::connect(addr).unwrap();
    conn.write_all(format!("{request}connection: close\r\n\r\n").as_bytes())
        .unwrap();
    let mut answer = String::new();
    conn.read_to_string(&mut answer).unwrap();
    let status = answer.split(' ').nth(1).unwrap_or(&answer).to_string();
    let body = answer
        .split_once("\r\n\r\n")
        .map_or("", |(_, body)| body)
        .to_string();
    (status, body)
}

#[test]
fn a_gateway_program_serves_behind_the_front_and_signs_through_the_supervisor() {
    let (orders, orders_seen) = other_container();
    let runtime = with_edge_routes(
        signing(with_gateways(
            runtime(&["users", "edge"]),
            &["api", "edge"],
            &["api", "edge"],
        )),
        orders,
    );
    let mut container = Container::start_with(
        |dir| {
            vec![
                fixture_process("users", "http", dir),
                gateway_process("edge", dir),
            ]
        },
        Some(&runtime),
        &[("ENCORE_TEST_SIGNING_KEY", "secret")],
    );
    let program = container.raw_report("edge");
    assert!(
        program["listen"].as_str().unwrap().starts_with("unix:"),
        "{program}"
    );
    container.raw_report("users");
    let external = container.external();

    // The front passes the program the client's address, which it trusts
    // from the front alone, over what a client claims.
    let (status, body) = send(
        external,
        "GET /hello HTTP/1.1\r\nhost: edge.example.com\r\nx-encore-client-ip: 203.0.113.9\r\n",
    );
    assert_eq!(status, "200", "{body}");
    assert!(body.starts_with("get /hello "), "{body}");
    assert!(body.contains("x-forwarded-for: 127.0.0.1\r\n"), "{body}");
    assert!(
        body.contains("x-forwarded-host: edge.example.com\r\n"),
        "{body}"
    );
    assert!(!body.contains("203.0.113.9"), "{body}");
    assert!(!body.contains("x-encore-client-ip"), "{body}");

    // To another container, signed by the supervisor's signing service.
    let (status, body) = send(
        external,
        "POST /orders HTTP/1.1\r\nhost: edge.example.com\r\ncontent-length: 0\r\n",
    );
    assert_eq!(status, "200", "{body}");
    let head = orders_seen.recv_timeout(TIMEOUT).unwrap();
    assert!(head.contains("x-encore-service: orders\r\n"), "{head}");
    assert!(
        head.contains("x-encore-meta-svc-auth-method: encore-auth\r\n"),
        "{head}"
    );
    assert!(head.contains("x-encore-meta-svc-auth: "), "{head}");

    container.signal("TERM");
    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    assert!(dir.join("edge.stopped").exists(), "stderr:\n{stderr}");
}

/// A call for `users` from `billing` in another container, signed with
/// `key`, as raw header lines.
fn signed_call(key: &str) -> String {
    use encore_reqauth::svcauth::{EncoreAuth, EncoreAuthKey, ServiceAuthMethod};
    let mut headers = http::HeaderMap::new();
    headers.insert("x-encore-service", "users".parse().unwrap());
    headers.insert(
        "x-encore-meta-caller",
        "api:billing.charge".parse().unwrap(),
    );
    let method = EncoreAuth::new(
        String::new(),
        String::new(),
        vec![EncoreAuthKey {
            key_id: 1,
            data: Box::new(key.as_bytes().to_vec()),
        }],
    );
    method
        .sign(&mut headers, std::time::SystemTime::now())
        .unwrap();
    headers.insert(
        "x-encore-meta-svc-auth-method",
        method.name().parse().unwrap(),
    );
    headers
        .iter()
        .map(|(name, value)| format!("{name}: {}\r\n", value.to_str().unwrap()))
        .collect()
}

#[test]
fn a_lone_gateway_program_serves_the_external_port() {
    let (orders, _) = other_container();
    let runtime = with_edge_routes(
        signing(with_gateways(
            runtime(&["users", "edge"]),
            &["api", "edge"],
            &["edge"],
        )),
        orders,
    );
    let mut container = Container::start_with(
        |dir| {
            vec![
                fixture_process("users", "http", dir),
                gateway_process("edge", dir),
            ]
        },
        Some(&runtime),
        &[("ENCORE_TEST_SIGNING_KEY", "secret")],
    );
    let external = container.external();
    let program = container.raw_report("edge");
    assert_eq!(
        program["listen"],
        format!("tcp:0.0.0.0:{}", external.port())
    );
    container.raw_report("users");

    // Healthz is the program's: the services beside it, not its own.
    let (status, body) = get(external, "anything.example.com", "/__encore/healthz");
    assert_eq!(status, "200", "{body}");
    let health: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        health["details"]["services"],
        serde_json::json!({"users": true})
    );

    // A client is who connected, whatever it says.
    let (status, body) = send(
        external,
        "GET /hello HTTP/1.1\r\nhost: edge.example.com\r\nx-encore-client-ip: 203.0.113.9\r\n",
    );
    assert_eq!(status, "200", "{body}");
    assert!(body.contains("x-forwarded-for: 127.0.0.1\r\n"), "{body}");
    assert!(!body.contains("203.0.113.9"), "{body}");

    // A call from another container, verified by the signing service, with
    // the key only the supervisor holds: it reaches its service vouched for.
    let (status, body) = send(
        external,
        &format!(
            "GET /hello HTTP/1.1\r\nhost: container\r\n{}",
            signed_call("secret")
        ),
    );
    assert_eq!(status, "200", "{body}");
    assert!(
        body.contains("x-encore-meta-caller: api:billing.charge\r\n"),
        "{body}"
    );
    assert!(
        body.contains("x-encore-meta-svc-auth-method: noop\r\n"),
        "{body}"
    );
    // One signed with another key, or none, is refused.
    for call in [
        signed_call("forged"),
        "x-encore-service: users\r\n".to_string(),
    ] {
        let (status, body) = send(
            external,
            &format!("GET /hello HTTP/1.1\r\nhost: container\r\n{call}"),
        );
        assert_eq!(status, "401", "{body}");
    }

    // It drains first, serving while healthz fails, and is stopped after
    // the services.
    container.signal("TERM");
    let dir = container.dir.path().to_path_buf();
    let (code, stderr) = container.exit();
    assert_eq!(code, 0, "stderr:\n{stderr}");
    let at = |marker: &str| -> u128 {
        marker_at(&dir, marker).unwrap_or_else(|| panic!("no {marker}; stderr:\n{stderr}"))
    };
    assert!(at("edge.draining") < at("users.stopped"));
    assert!(at("users.stopped") < at("edge.stopped"));
    assert_eq!(
        std::fs::read_to_string(dir.join("edge.healthz")).unwrap(),
        "503"
    );
}
