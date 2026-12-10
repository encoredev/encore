//! Process-wide access to the initialized `encore_sdk_core` runtime, the native
//! analogue of the Go SDK's `sdkcore.Get()`. Initialized lazily from the ambient
//! `ENCORE_*` environment on first use; a failure to initialize is fatal — the
//! infra core is a hard requirement with no fallback.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Once, OnceLock};

use bytes::Bytes;
use encore_sdk_core::Runtime as CoreRuntime;
use http::{Request, Response};
use http_body::Body;
use tower_service::Service;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::Error;
use crate::server::Incoming;
use crate::shutdown::ShutdownResult;

static RUNTIME: OnceLock<CoreRuntime> = OnceLock::new();
static TELEMETRY_INSTALLED: AtomicBool = AtomicBool::new(false);

/// The process-wide core runtime, initialized on first use from the environment
/// (`ENCORE_RUNTIME_CONFIG`, etc.). Linked directly — no FFI.
pub(crate) fn core() -> &'static CoreRuntime {
    static INIT_SYSTEM_TEST: Once = Once::new();
    let core = RUNTIME.get_or_init(|| {
        // Here, where the thread asking is the one to tell by.
        let test_runner = crate::testing::runner_detected();
        // On a thread of its own: building it starts and stops Tokio runtimes,
        // which a thread inside one — an async test's, say — must not do.
        std::thread::scope(|scope| scope.spawn(move || build(test_runner)).join())
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    });
    INIT_SYSTEM_TEST.call_once(|| {
        // What a system test's own code does with the app's resources is
        // recorded as the test's, as its calls are.
        if core.system_test().is_some() {
            encore_sdk_core::system_test::set_test_context(crate::testing::outgoing_if_known);
        }
    });
    core
}

/// The core runtime if something has initialized it: for what has nothing
/// to do in a process that never used Encore.
pub(crate) fn initialized() -> Option<&'static CoreRuntime> {
    RUNTIME.get()
}

/// The core runtime when there is one to have: initialized already, or
/// configured by the environment. `None` outside Encore's tooling, where
/// [`core`] would exit, for what works without one.
pub(crate) fn configured() -> Option<&'static CoreRuntime> {
    if RUNTIME.get().is_some() || encore_sdk_core::configured_in_env() {
        Some(core())
    } else {
        None
    }
}

fn build(test_runner: bool) -> CoreRuntime {
    CoreRuntime::builder()
        // A test `cargo test` runs is in test mode without `encore test`.
        .with_test_runner(test_runner)
        // In `encore test` / `encore exec` mode (ENCORE_TEST / ENCORE_EXEC
        // set) these connect to the daemon and supply the config over the
        // orchestration stream; no-ops otherwise, so the env-var path below
        // applies as usual.
        .with_test_mode_from_env()
        .with_exec_mode_from_env()
        .with_runtime_config_from_env()
        .build()
        .unwrap_or_else(|e| {
            // Straight to the process's stderr: under `cargo test` the test
            // harness captures `eprintln!`, and exiting loses what it captured.
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "encore: failed to initialize the SDK runtime: {e:#}"
            );
            std::process::exit(1);
        })
}

/// Configures and launches an Encore service via [`builder`].
#[derive(Debug, Clone)]
pub struct Builder {
    logging: bool,
    tracing: bool,
    signals: bool,
    subscriptions: bool,
}

impl Default for Builder {
    fn default() -> Self {
        Self {
            logging: true,
            tracing: true,
            signals: true,
            subscriptions: true,
        }
    }
}

impl Builder {
    /// Leaves the global `tracing`/`log` console logger untouched instead of
    /// installing Encore's structured log layer and `LogTracer`.
    pub fn without_logging(mut self) -> Self {
        self.logging = false;
        self
    }

    /// Leaves trace span layers and HTTP server span instrumentation disabled,
    /// and the OpenTelemetry global tracer provider and propagator as they
    /// are.
    pub fn without_tracing(mut self) -> Self {
        self.tracing = false;
        self
    }

