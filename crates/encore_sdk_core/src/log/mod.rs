//! The runtime's own log lines.
//!
//! The runtime emits tracing events: its macros, and [`root`] and the
//! [`Logger`]s derived from it, which add fields and an error. The SDK core
//! never prints. A Rust app owns its subscriber and gets the lines through
//! its own layers. Under a host bridge, [`init`] installs the globals, which
//! hands each line [`runtime_enabled`] lets through, with the current span,
//! to the [`Handler`] the bridge registers ([`set_handler`]) for its
//! language's logging facade.
//!
//! [`encode`] prints nothing either: it is the Encore log format's encoder
//! for the hosts' logging integrations, which print its lines. The
//! exception is [`console`], for a host that prints through the core: its
//! records and the runtime's lines, on stderr.

use std::sync::{Once, OnceLock};

pub mod console;
mod encode;
mod host;
mod logger;

pub use encode::{HostRecord, RAW_ATTRIBUTES, RUNTIME_LOGGER, encode};
pub use host::{Handler, Line, PENDING_CAPACITY, Relay, set_handler};
pub use logger::{Fields, LogFromRust, Logger};

/// Installs the host subscriber and legacy logger, delivering to [`Handler`].
/// Host bridges call it; native Rust applications own their globals instead.
/// Idempotent. Panics if another subscriber or logger is already installed.
pub fn init() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        use tracing_subscriber::layer::SubscriberExt as _;
        let subscriber = tracing_subscriber::registry().with(host::HostLayer);
        #[cfg(feature = "rttrace")]
        let subscriber = subscriber.with(
            tracing_subscriber::fmt::layer()
                .with_span_events(tracing_subscriber::fmt::format::FmtSpan::ENTER)
                .with_writer(std::io::stderr)
                .with_filter(tracing_subscriber::EnvFilter::from_env(
                    "ENCORE_RUNTIME_TRACE",
                )),
        );
        #[cfg(feature = "rttrace")]
        use tracing_subscriber::Layer as _;
        tracing::subscriber::set_global_default(subscriber)
            .expect("unable to set host tracing subscriber");

        log::set_max_level(log::LevelFilter::Trace);
        log::set_logger(&host::HostLogger).expect("unable to set global logger instance");
    });
}

/// The level of the Gateway Core's lines in a gateway program, under
/// `ENCORE_RUNTIME_LOG`: `info` unless set. A level, such as `debug`, and
/// directives for its targets, such as `encore_gateway::cors=debug`, as the
/// gateway's own process takes a filter by the same name: comma-separated,
/// a bare level the gateway's.
pub const GATEWAY_LOG_ENV: &str = "ENCORE_GATEWAY_LOG";

/// Whether `RUST_LOG`, else `ENCORE_RUNTIME_LOG` (default `debug`) for the
/// runtime's targets, enables a line. The Gateway Core's, in a gateway
/// program, are at [`GATEWAY_LOG_ENV`] then.
pub fn runtime_enabled(metadata: &log::Metadata) -> bool {
    static FILTER: OnceLock<env_logger::filter::Filter> = OnceLock::new();
    FILTER
        .get_or_init(|| {
            let spec = filter_spec(|key| std::env::var(key).ok());
            env_logger::filter::Builder::new().parse(&spec).build()
        })
        .enabled(metadata)
}

/// The filter [`runtime_enabled`] applies, in an environment read by `get`.
///
/// The Gateway Core logs a debug line as each request starts, and serves
/// on the program's behalf: at the runtime's level, those would crowd out
/// the program's own lines, in the run feed too, so it logs from `info` up,
/// as the gateway's own process did.
fn filter_spec(get: impl Fn(&str) -> Option<String>) -> String {
    get("RUST_LOG").unwrap_or_else(|| {
        let level = get("ENCORE_RUNTIME_LOG").unwrap_or("debug".to_string());
        let gateway = gateway_directives(get(GATEWAY_LOG_ENV).as_deref().unwrap_or("info"));
        format!("encore={level},encore_={level},{gateway},pingora_core::listeners=warn,pingora_core::services::listening=warn,tokio_postgres::proxy={level},tokio_postgres::connect_proxy={level}")
    })
}

