//! `encore-supervisor`: see the library docs.

use std::process::ExitCode;
use std::sync::Arc;

use encore_supervisor::log::SERVICE;
use encore_supervisor::supervise::LOG_FLUSH;
use encore_telemetry::console::{ConsoleWriter, Encoder, Record, TraceContext};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

/// Filters the supervisor's own logs, in `tracing`'s `EnvFilter` syntax.
const LOG_ENV: &str = "ENCORE_SUPERVISOR_LOG";

/// The fewest worker threads the runtime runs. Supervision needs few, but a
/// signal is heard on one while the edge keeps the others busy.
const MIN_WORKER_THREADS: usize = 2;

// Images run a static musl build, whose own malloc is slow when many threads
// allocate at once — which the edge's workers do, on every request.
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

    // The supervisor's own records go to the log collector while it runs, and
    // otherwise to stderr in the Encore log format. Lines for stderr are
    // written by a thread of their own, and dropped while stderr is not read,
    // so a wedged stderr cannot block the runtime's workers and, with them,
    // signal handling. What is left is flushed on exit, and before a panic is
    // reported. A line about a request the edge serves carries its edge
    // span.
    let logs = Arc::new(
        ConsoleWriter::new(Encoder::Json.with_env(|key| std::env::var(key).ok()))
            .with_context(current_span),
    );
    logs.flush_on_panic(LOG_FLUSH);
    tracing_subscriber::registry()
        .with(
            encore_telemetry::console::tracing::Layer::new(logs.clone())
                .with_scope(encore_telemetry::scope::RUNTIME)
                .with_service(SERVICE)
                .with_filter(
                    EnvFilter::try_from_env(LOG_ENV).unwrap_or_else(|_| EnvFilter::new("info")),
                ),
        )
        .init();
    if let Err(err) = undumpable {
        tracing::warn!("failed to mark supervisor process undumpable: {err}");
    }

    // A thread per core, as the gateway had: the edge serves the container's
    // traffic on this runtime.
    let workers = std::thread::available_parallelism()
        .map_or(MIN_WORKER_THREADS, |n| n.get())
        .max(MIN_WORKER_THREADS);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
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
    let code = runtime.block_on(encore_supervisor::supervise::run(logs.clone()));
    // Anything still running is a process task or a probe of a unit that has
    // stopped; none of it is worth waiting for.
    runtime.shutdown_background();
    logs.flush(LOG_FLUSH);
    ExitCode::from(code)
}

/// Puts `record` in the current span, unless it names one: a line the edge
/// logs about a request is in the request's edge span.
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

/// Keep processes of the same user from reading the supervisor's memory and
/// `/proc/1/environ`. Its environment holds the injected runtime config, the
/// signing keys and the database passwords, and every child runs as the same
/// user: gateway programs, which run user code, included.
///
/// The attribute resets on exec, so the children are unaffected: the infra
/// proxy, which holds secrets of its own, sets it itself.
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
