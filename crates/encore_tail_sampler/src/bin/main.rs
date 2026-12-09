mod config;
mod files;
mod jwt;
mod lifecycle;
use axum::response::IntoResponse;
use encore_tail_sampler::TailSampler;
use http::{Method, StatusCode, header};
use std::{path::PathBuf, process::ExitCode};
use tokio_util::sync::CancellationToken;
use tonic_health::ServingStatus;

const SERVICES: [&str; 2] = [
    "opentelemetry.proto.collector.trace.v1.TraceService",
    "opentelemetry.proto.collector.logs.v1.LogsService",
];

fn arguments() -> Result<Option<(PathBuf, bool)>, ()> {
    let mut args = std::env::args_os().skip(1);
    let mut path = None;
    let mut check = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => {
                println!(
                    "encore-tail-sampler --config PATH [--check-config]\nReceives OTLP/gRPC and OTLP/HTTP protobuf traces and Encore payload logs.\n--check-config validates local configuration without binding or network access."
                );
                return Ok(None);
            }
            Some("--version" | "-V") => {
                println!("encore-tail-sampler {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            Some("--config") if path.is_none() => {
                path = Some(PathBuf::from(args.next().ok_or(())?))
            }
            Some("--check-config") if !check => check = true,
            _ => return Err(()),
        }
    }
    Ok(Some((path.ok_or(())?, check)))
}

#[tokio::main]
async fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn"))
        .format(|buf, record| {
            use std::io::Write;
            writeln!(buf, "{} {}", record.level(), record.args())
        })
        .init();
    let code = match arguments() {
        Err(()) => {
            eprintln!("usage: encore-tail-sampler --config PATH [--check-config]");
            2
        }
        Ok(None) => 0,
        Ok(Some((path, check))) => match config::Config::load(&path) {
            Err(error) => {
                eprintln!("configuration: {error}");
                2
            }
            Ok(prepared) if check => {
                drop(prepared);
                eprintln!("configuration: valid (local checks only)");
                0
            }
            Ok(prepared) => run(prepared).await,
        },
    };
    ExitCode::from(code)
}

async fn run(prepared: config::Prepared) -> u8 {
    let config::Prepared {
        listen,
        metrics_listen,
        resolver,
        sampler,
        server_grace,
        fixed,
        jwt,
    } = prepared;
    let not_serving_delay = sampler.not_serving_delay;
    let Ok(signal) = lifecycle::signals() else {
        eprintln!("runtime: signal registration failed");
        return 1;
    };
    let listener = match encore_tail_sampler::otlp::server::bind(listen).await {
        Ok(listener) => listener,
        Err(_) => {
            eprintln!("runtime: bind failed");
            return 1;
        }
    };
    let metrics_listener = if let Some(addr) = metrics_listen {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => Some(listener),
            Err(_) => {
                eprintln!("runtime: metrics bind failed");
                return 1;
            }
        }
    } else {
        None
    };
    let builder = TailSampler::builder(std::sync::Arc::new(resolver)).config(sampler);
    let started = if let Some(endpoint) = fixed {
        builder.spawn_multi_tenant_fixed_collector_services(&endpoint)
    } else if jwt {
        builder.spawn_multi_tenant_services()
    } else {
        builder.spawn_services()
    };
    let (mut pipeline, routes) = match started {
        Ok(result) => result,
        Err(_) => {
            eprintln!("runtime: pipeline startup failed");
            return 1;
        }
    };
    let metrics_server = metrics_listener.map(|listener| {
        let metrics = pipeline.metrics();
        let app = axum::Router::new().route(
            "/metrics",
            axum::routing::any(move |method: Method| async move {
                if method != Method::GET {
                    return (StatusCode::METHOD_NOT_ALLOWED, [(header::ALLOW, "GET")])
                        .into_response();
                }
                (
                    [(
                        header::CONTENT_TYPE,
                        "text/plain; version=0.0.4; charset=utf-8",
                    )],
                    metrics.prometheus_text(),
                )
                    .into_response()
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await })
    });
    let (health, service) = tonic_health::server::health_reporter();
    for name in SERVICES {
        health
            .set_service_status(name, ServingStatus::Serving)
            .await;
    }
    let shutdown = CancellationToken::new();
    let cancel = shutdown.clone();
    let mut server = tokio::spawn(encore_tail_sampler::otlp::server::serve_otlp(
        listener,
        routes,
        service,
        cancel,
        server_grace,
    ));
    eprintln!("runtime: ready");
    let (ended, mut failed) = lifecycle::supervise(&mut pipeline, &mut server, signal).await;
    for name in std::iter::once("").chain(SERVICES) {
        health
            .set_service_status(name, ServingStatus::NotServing)
            .await;
    }
    lifecycle::stop_transport(&shutdown, not_serving_delay, failed).await;
    if !ended && !matches!(server.await, Ok(Ok(()))) {
        failed = true;
        eprintln!("runtime: server shutdown failed");
    }
    drop(health);
    let report = pipeline.stop().await;
    if let Some(server) = metrics_server {
        server.abort();
        let _ = server.await;
    }
    lifecycle::shutdown_outcome(&report, failed, &mut std::io::stderr())
}