/// The directives [`GATEWAY_LOG_ENV`]'s `value` gives the Gateway Core's
/// lines: `encore_gateway` at its bare level, `info` if it has none, and its
/// other directives as they are.
fn gateway_directives(value: &str) -> String {
    let mut level = "info";
    let mut directives = Vec::new();
    for directive in value.split(',').map(str::trim).filter(|d| !d.is_empty()) {
        match directive.contains('=') {
            true => directives.push(directive),
            false => level = directive,
        }
    }
    std::iter::once(format!("encore_gateway={level}"))
        .chain(directives.into_iter().map(str::to_string))
        .collect::<Vec<_>>()
        .join(",")
}

/// The root logger used by all code in the Encore runtime: lines at
/// `ENCORE_LOG` (default trace) and up become tracing events.
pub fn root() -> &'static Logger {
    static ROOT: OnceLock<Logger> = OnceLock::new();
    ROOT.get_or_init(|| {
        let level = std::env::var("ENCORE_LOG")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(log::LevelFilter::Trace);
        Logger::new(level)
    })
}

#[cfg(test)]
mod tests {
    use log::Level;

    use super::*;

    /// Whether `spec` enables a line of `target` at `level`.
    fn enabled(spec: &str, target: &str, level: Level) -> bool {
        let filter = env_logger::filter::Builder::new().parse(spec).build();
        filter.enabled(&log::Metadata::builder().target(target).level(level).build())
    }

    #[test]
    fn the_gateway_cores_lines_are_from_info_up_unless_asked() {
        let spec = filter_spec(|_| None);
        assert!(!enabled(&spec, "encore_gateway", Level::Debug));
        assert!(!enabled(&spec, "encore_gateway::container", Level::Debug));
        assert!(enabled(&spec, "encore_gateway", Level::Info));
        // The runtime's own, the gateway variant's included, are not.
        assert!(enabled(&spec, "encore_sdk_core::pubsub", Level::Debug));
        assert!(enabled(
            &spec,
            "encore_sdk_core_gateway::host",
            Level::Debug
        ));
        assert!(!enabled(&spec, "encore_sdk_core::pubsub", Level::Trace));

        let spec = filter_spec(|key| (key == GATEWAY_LOG_ENV).then(|| "debug".to_string()));
        assert!(enabled(&spec, "encore_gateway", Level::Debug));
        let spec = filter_spec(|key| (key == GATEWAY_LOG_ENV).then(|| "warn".to_string()));
        assert!(!enabled(&spec, "encore_gateway", Level::Info));

        // A target of the gateway's alone, the others at `info`.
        let only_cors = |value: &str| {
            let value = value.to_string();
            filter_spec(move |key| (key == GATEWAY_LOG_ENV).then(|| value.clone()))
        };
        let spec = only_cors("encore_gateway::cors=debug");
        assert!(enabled(&spec, "encore_gateway::cors", Level::Debug));
        assert!(!enabled(&spec, "encore_gateway::cors", Level::Trace));
        assert!(!enabled(&spec, "encore_gateway", Level::Debug));
        assert!(enabled(&spec, "encore_gateway", Level::Info));
        // A bare level among them is the gateway's.
        let spec = only_cors("warn, encore_gateway::cors=trace");
        assert!(enabled(&spec, "encore_gateway::cors", Level::Trace));
        assert!(!enabled(&spec, "encore_gateway", Level::Info));
        assert!(enabled(&spec, "encore_sdk_core::pubsub", Level::Debug));

        // `RUST_LOG` says it all.
        let spec = filter_spec(|key| (key == "RUST_LOG").then(|| "trace".to_string()));
        assert!(enabled(&spec, "encore_gateway", Level::Trace));
    }
}
