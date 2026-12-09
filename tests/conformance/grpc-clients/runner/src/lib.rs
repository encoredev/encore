//! The runner of the conformance suite for generated gRPC clients
//! (`tests/conformance/grpc-clients`, whose README is the suite's spec): it
//! starts the reference servers and the special targets once per test
//! binary, runs a language's driver once per target, and assembles the
//! transcript `tests/conformance.rs` compares with `expected.txt`.
//!
//! The suite needs Go, to build the Go server, and each driver's own
//! toolchain, so it runs only when `ENCORE_GRPC_CONFORMANCE` is set; without
//! it every test is skipped, saying so. It is not a default member of the
//! workspace either, so a plain `cargo test` leaves it out.
//!
//! ```sh
//! ENCORE_GRPC_CONFORMANCE=1 cargo test -p encore-grpc-conformance
//! ENCORE_GRPC_CONFORMANCE=1 cargo test -p encore-grpc-conformance --test conformance ts_bun
//! ```
//!
//! The tonic server is built with cargo, or is the binary
//! `CONFORMANCE_TONIC_SERVER` names.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use expect_test;

/// The environment variable that runs the suite.
pub const ENABLE: &str = "ENCORE_GRPC_CONFORMANCE";

/// How long a driver may take for one target.
pub const DRIVER_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a driver may take for its first target, whose run builds it
/// (`cargo run`, `tsc`, `uv sync`), from nothing in a fresh checkout.
pub const FIRST_DRIVER_TIMEOUT: Duration = Duration::from_secs(900);

/// The suite's directory.
pub fn suite_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// The repository's root.
fn repo_root() -> PathBuf {
    suite_dir().ancestors().nth(3).unwrap().to_path_buf()
}

/// Whether the suite runs; says why not when it doesn't.
pub fn enabled() -> bool {
    if std::env::var_os(ENABLE).is_some() {
        return true;
    }
    eprintln!("skipping: set {ENABLE}=1 to run the gRPC clients' conformance suite");
    false
}

/// A target a driver is run against, as the README's "Targets" lists them.
pub struct Target {
    pub name: &'static str,
    /// The base URL the driver calls.
    pub url: String,
}

/// Everything the drivers are run against, started once.
pub struct Harness {
    /// In the README's order.
    pub targets: Vec<Target>,
    /// The PEM certificate of the CA the TLS servers' certificate is
    /// signed by.
    pub ca: PathBuf,
}

/// The harness, started by its first user; its files go under `work_dir`.
/// The servers it starts are stopped when the test binary exits.
pub fn harness(work_dir: &Path) -> &'static Harness {
    static HARNESS: OnceLock<Harness> = OnceLock::new();
    HARNESS.get_or_init(|| start(work_dir))
}

fn start(work_dir: &Path) -> Harness {
    let dir = work_dir.join(format!("grpc-conformance-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    WORK_DIR.set(dir.clone()).unwrap();
    // The test harness exits the process with `exit`, which runs this; an
    // interrupt reaches the servers with the rest of the process group.
    #[cfg(unix)]
    unsafe {
        libc::atexit(clean_up);
    }
    let certs = make_certs(&dir);
    let go = build_go_server(&dir);
    let tonic = build_tonic_server();

    let mut targets = Vec::new();
    for (stack, bin) in [("grpc-go", &go), ("connect-go", &go), ("tonic", &tonic)] {
        for tls in [false, true] {
            let mut cmd = Command::new(bin);
            cmd.args(["--stack", stack, "--listen", "127.0.0.1:0"]);
            if tls {
                cmd.arg("--cert").arg(&certs.cert);
                cmd.arg("--key").arg(&certs.key);
            }
            let addr = start_server(cmd);
            targets.push(match tls {
                false => Target {
                    name: leak(format!("{stack} h2c")),
                    url: format!("http://{addr}"),
                },
                true => Target {
                    name: leak(format!("{stack} tls")),
                    url: format!("https://{addr}"),
                },
            });
        }
    }
    for (name, serve) in [
        ("reset", reset as fn(TcpStream)),
        ("http502", http502),
        ("silent", silent),
    ] {
        let addr = serve_special(serve);
        targets.push(Target {
            name,
            url: format!("http://{addr}"),
        });
    }
    Harness {
        targets,
        ca: certs.ca,
    }
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// The files of the run's TLS: the CA's certificate, and the servers'
/// certificate and key.
struct Certs {
    ca: PathBuf,
    cert: PathBuf,
    key: PathBuf,
}

/// Makes a CA for the run, and a certificate it signs for `localhost` and
/// `127.0.0.1`, with the extensions the strictest of the clients' TLS
/// stacks (Python's `VERIFY_X509_STRICT`) want.
fn make_certs(dir: &Path) -> Certs {
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose,
        IsCa, KeyPair, KeyUsagePurpose,
    };

    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "Encore gRPC conformance CA");
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca = CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap();

    let mut params =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()]).unwrap();
    params
        .distinguished_name
        .push(DnType::CommonName, "localhost");
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &ca).unwrap();

    let certs = Certs {
        ca: dir.join("ca.pem"),
        cert: dir.join("cert.pem"),
        key: dir.join("key.pem"),
    };
    std::fs::write(&certs.ca, ca.pem()).unwrap();
    std::fs::write(&certs.cert, cert.pem()).unwrap();
    std::fs::write(&certs.key, key.serialize_pem()).unwrap();
    certs
}

