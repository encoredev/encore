//! `encore-gateway`: a container's edge as a process of its own. Images do
//! not run it: their supervisor serves the edge itself (build ADR 0007). See
//! [`encore_gateway::container`].
//!
//! Configured by its runtime-config slice (`ENCORE_RUNTIME_CONFIG`), the
//! external listener's address (`ENCORE_LISTEN_ADDR`, else `0.0.0.0:$PORT`)
//! and the egress endpoint's (`ENCORE_EGRESS_LISTEN_ADDR`; none if unset).
//!
//! # Shutdown
//!
//! The first SIGTERM or SIGINT starts the drain: healthz answers 503, so load
//! balancers stop sending traffic, while requests are still served. The second
//! stops the gateway: it stops taking connections, and exits once the requests
//! in flight are done, or after [`IN_FLIGHT_BUDGET`]. The supervisor sends the
//! first as the container starts shutting down and the second once the
//! services have stopped. Without a second, the gateway stops once the drain
//! budget is spent: `ENCORE_K8S_GRACE_TERMINATION_SECONDS`, else 30s.
//! Stopped, it exports the edge spans it holds, for up to [`FLUSH_BUDGET`].
//!
//! [`IN_FLIGHT_BUDGET`]: encore_gateway::container::IN_FLIGHT_BUDGET
//! [`FLUSH_BUDGET`]: encore_gateway::edge::FLUSH_BUDGET

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use encore_gateway::container::{ContainerGateway, DrainHandle};
use encore_gateway::edge::EdgeConfig;
use encore_telemetry::console::{ConsoleWriter, Encoder, Record, TraceContext};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

/// Filters the gateway's logs, in `tracing`'s `EnvFilter` syntax.
const LOG_ENV: &str = "ENCORE_GATEWAY_LOG";
/// How long the last log lines may wait for stderr on exit.
const LOG_FLUSH: Duration = Duration::from_secs(1);
const LISTEN_ADDR_ENV: &str = "ENCORE_LISTEN_ADDR";
const EGRESS_LISTEN_ADDR_ENV: &str = "ENCORE_EGRESS_LISTEN_ADDR";
const K8S_GRACE_ENV: &str = "ENCORE_K8S_GRACE_TERMINATION_SECONDS";

const DEFAULT_PORT: u16 = 8080;
const DEFAULT_DRAIN_BUDGET: Duration = Duration::from_secs(30);

// Images run a static musl build, whose own malloc is slow when many threads
// allocate at once — which every proxy worker does, on every request.
#[cfg(target_env = "musl")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    let undumpable = make_undumpable();
    // `aws-lc-rs`, for dependencies that build TLS configurations without
    // naming a provider: rustls cannot pick one when `ring` is compiled in
    // too. See DEVELOPING.md.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("no rustls provider is installed before main");
    // Logs print on stderr, off the calling thread, in the Encore log format,
    // which the supervisor's log collector converts for the deploy target. A
    // line about a request carries its edge span.
    let logs = Arc::new(
        ConsoleWriter::new(Encoder::Json.with_env(|key| std::env::var(key).ok()))
            .with_context(current_span),
    );
    logs.flush_on_panic(LOG_FLUSH);
    tracing_subscriber::registry()
        .with(
            encore_telemetry::console::tracing::Layer::new(logs.clone())
                .with_scope(encore_telemetry::scope::RUNTIME)
                .with_filter(
                    EnvFilter::try_from_env(LOG_ENV).unwrap_or_else(|_| EnvFilter::new("info")),
                ),
        )
        .init();
    if let Err(err) = undumpable {
        tracing::warn!(
            "failed to mark process undumpable (signing keys in memory/environment may be \
             readable by same-user processes): {err}"
        );
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("failed to start async runtime: {err}");
            logs.flush(LOG_FLUSH);
            return ExitCode::FAILURE;
        }
    };
    let code = match runtime.block_on(run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err:#}");
            ExitCode::FAILURE
        }
    };
    logs.flush(LOG_FLUSH);
    code
}

