//! An Encore v1 app's baseline: what its exposed endpoints answer and whether
//! each service's tests pass, on the bundled Encore v1, before anything is
//! changed. What the upgraded app is checked against.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Child;
use tokio_util::sync::CancellationToken;

use super::checks::tests_ran;
use super::record::{Event, Smoke, V1Tests};
use super::v1meta::{Access, V1App, V1Service};
use super::v1rules::Lang;

/// How long the app has to answer on Encore v1, building included.
const START_TIMEOUT: Duration = Duration::from_secs(120);

/// How long a smoke request has.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a service's tests have.
const TESTS_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// How many of the app's last output lines a failed start is described with.
const OUTPUT_LINES: usize = 40;

/// The requests a service's smoke check starts with: a GET for each exposed,
/// not raw endpoint that takes only GET (and HEAD) and has no path
/// parameters. One that takes another method too is left out, as a GET to it
/// may change data or call other systems, and a raw one, which may do
/// anything. Status 0: what Encore v1 answers is recorded.
pub(crate) fn smoke_candidates(svc: &V1Service) -> Vec<Smoke> {
    svc.endpoints
        .iter()
        .filter(|e| e.access != Access::Private && !e.raw)
        .filter(|e| {
            !e.path
                .split('/')
                .any(|segment| segment.starts_with([':', '*', '!']))
        })
        .filter(|e| {
            e.methods.iter().any(|m| m == "GET")
                && e.methods.iter().all(|m| m == "GET" || m == "HEAD")
        })
        .map(|e| Smoke {
            method: "GET".to_string(),
            path: e.path.clone(),
            body: None,
            status: 0,
        })
        .collect()
}

/// Runs the app on the bundled Encore v1 and sends each service its smoke
/// requests, then runs each service's tests: one [`Event::V1Baseline`] per
/// service. None when `cancel` says to stop first.
pub(super) async fn run(
    app_root: &Path,
    app: &V1App,
    lang: Lang,
    environ: &[String],
    cancel: &CancellationToken,
) -> Result<Option<Vec<Event>>, String> {
    let bin = crate::v1::binary()
        .await
        .map_err(|e| format!("install Encore v1: {e:#}"))?;
    baseline_in(&bin, app_root, app, lang, environ, cancel).await
}

async fn baseline_in(
    bin: &Path,
    dir: &Path,
    app: &V1App,
    lang: Lang,
    environ: &[String],
    cancel: &CancellationToken,
) -> Result<Option<Vec<Event>>, String> {
    let mut smoke: Vec<Vec<Smoke>> = app.services.iter().map(smoke_candidates).collect();
    let mut detail = String::new();
    if smoke.iter().any(|requests| !requests.is_empty()) {
        match Serving::start(bin, dir, environ, cancel).await {
            Ok(None) => return Ok(None),
            Ok(Some(serving)) => {
                for request in smoke.iter_mut().flatten() {
                    if cancel.is_cancelled() {
                        serving.stop().await;
                        return Ok(None);
                    }
                    request.status = serving.send(request).await;
                }
                serving.stop().await;
            }
            Err(why) => detail = why,
        }
    }
    let mut events = Vec::new();
    for (svc, smoke) in app.services.iter().zip(smoke) {
        let tests = match has_tests(&dir.join(&svc.root), lang) {
            false => None,
            true => match test(bin, dir, &svc.root, lang, environ, cancel).await {
                Some(tests) => Some(tests),
                None => return Ok(None),
            },
        };
        events.push(Event::V1Baseline {
            service: svc.name.clone(),
            smoke,
            tests,
            detail: detail.clone(),
        });
    }
    Ok(Some(events))
}

/// The app running on Encore v1 (`encore run`), on a port of its own.
struct Serving {
    child: Child,
    port: u16,
    client: reqwest::Client,
}