/// Runs `cmd`, panicking with its output unless it succeeds, and answers
/// its stdout.
fn build(mut cmd: Command, what: &str) -> String {
    let out = cmd
        .output()
        .unwrap_or_else(|e| panic!("{what}: cannot run {:?}: {e}", cmd.get_program()));
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{what} failed:\n{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

/// Builds the Go server into `dir`.
fn build_go_server(dir: &Path) -> PathBuf {
    let bin = dir.join("grpc-conformance-server-go");
    let mut cmd = Command::new("go");
    cmd.arg("build")
        .arg("-o")
        .arg(&bin)
        .arg(".")
        .current_dir(suite_dir().join("servers/go"));
    build(cmd, "building the Go server");
    bin
}

/// Builds the tonic server, unless `CONFORMANCE_TONIC_SERVER` names one.
fn build_tonic_server() -> PathBuf {
    if let Some(bin) = std::env::var_os("CONFORMANCE_TONIC_SERVER") {
        return PathBuf::from(bin);
    }
    // cargo no longer holds the target directory's lock once it runs the
    // tests it built, so this builds where they were built.
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args([
        "build",
        "-p",
        "encore-grpc-conformance-server",
        "--message-format=json-render-diagnostics",
    ])
    .current_dir(repo_root());
    let messages = build(cmd, "building the tonic server");
    // Where it is, as cargo says.
    messages
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|m| {
            m["reason"] == "compiler-artifact"
                && m["target"]["name"] == "encore-grpc-conformance-server"
        })
        .and_then(|m| m["executable"].as_str().map(PathBuf::from))
        .expect("cargo built no encore-grpc-conformance-server")
}

/// The servers started, which are killed when the test binary exits.
static SERVERS: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Where the harness's files are, which are removed when the test binary
/// exits.
static WORK_DIR: OnceLock<PathBuf> = OnceLock::new();

#[cfg(unix)]
extern "C" fn clean_up() {
    if let Ok(mut servers) = SERVERS.lock() {
        for child in servers.iter_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    if let Some(dir) = WORK_DIR.get() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Starts a server and answers the address it says it listens at.
fn start_server(mut cmd: Command) -> String {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot start {cmd:?}: {e}"));
    let stdout = child.stdout.take().unwrap();
    SERVERS.lock().unwrap().push(child);

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        let _ = tx.send(lines.next());
        // Nothing more is expected, but a server must never block on it.
        for _ in lines {}
    });
    let line = match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(Some(Ok(line))) => line,
        Ok(other) => panic!("{cmd:?} printed no address: {other:?}"),
        Err(_) => panic!("{cmd:?} printed no address in 60s"),
    };
    match line.strip_prefix("listening ") {
        Some(addr) => addr.to_string(),
        None => panic!("{cmd:?} printed {line:?}, not where it listens"),
    }
}

/// Serves each connection to a new listener with `serve`, on a thread of
/// its own, and answers the listener's address.
fn serve_special(serve: fn(TcpStream)) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream));
        }
    });
    addr
}

/// `reset`: closes the connection with a zero linger, which resets it.
fn reset(stream: TcpStream) {
    let _ = socket2::SockRef::from(&stream).set_linger(Some(Duration::ZERO));
}

/// `http502`: an HTTP/1.1 server that answers every request `502 Bad
/// Gateway`, as a proxy in front of a broken backend does. The preface of
/// an HTTP/2 connection reads as a request line, so that is answered too.
fn http502(stream: TcpStream) {
    const BODY: &str = "Bad Gateway";
    let mut reader = BufReader::new(&stream);
    let mut writer = &stream;
    loop {
        // A request's head, ended by an empty line.
        let mut content_length = 0;
        let mut close = false;
        let mut first = true;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let line = line.trim_end();
            if line.is_empty() {
                if first {
                    continue;
                }
                break;
            }
            first = false;
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                } else if name.eq_ignore_ascii_case("connection") {
                    close = value.eq_ignore_ascii_case("close");
                }
            }
        }
        // Its body, unread.
        if std::io::copy(
            &mut (&mut reader).take(content_length),
            &mut std::io::sink(),
        )
        .is_err()
        {
            return;
        }
        let response = format!(
            "HTTP/1.1 502 Bad Gateway\r\ncontent-type: text/plain\r\ncontent-length: {}\r\n\r\n{BODY}",
            BODY.len()
        );
        if writer.write_all(response.as_bytes()).is_err() || close {
            return;
        }
    }
}