async fn run() -> anyhow::Result<()> {
    let cfg = encore_runtimecfg::load_from_env()
        .context("failed to load runtime config")?
        .with_context(|| {
            format!(
                "no runtime config provided: set {}",
                encore_runtimecfg::RUNTIME_CONFIG_ENV
            )
        })?;
    let external = listen_addr()?;
    let egress = match std::env::var(EGRESS_LISTEN_ADDR_ENV) {
        Ok(addr) if !addr.is_empty() => Some(addr.parse::<SocketAddr>().with_context(|| {
            format!("invalid {EGRESS_LISTEN_ADDR_ENV} value {addr:?}: expected host:port")
        })?),
        _ => None,
    };

    let mut edge_config = EdgeConfig::from_runtime_config(&cfg);
    edge_config.resource.service_name = "encore.gateway".to_owned();
    let telemetry = edge_config.start(&tokio::runtime::Handle::current());
    let (gateway, warnings) = ContainerGateway::new(&cfg);
    let gateway = gateway.with_telemetry(telemetry);
    for warning in warnings {
        tracing::warn!("{warning}");
    }
    tracing::info!(
        external = %external,
        egress = egress.map(|a| a.to_string()),
        gateways = ?gateway.hosted_gateways(),
        "serving"
    );

    let (stop, stopped) = watch::channel(false);
    tokio::spawn(await_signals(gateway.drain_handle(), stop, drain_budget()));
    gateway.serve(external, egress, stopped).await?;
    tracing::info!("stopped");
    Ok(())
}

/// Puts `record` in the current span, unless it names one.
fn current_span(record: &mut Record) {
    if record.trace.is_some() {
        return;
    }
    record.trace = encore_telemetry::logs::current_trace_context().map(|span| TraceContext {
        trace_id: span.trace_id.to_bytes(),
        span_id: span.span_id.to_bytes(),
        sampled: span.trace_flags.map(|f| f.is_sampled()),
    });
}

/// Drain on the first signal; stop on the second, or once `budget` is spent.
async fn await_signals(drain: DrainHandle, stop: watch::Sender<bool>, budget: Duration) {
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        tracing::error!("could not install signal handlers; the gateway will not drain");
        return;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    drain.start();
    tracing::info!(
        budget_seconds = budget.as_secs(),
        "draining: healthz reports unavailable while requests are still served"
    );
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
        _ = tokio::time::sleep(budget) => tracing::info!("drain budget spent"),
    }
    tracing::info!("stopping");
    let _ = stop.send(true);
}

/// Keeps other processes of the same user from reading this one's memory and
/// `/proc/<pid>/environ`, where the signing keys are, and from attaching a
/// debugger to it.
#[cfg(target_os = "linux")]
fn make_undumpable() -> std::io::Result<()> {
    // SAFETY: PR_SET_DUMPABLE reads only its integer argument.
    let set = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong) };
    if set == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
fn make_undumpable() -> std::io::Result<()> {
    Ok(())
}

/// The external listener's address: `ENCORE_LISTEN_ADDR`, else all interfaces
/// on `$PORT`, else on 8080.
fn listen_addr() -> anyhow::Result<SocketAddr> {
    if let Ok(addr) = std::env::var(LISTEN_ADDR_ENV)
        && !addr.is_empty()
    {
        return addr.parse().with_context(|| {
            format!("invalid {LISTEN_ADDR_ENV} value {addr:?}: expected host:port")
        });
    }
    let port = match std::env::var("PORT") {
        Ok(port) if !port.is_empty() => port.parse::<u16>().with_context(|| {
            format!("invalid PORT value {port:?}: expected a valid port number")
        })?,
        _ => DEFAULT_PORT,
    };
    Ok(SocketAddr::from(([0, 0, 0, 0], port)))
}

fn drain_budget() -> Duration {
    std::env::var(K8S_GRACE_ENV)
        .ok()
        .and_then(|secs| secs.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_DRAIN_BUDGET)
}