impl Serving {
    /// Starts the app and waits for it to answer. None when `cancel` says to
    /// stop first; why not when it doesn't answer.
    async fn start(
        bin: &Path,
        dir: &Path,
        environ: &[String],
        cancel: &CancellationToken,
    ) -> Result<Option<Serving>, String> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .map_err(|e| format!("find a free port: {e}"))?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("make an HTTP client: {e}"))?;
        let port_arg = format!("--port={port}");
        let mut child = crate::v1::command_in(
            bin,
            &["run", &port_arg, "--browser=never", "--watch=false"],
            environ,
        )
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("the app could not be started on Encore v1: {e}"))?;
        let output = Arc::new(Mutex::new(VecDeque::new()));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(tokio::spawn(keep_lines(out, output.clone())));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(tokio::spawn(keep_lines(err, output.clone())));
        }
        let mut serving = Serving {
            child,
            port,
            client,
        };
        // The app's last lines, once what it wrote before it exited is read.
        let tail = async |readers: Vec<tokio::task::JoinHandle<()>>| {
            for reader in readers {
                let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
            }
            let lines = output.lock().expect("output poisoned");
            lines.iter().cloned().collect::<Vec<_>>().join("\n")
        };
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if cancel.is_cancelled() {
                serving.stop().await;
                return Ok(None);
            }
            if let Ok(Some(status)) = serving.child.try_wait() {
                return Err(format!(
                    "the app exited on Encore v1 ({status}) before it answered:\n{}",
                    tail(std::mem::take(&mut readers)).await
                ));
            }
            // The port is bound before the app is built, and answered by
            // Encore v1's proxy before the app listens: an answer that isn't
            // the proxy's says it's up.
            let url = format!("http://127.0.0.1:{port}/");
            let probe = serving
                .client
                .get(&url)
                .timeout(Duration::from_secs(2))
                .send();
            if let Ok(response) = probe.await
                && !matches!(response.status().as_u16(), 502..=504)
            {
                return Ok(Some(serving));
            }
            if Instant::now() >= deadline {
                serving.stop().await;
                return Err(format!(
                    "the app didn't answer on Encore v1 within {} s:\n{}",
                    START_TIMEOUT.as_secs(),
                    tail(std::mem::take(&mut readers)).await
                ));
            }
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    }

    /// Sends a smoke request: the status it was answered with, 0 for none.
    async fn send(&self, request: &Smoke) -> u16 {
        let Ok(method) = reqwest::Method::from_bytes(request.method.as_bytes()) else {
            return 0;
        };
        let url = format!("http://127.0.0.1:{}{}", self.port, request.path);
        let mut builder = self.client.request(method, url);
        if let Some(body) = &request.body {
            builder = builder
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        match builder.send().await {
            Ok(response) => response.status().as_u16(),
            Err(_) => 0,
        }
    }

    /// Stops the app, and waits for it to exit.
    async fn stop(mut self) {
        let _ = self.child.kill().await;
    }
}

/// Keeps the last [`OUTPUT_LINES`] lines `from` writes.
async fn keep_lines(from: impl AsyncRead + Unpin, into: Arc<Mutex<VecDeque<String>>>) {
    let mut lines = BufReader::new(from).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut kept = into.lock().expect("output poisoned");
        if kept.len() == OUTPUT_LINES {
            kept.pop_front();
        }
        kept.push_back(line);
    }
}

/// Runs a service's tests on Encore v1 (`encore test`). None when `cancel`
/// says to stop first.
async fn test(
    bin: &Path,
    dir: &Path,
    root: &str,
    lang: Lang,
    environ: &[String],
    cancel: &CancellationToken,
) -> Option<V1Tests> {
    let pattern = match root.trim_matches('/') {
        "" => "./...".to_string(),
        root => format!("./{root}/..."),
    };
    // The test runner's filter: the directory as a path, so that `hello`
    // doesn't run `helloworld`'s tests too.
    let filter = format!("./{}/", root.trim_matches('/'));
    let args: Vec<&str> = match lang {
        Lang::Go => vec!["test", "-v", "-count=1", &pattern],
        Lang::TypeScript if root.trim_matches('/').is_empty() => vec!["test"],
        Lang::TypeScript => vec!["test", &filter],
    };
    let output = crate::v1::command_in(bin, &args, environ)
        .env("CI", "true")
        .env("NO_COLOR", "1")
        .env("FORCE_COLOR", "0")
        .current_dir(dir)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::select! {
        _ = cancel.cancelled() => return None,
        output = tokio::time::timeout(TESTS_TIMEOUT, output) => output,
    };
    Some(match output {
        Ok(Ok(output)) => {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            V1Tests {
                passed: output.status.success(),
                ran: tests_ran(&text).unwrap_or(0),
            }
        }
        Ok(Err(_)) | Err(_) => V1Tests {
            passed: false,
            ran: 0,
        },
    })
}