/// `silent`: reads what arrives until the client closes, and never writes.
fn silent(mut stream: TcpStream) {
    let _ = std::io::copy(&mut stream, &mut std::io::sink());
}

/// What one run of a driver did.
struct Run {
    status: Option<ExitStatus>,
    stdout: String,
    stderr: String,
}

/// Runs `cmd` until it exits or `timeout` passes, when it is killed with
/// the processes it started.
fn run(mut cmd: Command, timeout: Duration) -> Run {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A group of its own, so that what it starts is killed with it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("cannot run {cmd:?}: {e}"));
    let read = |mut r: Box<dyn std::io::Read + Send>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        })
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => break None,
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    // Whatever it left behind holds its stdout and stderr open.
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
    Run {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

/// `expected.txt`'s transcript of each target.
fn expected() -> BTreeMap<String, String> {
    let text = std::fs::read_to_string(suite_dir().join("expected.txt")).unwrap();
    let mut sections = BTreeMap::new();
    let mut current: Option<(String, String)> = None;
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("== ").and_then(|l| l.strip_suffix(" ==")) {
            sections.extend(current.take());
            current = Some((name.to_string(), String::new()));
        } else if let Some((_, body)) = &mut current {
            body.push_str(line);
            body.push('\n');
        }
    }
    sections.extend(current);
    sections
}

/// What a driver did against every target.
pub struct Transcript {
    /// Each target's heading and the driver's stdout.
    pub text: String,
    /// The targets the driver failed on, by exiting with an error or
    /// timing out, and how.
    pub failed: Vec<String>,
}

impl Harness {
    /// Runs the driver `tests/conformance/grpc-clients/<lang>/run`, with
    /// `variant` as its argument if given, against every target, and answers
    /// its transcript. The stderr of a run that fails, or whose transcript
    /// is not the expected one, is printed.
    pub fn transcript(&self, lang: &str, variant: Option<&str>) -> Transcript {
        let dir = suite_dir().join(lang);
        let driver = dir.join("run");
        assert!(
            driver.is_file(),
            "there is no driver: {} does not exist",
            driver.display()
        );
        let label = match variant {
            Some(v) => format!("{lang} {v}"),
            None => lang.to_string(),
        };
        // A driver's variants share its directory, which its `run` installs
        // and builds in (the TypeScript driver's `bun install`), so the tests
        // of variants run one at a time.
        static VARIANTS: Mutex<()> = Mutex::new(());
        let _one = variant.map(|_| VARIANTS.lock().unwrap_or_else(|e| e.into_inner()));
        let expected = expected();
        let mut transcript = Transcript {
            text: String::new(),
            failed: Vec::new(),
        };
        for (i, target) in self.targets.iter().enumerate() {
            let timeout = if i == 0 {
                FIRST_DRIVER_TIMEOUT
            } else {
                DRIVER_TIMEOUT
            };
            let mut cmd = Command::new(&driver);
            cmd.args(variant)
                .current_dir(&dir)
                .env("CONFORMANCE_TARGET", target.name)
                .env("CONFORMANCE_URL", &target.url)
                .env("CONFORMANCE_CA", &self.ca)
                .env("SSL_CERT_FILE", &self.ca)
                .env("NODE_EXTRA_CA_CERTS", &self.ca);
            let run = run(cmd, timeout);

            let text = &mut transcript.text;
            text.push_str(&format!("== {} ==\n", target.name));
            text.push_str(&run.stdout);
            if !run.stdout.is_empty() && !run.stdout.ends_with('\n') {
                text.push('\n');
            }

            let failed = match run.status {
                None => Some(format!("timed out after {}s", timeout.as_secs())),
                Some(status) if !status.success() => Some(format!("exited with {status}")),
                _ => None,
            };
            if let Some(how) = &failed {
                transcript.failed.push(format!("{}: {how}", target.name));
            }
            let what = failed.or_else(|| {
                (expected.get(target.name) != Some(&run.stdout))
                    .then(|| "printed a transcript that differs".to_string())
            });
            if let Some(what) = what {
                eprintln!(
                    "--- the {label} driver against {} ({}) {what}; its stderr:\n{}",
                    target.name, target.url, run.stderr
                );
            }
        }
        transcript
    }
}
