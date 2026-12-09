//! Integration tests for `encore::run`, `encore::start`, `encore::builder`,
//! and `encore::listen_addr`.

use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use encore_runtimecfg::pb;

const APP_ENV: &str = "ENCORE_RUN_TEST_APP";

fn runtime_config() -> String {
    let cfg = pb::RuntimeConfig {
        environment: Some(pb::Environment {
            app_id: "app".into(),
            env_name: "dev".into(),
            ..Default::default()
        }),
        deployment: Some(pb::Deployment {
            hosted_services: vec![pb::HostedService {
                name: "svc".into(),
                ..Default::default()
            }],
            graceful_shutdown: Some(pb::GracefulShutdown {
                total: Some(Duration::from_secs(5).try_into().unwrap()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    encore_runtimecfg::encoding::encode_env_value(&cfg)
}

fn free_addr() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().to_string()
}

fn is_app(name: &str) -> bool {
    std::env::var(APP_ENV).is_ok_and(|v| v == name)
}

#[test]
fn listen_addr_reads_env_vars() {
    if std::env::var_os(APP_ENV).is_some() {
        if !is_app("listen_addr_child") {
            return;
        }
        assert_eq!(encore::listen_addr(), "127.0.0.1:4321");
        return;
    }

    let status = Command::new(std::env::current_exe().unwrap())
        .args(["listen_addr_reads_env_vars", "--exact", "--test-threads=1"])
        .env(APP_ENV, "listen_addr_child")
        .env("ENCORE_LISTEN_ADDR", "127.0.0.1:4321")
        .env("PORT", "9000")
        .status()
        .unwrap();
    assert!(status.success(), "child failed: {status}");

    // Fallback to PORT and default 8080.
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["listen_addr_port_fallback", "--exact", "--test-threads=1"])
        .env(APP_ENV, "listen_addr_port")
        .env_remove("ENCORE_LISTEN_ADDR")
        .env("PORT", "9123")
        .status()
        .unwrap();
    assert!(status.success(), "port child failed: {status}");

    let status = Command::new(std::env::current_exe().unwrap())
        .args(["listen_addr_default", "--exact", "--test-threads=1"])
        .env(APP_ENV, "listen_addr_default")
        .env_remove("ENCORE_LISTEN_ADDR")
        .env_remove("PORT")
        .status()
        .unwrap();
    assert!(status.success(), "default child failed: {status}");
}

#[test]
fn listen_addr_port_fallback() {
    if !is_app("listen_addr_port") {
        return;
    }
    assert_eq!(encore::listen_addr(), "0.0.0.0:9123");
}

#[test]
fn listen_addr_default() {
    if !is_app("listen_addr_default") {
        return;
    }
    assert_eq!(encore::listen_addr(), "0.0.0.0:8080");
}

#[test]
fn run_serves_axum_router_and_drains_on_sigterm() {
    if is_app("run_axum") {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let app = Router::new().route("/hello", get(|| async { "hello from encore::run" }));
            encore::run(app).await.expect("encore::run");
        });
        return;
    }
    if std::env::var_os(APP_ENV).is_some() {
        return;
    }

    let addr = free_addr();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "run_serves_axum_router_and_drains_on_sigterm",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(APP_ENV, "run_axum")
        .env("ENCORE_RUNTIME_CONFIG", runtime_config())
        .env("ENCORE_LISTEN_ADDR", &addr)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/hello");
    let body = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            match client.get(&url).send().await {
                Ok(resp) => {
                    assert_eq!(resp.status(), 200);
                    break resp.text().await.unwrap();
                }
                Err(_) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(err) => panic!("server never became ready: {err}"),
            }
        }
    });
    assert_eq!(body, "hello from encore::run");

    #[cfg(unix)]
    {
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "encore::run exited with {}; stderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn run_without_signals_stops_on_shutdown_begin() {
    if is_app("run_without_signals") {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let app = Router::new().route("/ping", get(|| async { "pong" }));
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                encore::shutdown::begin(true);
            });
            encore::builder()
                .without_signals()
                .without_logging()
                .without_tracing()
                .run(app)
                .await
                .expect("encore::run without signals");
            println!("\nclean_return");
        });
        return;
    }
    if std::env::var_os(APP_ENV).is_some() {
        return;
    }

    let addr = free_addr();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "run_without_signals_stops_on_shutdown_begin",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(APP_ENV, "run_without_signals")
        .env("ENCORE_RUNTIME_CONFIG", runtime_config())
        .env("ENCORE_LISTEN_ADDR", &addr)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "child failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stdout.lines().any(|line| line.trim() == "clean_return"),
        "expected clean return from encore::run\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

static PLAN: encore::reqctx::Field<String> = encore::reqctx::Field::new("plan");