/// Whether `dir` has test files of `lang` in it, outside `node_modules` and
/// hidden directories.
fn has_tests(dir: &Path, lang: Lang) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            return false;
        };
        if kind.is_dir() {
            return name != "node_modules"
                && !name.starts_with('.')
                && has_tests(&entry.path(), lang);
        }
        match lang {
            Lang::Go => name.ends_with("_test.go"),
            Lang::TypeScript => {
                [".test.", ".spec."].iter().any(|m| name.contains(m))
                    && [".ts", ".tsx", ".js", ".jsx", ".mts", ".mjs", ".cts", ".cjs"]
                        .iter()
                        .any(|ext| name.ends_with(ext))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::migrate::v1meta::{Access, V1Endpoint};

    fn endpoint(name: &str, methods: &[&str], path: &str, access: Access) -> V1Endpoint {
        V1Endpoint {
            name: name.into(),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            path: path.into(),
            access,
            raw: false,
        }
    }

    #[test]
    fn smoke_candidates_are_gets_of_exposed_routes_without_parameters_or_raw_handlers() {
        let svc = V1Service {
            name: "hello".into(),
            root: "hello".into(),
            endpoints: vec![
                endpoint("list", &["GET"], "/hello", Access::Public),
                endpoint("both", &["GET", "POST"], "/both", Access::Public),
                endpoint("any", &["*"], "/any", Access::Public),
                endpoint("head", &["GET", "HEAD"], "/head", Access::Public),
                endpoint("create", &["POST"], "/hello", Access::Auth),
                endpoint("put", &["PUT"], "/put", Access::Public),
                endpoint("one", &["GET"], "/hello/:name", Access::Public),
                endpoint("all", &["GET"], "/files/*path", Access::Public),
                endpoint("rest", &["GET"], "/!fallback", Access::Public),
                endpoint("inner", &["POST"], "/hello.inner", Access::Private),
                V1Endpoint {
                    raw: true,
                    ..endpoint("callback", &["GET"], "/callback", Access::Public)
                },
            ],
            calls: vec![],
        };
        let get = |path: &str| Smoke {
            method: "GET".into(),
            path: path.into(),
            body: None,
            status: 0,
        };
        assert_eq!(smoke_candidates(&svc), vec![get("/hello"), get("/head")]);
    }

    #[test]
    fn only_a_directory_with_test_files_has_tests() {
        let dir = tempfile::tempdir().unwrap();
        let svc = dir.path().join("hello");
        std::fs::create_dir_all(svc.join("node_modules/x")).unwrap();
        std::fs::write(svc.join("hello.ts"), "").unwrap();
        std::fs::write(svc.join("node_modules/x/a.test.ts"), "").unwrap();
        assert!(!has_tests(&svc, Lang::TypeScript));
        std::fs::create_dir_all(svc.join("sub")).unwrap();
        std::fs::write(svc.join("sub/hello.spec.ts"), "").unwrap();
        assert!(has_tests(&svc, Lang::TypeScript));
        assert!(!has_tests(&svc, Lang::Go));
        std::fs::write(svc.join("hello_test.go"), "").unwrap();
        assert!(has_tests(&svc, Lang::Go));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_app_that_exits_is_described_with_what_it_said_last() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("encore");
        std::fs::write(
            &bin,
            "#!/bin/sh\necho building\necho 'hello/hello.ts:3:1: error: unexpected token' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let why = Serving::start(&bin, dir.path(), &[], &CancellationToken::new())
            .await
            .err()
            .expect("it doesn't start");
        assert!(why.contains("exited on Encore v1"), "{why}");
        assert!(why.contains("building"), "{why}");
        assert!(
            why.contains("hello/hello.ts:3:1: error: unexpected token"),
            "{why}"
        );
    }

    /// Needs the network (installs Encore v1, `encore.dev` and vitest) and Node.js:
    /// `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn baselines_an_app_on_the_bundled_v1() {
        let dir = tempfile::Builder::new().prefix("v1app-").tempdir().unwrap();
        let root = dir.path();
        let write = |file: &str, text: &str| {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("encore.app", r#"{"id": "", "lang": "typescript"}"#);
        write(".gitignore", "node_modules\n");
        write(
            "package.json",
            r#"{"name": "app", "type": "module", "scripts": {"test": "vitest"},
                "dependencies": {"encore.dev": "^1.46.0"}, "devDependencies": {"vitest": "^3"}}"#,
        );
        // Not the service's: a directory whose name starts with its.
        write(
            "helloworld/other.test.ts",
            "import { test, expect } from \"vitest\";\ntest(\"fails\", () => expect(1).toBe(2));\n",
        );
        write(
            "hello/hello.test.ts",
            "import { test, expect } from \"vitest\";\ntest(\"adds\", () => expect(1 + 1).toBe(2));\n",
        );
        write(
            "hello/encore.service.ts",
            "import { Service } from \"encore.dev/service\";\nexport default new Service(\"hello\");\n",
        );
        write(
            "hello/hello.ts",
            "import { api } from \"encore.dev/api\";\n\
             export const hi = api({ expose: true, method: \"GET\", path: \"/hi\" }, async () => {});\n\
             export const echo = api({ expose: true, method: \"POST\", path: \"/echo\" },\n\
               async (p: { text: string }): Promise<{ text: string }> => p);\n",
        );
        for (cmd, args) in [
            ("git", &["init", "-q"][..]),
            ("npm", &["install", "--no-audit", "--no-fund"][..]),
        ] {
            let ok = std::process::Command::new(cmd)
                .args(args)
                .current_dir(root)
                .status()
                .unwrap()
                .success();
            assert!(ok, "{cmd} {args:?}");
        }
        let environ: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
        let app = crate::daemon::migrate::v1meta::read(root, &environ)
            .await
            .unwrap();
        let events = run(
            root,
            &app,
            Lang::TypeScript,
            &environ,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        let [
            Event::V1Baseline {
                service,
                smoke,
                tests,
                detail,
            },
        ] = &events[..]
        else {
            panic!("{events:?}");
        };
        assert_eq!(service, "hello");
        assert_eq!(detail, "");
        assert_eq!(
            *tests,
            Some(V1Tests {
                passed: true,
                ran: 1
            })
        );
        let statuses: Vec<(&str, &str, u16)> = smoke
            .iter()
            .map(|s| (s.method.as_str(), s.path.as_str(), s.status))
            .collect();
        assert_eq!(statuses, [("GET", "/hi", 200)]);
    }
}
