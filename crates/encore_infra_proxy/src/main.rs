//! `encore-infra-proxy`: the Postgres pooler a container runs when one of its
//! services uses SQL. See [`encore_infra_proxy`].
//!
//! Configured by its runtime-config slice (`ENCORE_RUNTIME_CONFIG`) and the
//! address it listens on (`ENCORE_LISTEN_ADDR`, else `127.0.0.1:9500`). It is
//! ready once it listens, whether or not its databases answer; a config it or
//! PgDog's checks refuse fails it before then.
//!
//! The first SIGTERM or SIGINT drains it: clients get a few seconds to finish
//! their transactions. The supervisor stops it after the services, so by then
//! its clients are gone. SIGHUP is ignored: the config has no files to reload.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use encore_telemetry::console::{ConsoleWriter, Encoder};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

/// Filters the proxy's logs, PgDog's included, in `tracing`'s `EnvFilter`
/// syntax.
const LOG_ENV: &str = "ENCORE_INFRA_PROXY_LOG";
/// How long the last log lines may wait for stderr on exit.
const LOG_FLUSH: Duration = Duration::from_secs(1);
const LISTEN_ADDR_ENV: &str = "ENCORE_LISTEN_ADDR";
const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:9500";

/// The worker threads' stacks: PgDog's own defaults. Its query parser
/// recurses deeply, and unoptimised futures are several times larger.
const STACK_SIZE: usize = if cfg!(debug_assertions) {
    8 * 1024 * 1024
} else {
    2 * 1024 * 1024
};

#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> ExitCode {
    let undumpable = make_undumpable();
    // `aws-lc-rs`, for dependencies that build TLS configurations without
    // naming a provider: rustls cannot pick one when `ring` is compiled in
    // too. See DEVELOPING.md.
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .expect("no rustls provider is installed before main");

    #[cfg(not(target_env = "msvc"))]
    let _ = tikv_jemalloc_ctl::background_thread::write(true);

    // Logs print on stderr, off the calling thread, in the Encore log format,
    // which the supervisor's log collector converts for the deploy target.
    // TODO: a context hook putting records in the current span, once there
    // are spans.
    let logs = Arc::new(ConsoleWriter::new(
        Encoder::Json.with_env(|key| std::env::var(key).ok()),
    ));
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
            "could not keep other processes from reading this one's memory and environment, \
             which hold the database passwords: {err}"
        );
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(STACK_SIZE)
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("starting the async runtime: {err}");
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
        .context("loading the runtime config")?
        .with_context(|| {
            format!(
                "no runtime config was provided: set {}",
                encore_runtimecfg::RUNTIME_CONFIG_ENV
            )
        })?;
    let addr = match std::env::var(LISTEN_ADDR_ENV) {
        Ok(addr) if !addr.is_empty() => addr,
        _ => DEFAULT_LISTEN_ADDR.to_string(),
    };
    let addr: SocketAddr = addr
        .parse()
        .with_context(|| format!("{LISTEN_ADDR_ENV} is {addr:?}, not host:port"))?;

    // For the certificates PgDog reads: a new directory only this user can
    // reach, under a name no one can guess, removed on the way out.
    let files = tempfile::Builder::new()
        .prefix("encore-infra-proxy-")
        .tempdir()
        .context("creating the directory for the certificates")?;
    let result = serve(&cfg, addr, files.path()).await;
    let _ = files.close();
    result
}

async fn serve(
    cfg: &encore_runtimecfg::pb::RuntimeConfig,
    addr: SocketAddr,
    files: &std::path::Path,
) -> anyhow::Result<()> {
    // It trusts every client, so only this machine's may reach it.
    anyhow::ensure!(
        addr.ip().is_loopback(),
        "{LISTEN_ADDR_ENV} is {addr}, but the infra proxy listens on loopback only"
    );
    let mut term = signal(SignalKind::terminate()).context("installing signal handlers")?;
    let mut int = signal(SignalKind::interrupt()).context("installing signal handlers")?;
    let mut hup = signal(SignalKind::hangup()).context("installing signal handlers")?;

    // The config first, through PgDog's own checks: a listener counts as
    // ready, so a config that fails must fail before it listens.
    let mut config = encore_infra_proxy::pgdog_config(cfg, files)?;
    config.check().context("checking PgDog's config")?;
    let databases: Vec<String> = config
        .config
        .databases
        .iter()
        .map(|db| db.name.clone())
        .collect();
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("listening on {addr}"))?;
    let listen = listener
        .local_addr()
        .context("reading the listen address")?;
    tracing::info!(listen = %listen, databases = ?databases, "serving");

    let served = pgdog::embed::serve(config, listener);
    tokio::pin!(served);
    loop {
        tokio::select! {
            result = &mut served => return result.map_err(pgdog_error),
            _ = term.recv() => break,
            _ = int.recv() => break,
            _ = hup.recv() => tracing::info!("ignoring SIGHUP: there is no config file to reload"),
        }
    }
    tracing::info!("draining");
    pgdog::embed::shutdown();
    // PgDog's own drain, and a second to close the server connections: within
    // the 5 s the supervisor gives the proxy before it kills it.
    let deadline = encore_infra_proxy::SHUTDOWN_TIMEOUT + Duration::from_secs(1);
    match tokio::time::timeout(deadline, &mut served).await {
        Ok(result) => result.map_err(pgdog_error)?,
        Err(_) => tracing::warn!("still draining after {deadline:?}; stopping anyway"),
    }
    tracing::info!("stopped");
    Ok(())
}

/// One of PgDog's errors, by its message alone: the message already names
/// what caused it, which the error's sources would repeat.
fn pgdog_error(err: Box<dyn std::error::Error + Send + Sync>) -> anyhow::Error {
    anyhow::anyhow!("{err}")
}

/// Keeps other processes of the same user from reading this one's memory and
/// `/proc/<pid>/environ`, where the database passwords are, and from attaching
/// a debugger to it.
#[cfg(target_os = "linux")]
fn make_undumpable() -> std::io::Result<()> {
    let off: libc::c_ulong = 0;
    // SAFETY: PR_SET_DUMPABLE reads one integer argument and no memory.
    match unsafe { libc::prctl(libc::PR_SET_DUMPABLE, off) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(not(target_os = "linux"))]
fn make_undumpable() -> std::io::Result<()> {
    Ok(())
}