#[test]
fn run_without_tracing_keeps_the_request_context() {
    use encore::opentelemetry::trace::FutureExt as _;

    if is_app("run_reqctx") {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let app = Router::new().route(
                "/plan",
                get(|| async { PLAN.get().unwrap_or_else(|| "none".into()) }),
            );
            // Its own request, carrying the field as another service's call
            // would, then the shutdown.
            let addr = encore::listen_addr();
            tokio::spawn(async move {
                let mut headers = reqwest::header::HeaderMap::new();
                encore::reqctx::inject(&PLAN.context(&"pro".to_owned()).unwrap(), &mut headers);
                let client = reqwest::Client::new();
                let url = format!("http://{addr}/plan");
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                let plan = loop {
                    match client.get(&url).headers(headers.clone()).send().await {
                        Ok(resp) => break resp.text().await.unwrap(),
                        Err(_) if tokio::time::Instant::now() < deadline => {
                            tokio::time::sleep(Duration::from_millis(25)).await;
                        }
                        Err(err) => panic!("server never became ready: {err}"),
                    }
                };
                println!("\nplan={plan}");
                encore::shutdown::begin(true);
            });
            encore::builder()
                .without_signals()
                .without_logging()
                .without_tracing()
                .run(app)
                // Nothing of the test's own context reaches the handler.
                .with_context(encore::opentelemetry::Context::new())
                .await
                .expect("encore::run without tracing");
        });
        return;
    }
    if std::env::var_os(APP_ENV).is_some() {
        return;
    }

    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "run_without_tracing_keeps_the_request_context",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(APP_ENV, "run_reqctx")
        .env("ENCORE_RUNTIME_CONFIG", runtime_config())
        .env("ENCORE_LISTEN_ADDR", free_addr())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "child failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stdout.lines().any(|line| line.trim() == "plan=pro"),
        "the handler did not read the field\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn start_respects_without_logging_and_without_tracing() {
    if is_app("start_opt_out") {
        encore::builder()
            .without_logging()
            .without_tracing()
            .without_subscriptions()
            .start()
            .unwrap();
        // Global default subscriber was not installed, so setting our own succeeds.
        tracing::subscriber::set_global_default(tracing_subscriber::registry())
            .expect("global subscriber should still be unset");
        // Nor were the OpenTelemetry globals registered.
        assert!(!global_tracer_records());
        assert!(global_propagator_fields().is_empty());
        return;
    }
    if std::env::var_os(APP_ENV).is_some() {
        return;
    }

    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "start_respects_without_logging_and_without_tracing",
            "--exact",
            "--test-threads=1",
        ])
        .env(APP_ENV, "start_opt_out")
        .env("ENCORE_RUNTIME_CONFIG", runtime_config())
        .status()
        .unwrap();
    assert!(status.success(), "child failed: {status}");
}

/// Whether a span of the OpenTelemetry global tracer is a recorded one.
fn global_tracer_records() -> bool {
    use encore::opentelemetry::global;
    use encore::opentelemetry::trace::{Span as _, Tracer as _};
    global::tracer("app")
        .start("probe")
        .span_context()
        .is_valid()
}

fn global_propagator_fields() -> Vec<String> {
    encore::opentelemetry::global::get_text_map_propagator(|p| {
        p.fields().map(str::to_owned).collect()
    })
}

/// Runs this test again as the app `name`.
fn run_app(test: &str, name: &str) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--test-threads=1", "--nocapture"])
        .env(APP_ENV, name)
        .env("ENCORE_RUNTIME_CONFIG", runtime_config())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "child failed: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

#[test]
fn start_registers_encores_otel_globals() {
    use std::collections::HashMap;

    use encore::opentelemetry::global;
    use encore::opentelemetry::trace::{TraceContextExt as _, Tracer as _};

    if is_app("start_globals") {
        assert!(!global_tracer_records());
        encore::builder().without_subscriptions().start().unwrap();
        assert!(global_tracer_records());
        assert_eq!(global_propagator_fields(), ["traceparent", "tracestate"]);

        // The propagator reads the trace and the Request Context fields a
        // carrier holds.
        let mut headers = http::HeaderMap::new();
        encore::reqctx::inject(&PLAN.context(&"pro".to_owned()).unwrap(), &mut headers);
        let mut carrier: HashMap<String, String> = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap().to_owned()))
            .collect();
        carrier.insert(
            "traceparent".into(),
            "00-01010101010101010101010101010101-0202020202020202-01".into(),
        );
        let cx = global::get_text_map_propagator(|p| p.extract(&carrier));
        let remote = cx.span().span_context().clone();
        assert!(remote.is_remote());
        assert_eq!(
            remote.trace_id().to_string(),
            "01010101010101010101010101010101"
        );
        assert_eq!(PLAN.get_in(&cx).as_deref(), Some("pro"));

        // It writes the trace, and no Request Context field.
        let span = global::tracer("app").start_with_context("child", &cx);
        let cx = cx.with_span(span);
        let mut out = HashMap::new();
        global::get_text_map_propagator(|p| p.inject_context(&cx, &mut out));
        let mut keys: Vec<_> = out.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys.first(), Some(&"traceparent"));
        assert!(
            keys.iter()
                .all(|k| *k == "traceparent" || *k == "tracestate")
        );
        assert!(out["traceparent"].starts_with("00-01010101010101010101010101010101-"));
        return;
    }
    if std::env::var_os(APP_ENV).is_some() {
        return;
    }
    run_app("start_registers_encores_otel_globals", "start_globals");
}

#[test]
fn otel_globals_an_app_registers_after_start_are_kept() {
    use encore::opentelemetry::global;
    use encore::opentelemetry::propagation::TextMapCompositePropagator;
    use encore::opentelemetry::trace::noop::NoopTracerProvider;

    if is_app("app_globals") {
        encore::builder().without_subscriptions().start().unwrap();
        global::set_tracer_provider(NoopTracerProvider::new());
        global::set_text_map_propagator(TextMapCompositePropagator::new(vec![]));
        // A later start, such as the one that starts the subscriptions.
        encore::start().unwrap();
        assert!(!global_tracer_records());
        assert!(global_propagator_fields().is_empty());
        return;
    }
    if std::env::var_os(APP_ENV).is_some() {
        return;
    }
    run_app(
        "otel_globals_an_app_registers_after_start_are_kept",
        "app_globals",
    );
}