    /// Stops [`Builder::run`] and [`Builder::run_worker`] from installing
    /// `SIGTERM`/`SIGINT` signal handlers. Trigger shutdown manually with
    /// [`crate::shutdown::begin`].
    pub fn without_signals(mut self) -> Self {
        self.signals = false;
        self
    }

    /// Initializes the runtime without starting registered Pub/Sub
    /// subscriptions. Call [`start`] again later once ready to consume messages.
    pub fn without_subscriptions(mut self) -> Self {
        self.subscriptions = false;
        self
    }

    /// Initializes Encore (runtime, logging/tracing layers, and Pub/Sub
    /// subscriptions) without owning an HTTP server or OS signal handlers.
    ///
    /// Safe to call more than once: calling
    /// `builder().without_subscriptions().start()` early and `encore::start()`
    /// later initializes logging and the runtime first and starts the
    /// subscriptions on the second call.
    ///
    /// The logging and tracing layers are the exception. They are installed
    /// together as the process's global `tracing` subscriber, which can be
    /// set only once, so the first call that installs either decides both: a
    /// later call cannot add the one an earlier call opted out of.
    ///
    /// With tracing on, the first call also registers Encore's
    /// [tracer provider](crate::telemetry::tracer_provider) and
    /// [propagator](crate::telemetry::propagator) as the OpenTelemetry
    /// globals, so libraries instrumented with the OpenTelemetry API record
    /// into the app's traces. The OpenTelemetry API cannot say whether the
    /// app has registered its own, so this replaces what was registered
    /// before: an app that wants its own registers them after `start`, or
    /// opts out with [`without_tracing`](Self::without_tracing).
    pub fn start(self) -> Result<(), Error> {
        init_telemetry(self.logging, self.tracing);
        core();
        if self.tracing {
            register_otel_globals();
        }
        if self.subscriptions {
            crate::pubsub::start_registered();
        }
        Ok(())
    }

    /// Runs a worker (a process with no HTTP server) until graceful shutdown
    /// completes, draining Pub/Sub and infrastructure before returning.
    ///
    /// See [`run_worker`](crate::run_worker) for where to call it.
    pub async fn run_worker(self) -> Result<(), Error> {
        init_telemetry(self.logging, self.tracing);
        core();
        if self.tracing {
            register_otel_globals();
        }
        if self.subscriptions {
            crate::pubsub::start_registered();
        }
        if self.signals {
            crate::shutdown::signal().await;
        } else {
            crate::shutdown::wait_for_begin().await;
        }
        match crate::shutdown::drained().await {
            ShutdownResult::Success => Ok(()),
            ShutdownResult::Timeout => Err(Error::internal(
                "encore: shutdown did not complete within its deadline",
            )),
            ShutdownResult::Failed => Err(Error::internal("encore: shutdown cleanup failed")),
        }
    }

    /// Serves `service` (such as an `axum::Router`, `tonic::service::Routes`,
    /// or any `tower_service::Service`) on [`listen_addr`] over HTTP/1.1 and
    /// `h2c` until graceful shutdown completes.
    pub async fn run<S, ResBody>(self, service: S) -> Result<(), Error>
    where
        S: Service<Request<Incoming>, Response = Response<ResBody>> + Clone + Send + 'static,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
        S::Future: Send + 'static,
        ResBody: Body<Data = Bytes> + Send + 'static,
        ResBody::Error: Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
    {
        init_telemetry(self.logging, self.tracing);
        crate::server::serve(service, self.tracing, self.signals, self.subscriptions).await
    }
}

fn init_telemetry(logging: bool, tracing: bool) {
    if !logging && !tracing {
        return;
    }
    if TELEMETRY_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    match (logging, tracing) {
        (true, true) => {
            let sub = tracing_subscriber::registry()
                .with(crate::telemetry::tracing::logs_layer())
                .with(crate::telemetry::tracing::traces_layer());
            let _ = ::tracing::subscriber::set_global_default(sub);
            let _ = tracing_log::LogTracer::init();
        }
        (true, false) => {
            let sub = tracing_subscriber::registry().with(crate::telemetry::tracing::logs_layer());
            let _ = ::tracing::subscriber::set_global_default(sub);
            let _ = tracing_log::LogTracer::init();
        }
        (false, true) => {
            let sub =
                tracing_subscriber::registry().with(crate::telemetry::tracing::traces_layer());
            let _ = ::tracing::subscriber::set_global_default(sub);
        }
        (false, false) => {}
    }
}

/// Registers Encore's tracer provider and propagator as the OpenTelemetry
/// globals, the first time it is called: what the app registers afterwards
/// is not replaced by a later [`start`].
pub(crate) fn register_otel_globals() {
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| {
        use crate::opentelemetry::global;
        global::set_tracer_provider(crate::telemetry::tracer_provider());
        global::set_text_map_propagator(crate::telemetry::propagator());
    });
}

/// Returns a [`Builder`] for customizing [`run`], [`run_worker`], or [`start`].
pub fn builder() -> Builder {
    Builder::default()
}

/// Returns the `host:port` address the service should listen on.
///
/// Reads `ENCORE_LISTEN_ADDR` when set by Encore, otherwise `0.0.0.0:PORT`
/// (defaulting `PORT` to `8080`).
pub fn listen_addr() -> String {
    crate::server::listen_addr()
}

/// Initializes the Encore runtime, installs structured logging and tracing
/// layers, registers Encore's tracer provider and propagator as the
/// OpenTelemetry globals, and starts registered Pub/Sub subscriptions without
/// owning an HTTP server or OS signal handlers.
///
/// Use [`builder`] to opt out of individual subsystems (for example,
/// `encore::builder().without_logging().start()`).
pub fn start() -> Result<(), Error> {
    builder().start()
}

/// Serves `service` (such as an `axum::Router`, `tonic::service::Routes`, or
/// any `tower_service::Service`) on [`listen_addr`] over HTTP/1.1 and `h2c`,
/// wires logging, tracing, signals, and Pub/Sub subscriptions, and drains
/// cleanly on shutdown.
///
/// Every request is recorded as a server span, and Encore's tracer provider
/// and propagator are registered as the OpenTelemetry globals, as [`start`]
/// registers them.
///
/// Use [`builder`] to opt out of individual subsystems.
pub async fn run<S, ResBody>(service: S) -> Result<(), Error>
where
    S: Service<Request<Incoming>, Response = Response<ResBody>> + Clone + Send + 'static,
    S::Error: Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
    S::Future: Send + 'static,
    ResBody: Body<Data = Bytes> + Send + 'static,
    ResBody::Error: Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
{
    builder().run(service).await
}

/// Runs a worker (a process with no HTTP server), wiring logging, tracing,
/// signals, and Pub/Sub subscriptions, and drains cleanly on shutdown.
///
/// Call it from a worker's `main`: a binary declared under `"workers"` in
/// `encore.service.json`. A service's main process must serve, as [`run`] does,
/// since `encore run` waits for it to accept connections. A service that only
/// handles Pub/Sub messages sets `"api": false` and consumes them in a worker.
///
/// Use [`builder`] to opt out of individual subsystems.
pub async fn run_worker() -> Result<(), Error> {
    builder().run_worker().await
}

/// Eagerly initializes the runtime and starts registered Pub/Sub subscriptions.
///
/// Prefer [`start`] for new code (or `encore::builder().without_logging().without_tracing().start()`
/// if you manage telemetry yourself).
#[deprecated(note = "use encore::start()")]
pub fn initialize() {
    core();
    crate::pubsub::start_registered();
}

/// Returns a handle to the core runtime's Tokio runtime, for applications that
/// need to spawn background infrastructure tasks onto it.
pub fn tokio_handle() -> tokio::runtime::Handle {
    core().tokio_handle().clone()
}

/// Blocks the calling thread until a shutdown signal arrives, then drains
/// infrastructure and exits.
///
/// Prefer [`run_worker`] for async services.
#[deprecated(note = "use encore::run_worker()")]
pub fn run_blocking() {
    crate::pubsub::start_registered();
    let handle = tokio_handle();
    handle.block_on(crate::shutdown::signal());
    let result = handle.block_on(crate::shutdown::drained());
    std::process::exit(result.code());
}
