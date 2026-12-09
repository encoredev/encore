//! The `Runtime` Python class wrapping `encore_sdk_core::Runtime`, the PyO3
//! analogue of sdk/ts's `runtime.rs`. Initialized once per process from the ambient
//! `ENCORE_*` environment; resources are looked up by name from the env-driven
//! runtime config (there is no in-code wiring).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use encore_sdk_core::shutdown::{
    ShutdownPhase as CoreShutdownPhase, ShutdownResult as CoreShutdownResult,
};
use encore_sdk_core::test_scope::FixtureBuild;
use encore_sdk_core::{EncoreName, Runtime as CoreRuntime};
use pyo3::prelude::*;
use pyo3::types::PyBytes;

use crate::aio::future_into_py;
use crate::clickhouse::ClickHouseDatabase;
use crate::config::Config;
use crate::error::to_pyerr;
use crate::metrics::Meters;
use crate::object::Bucket;
use crate::postgres::PostgresHandle;
use crate::pubsub::{PubSubSubscription, PubSubSubscriptionConfig, PubSubTopic};
use crate::secret::Secret;
use crate::telemetry::Pipeline;
use crate::test_scope::{TestScope, scope_err};

/// The process-wide core runtime, built lazily from the environment. The build
/// result is cached (success or failure) so every `Runtime()` shares one core.
static RUNTIME: OnceLock<Result<Arc<CoreRuntime>, String>> = OnceLock::new();

/// Whether the process is a test runner's, as the first `Runtime()` said:
/// pytest's, which the SDK's pytest plugin tells it.
static TEST_RUNNER: AtomicBool = AtomicBool::new(false);

pub(crate) fn core() -> Result<Arc<CoreRuntime>, String> {
    RUNTIME
        .get_or_init(|| {
            encore_sdk_core::log::init();
            // Build the core within the tokio runtime context. `Runtime()` is
            // called from Python's GIL thread, which has no ambient tokio
            // runtime, but constructing the core spawns background tasks (e.g.
            // the GCS object client's pre-warm). Enter the same runtime that
            // drives the SDK's async operations so those spawns have a reactor.
            let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
            CoreRuntime::builder()
                // A test runner's process is in test mode without `encore
                // test`, unless the environment says otherwise.
                .with_test_runner(TEST_RUNNER.load(Ordering::Relaxed))
                // In `encore test` / `encore exec` mode (ENCORE_TEST /
                // ENCORE_EXEC set) these connect to the daemon and supply the
                // config over the orchestration stream; no-ops otherwise, so
                // the env-var path below applies as usual.
                .with_test_mode_from_env()
                .with_exec_mode_from_env()
                .with_runtime_config_from_env()
                .build()
                .map(Arc::new)
                .map_err(|e| format!("failed to initialize the Encore runtime: {e:?}"))
        })
        .clone()
}

/// Current phase of Encore resource shutdown.
#[pyclass(eq, eq_int, from_py_object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownPhase {
    NotStarted,
    Started,
    Cleanup,
    Completed,
}

impl From<CoreShutdownPhase> for ShutdownPhase {
    fn from(phase: CoreShutdownPhase) -> Self {
        match phase {
            CoreShutdownPhase::NotStarted => Self::NotStarted,
            CoreShutdownPhase::Started => Self::Started,
            CoreShutdownPhase::Cleanup => Self::Cleanup,
            CoreShutdownPhase::Completed => Self::Completed,
        }
    }
}

/// Outcome of completed Encore resource cleanup.
#[pyclass(eq, eq_int, from_py_object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShutdownResult {
    Success,
    Timeout,
    Failed,
}

impl From<CoreShutdownResult> for ShutdownResult {
    fn from(result: CoreShutdownResult) -> Self {
        match result {
            CoreShutdownResult::Success => Self::Success,
            CoreShutdownResult::Timeout => Self::Timeout,
            CoreShutdownResult::Failed => Self::Failed,
        }
    }
}

#[pyclass]
pub struct Runtime {
    inner: Arc<CoreRuntime>,
}

impl Runtime {
    /// The runtime's test scopes: an error outside test mode.
    fn test_scopes(&self) -> PyResult<&encore_sdk_core::test_scope::TestScopes> {
        self.inner
            .test_scopes()
            .ok_or_else(|| to_pyerr("not running inside a test: run via pytest or `encore test`"))
    }

    /// The core runtime it wraps.
    #[cfg_attr(not(feature = "gateway"), allow(dead_code))]
    pub(crate) fn core(&self) -> &Arc<CoreRuntime> {
        &self.inner
    }
}

#[pymethods]
impl Runtime {
    /// The configured base URL of a service, or None if it is unknown.
    #[pyo3(signature = (name) -> "typing.Optional[str]")]
    fn service_base_url(&self, name: &str) -> Option<String> {
        self.inner.runtime_config().services.get(name).cloned()
    }

    /// How the Request Context field `name` travels, `(pubsub, trace)`, as
    /// the app declares it, whichever process declares it; None if the
    /// runtime config does not list it.
    #[pyo3(signature = (name) -> "typing.Optional[tuple[bool, bool]]")]
    fn reqctx_field(&self, name: &str) -> Option<(bool, bool)> {
        let field = self.inner.reqctx_fields().get(name)?;
        Some((field.pubsub, field.trace))
    }

    /// Look up a Redis database configured for this service.
    #[pyo3(signature = (name) -> "RedisDatabase")]
    fn redis_database(&self, py: Python<'_>, name: String) -> crate::redis::RedisDatabase {
        py.detach(|| {
            let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
            crate::redis::RedisDatabase::new(self.inner.cache().cluster(&name.into()))
        })
    }

    /// Say the app has started its subscriptions: shortly after, the runtime
    /// warns of each subscription of this service that has no handler.
    #[pyo3(signature = () -> "None")]
    fn subscriptions_started(&self) {
        self.inner.pubsub().subscriptions_started();
    }

    /// The process's runtime. `test_runner` says the process is a test
    /// runner's, which puts the runtime in test mode without `encore test`:
    /// only the first call, which builds it, decides.
    #[new]
    #[pyo3(signature = (test_runner=false) -> "Runtime")]
    fn new(py: Python<'_>, test_runner: bool) -> PyResult<Self> {
        if test_runner {
            TEST_RUNNER.store(true, Ordering::Relaxed);
        }
        /*
        Since two callers might initialize the runtime as the same time
        a blocking operation makes the other wait.

        Blocking operations such as garbage collection might block the Rust lock,
        which in turn will delay the coordination between threads, which in the worst
        case could cause a deadlock.

        Python::detach (https://pyo3.rs/main/free-threading#detaching-to-avoid-hangs-and-deadlocks)
        With GIL: releases the context so other pythons threads can run.
        Without GIL: marks this thread as detached so Python doesn't have to wait for it.
        */
        let inner = py.detach(core).map_err(to_pyerr)?;
        Ok(Self { inner })
    }

    /// A handle to the named SQL database (looked up in the runtime config).
    #[pyo3(signature = (name) -> "PostgresHandle")]
    fn sql_database(&self, name: String) -> PostgresHandle {
        let name: EncoreName = name.into();
        PostgresHandle::new(self.inner.postgres().database(&name))
    }

    /// A write handle to the named ClickHouse database (looked up in the
    /// runtime config). One that isn't configured fails each call with why.
    #[pyo3(signature = (name) -> "ClickHouseDatabase")]
    fn clickhouse_database(&self, py: Python<'_>, name: String) -> ClickHouseDatabase {
        // In test mode, looking it up may provision this process's instance,
        // which waits on the daemon.
        py.detach(|| {
            let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
            ClickHouseDatabase::new(self.inner.clickhouse().database(&name.into()))
        })
    }

    /// A handle to the named pub/sub topic, or an error if it isn't configured.
    #[pyo3(signature = (name) -> "PubSubTopic")]
    fn pubsub_topic(&self, name: String) -> PyResult<PubSubTopic> {
        // Provider handles may spawn connection tasks during lookup.
        let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
        let topic = self
            .inner
            .pubsub()
            .topic(name.into())
            .ok_or_else(|| to_pyerr("pub/sub topic not found"))?;
        Ok(PubSubTopic::new(topic))
    }

    /// Resolve a declared subscription; consuming starts when subscribe is called.
    #[pyo3(signature = (config) -> "PubSubSubscription")]
    fn pubsub_subscription(
        &self,
        py: Python<'_>,
        config: &PubSubSubscriptionConfig,
    ) -> PyResult<PubSubSubscription> {
        let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
        let sub = self
            .inner
            .pubsub()
            .subscription(encore_sdk_core::pubsub::SubName {
                topic: config.topic_name.clone().into(),
                subscription: config.subscription_name.clone().into(),
            })
            .ok_or_else(|| to_pyerr("pub/sub subscription not found"))?;
        Ok(PubSubSubscription::new(sub, config, py))
    }

    #[pyo3(signature = (name) -> "Bucket")]
    fn bucket(&self, name: String) -> PyResult<Bucket> {
        let bucket = self
            .inner
            .objects()
            .bucket(name.into())
            .ok_or_else(|| to_pyerr("bucket not found"))?;

        Ok(Bucket::new(bucket))
    }

    /// The secret given to the service this process hosts, whatever its
    /// scope, or `None` if it isn't configured: a name has one scope across
    /// the app.
    #[pyo3(signature = (name) -> "typing.Optional[Secret]")]
    fn secret(&self, name: String) -> Option<Secret> {
        self.inner.secrets().get(name.into()).map(Secret::new)
    }

    /// Whether a secret `secret` has no value of reads as `""` rather than
    /// failing: only where the app runs locally, as `encore run` and
    /// `encore test` do, where a secret lacks a value until it is set.
    #[pyo3(signature = () -> "bool")]
    fn unset_secrets_read_empty(&self) -> bool {
        self.inner.secrets().unset_reads_empty()
    }

    /// The config `name` given to the service this process hosts, whatever its
    /// scope, or `None` if the runtime has no value for it. A config name has
    /// one scope across the app, so the name alone says which.
    #[pyo3(signature = (name) -> "typing.Optional[Config]")]
    fn config(&self, name: String) -> Option<Config> {
        self.inner.configs().get(&name).map(Config::new)
    }

    /// The telemetry pipeline's span lifecycle calls.
    #[pyo3(signature = () -> "Pipeline")]
    fn telemetry(&self) -> Pipeline {
        Pipeline::new(self.inner.telemetry().clone())
    }

    /// What the OTel meter provider records through.
    #[pyo3(signature = () -> "Meters")]
    fn meters(&self) -> Meters {
        Meters::new(self.inner.host_meters())
    }

    #[pyo3(signature = (spec, payload) -> "bytes")]
    fn redact(&self, py: Python<'_>, spec: &[u8], payload: &[u8]) -> PyResult<Py<PyBytes>> {
        let result =
            encore_sdk_core::redaction_binding::apply(self.inner.redactor(), spec, payload)
                .map_err(to_pyerr)?;
        Ok(PyBytes::new(py, &result).unbind())
    }

    /// Metadata about the running application, as a JSON document.
    ///
    /// JSON rather than a tree of `#[pyclass]`es: the metadata is a small
    /// document read once per process, and the typed, documented user-facing API
    /// belongs in the pure-Python `encore.env` package (which decodes this),
    /// alongside the rest of the package's public surface.
    #[pyo3(signature = () -> "str")]
    fn app_meta_json(&self) -> PyResult<String> {
        serde_json::to_string(self.inner.app_meta()).map_err(to_pyerr)
    }

    /// The app's gateways and frontends this process may look up, as a JSON
    /// document (`{"gateways": {name: {name, url, origins}}, "frontends":
    /// {...}}`), which `encore.env` decodes, as it does `app_meta_json`.
    #[pyo3(signature = () -> "str")]
    fn components_json(&self) -> PyResult<String> {
        serde_json::to_string(self.inner.components()).map_err(to_pyerr)
    }

    /// Start shutdown once and return immediately. The first call chooses the mode.
    /// Cooperative shutdown waits for mark_application_drained before resource cleanup.
    #[pyo3(signature = (cooperative=false) -> "None")]
    fn begin_shutdown(&self, py: Python<'_>, cooperative: bool) {
        py.detach(|| {
            // This synchronous binding may be called without an asyncio loop.
            let _guard = self.inner.tokio_handle().enter();
            self.inner.shutdown_controller().begin(cooperative);
        });
    }

    /// Notify Encore that application work has drained. Repeated calls are harmless.
    #[pyo3(signature = () -> "None")]
    fn mark_application_drained(&self, py: Python<'_>) {
        py.detach(|| self.inner.shutdown_controller().mark_application_drained());
    }

    /// Request resource cleanup without waiting for active work to drain.
    /// Call begin_shutdown first, then await cleanup to observe the transition.
    #[pyo3(signature = () -> "None")]
    fn force_cleanup(&self, py: Python<'_>) -> PyResult<()> {
        py.detach(|| {
            self.inner
                .shutdown_controller()
                .force_cleanup()
                .map_err(to_pyerr)
        })
    }

    /// Read the current shutdown phase, including before begin_shutdown.
    #[pyo3(signature = () -> "ShutdownPhase")]
    fn phase(&self, py: Python<'_>) -> ShutdownPhase {
        py.detach(|| self.inner.shutdown_controller().phase().into())
    }

    /// Wait until shutdown has reached or passed Started. Call begin_shutdown first.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn started<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        future_into_py(py, async move {
            inner
                .shutdown_controller()
                .started()
                .await
                .map_err(to_pyerr)?;
            Ok(())
        })
    }

    /// Wait until shutdown has reached or passed Cleanup. Call begin_shutdown first.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn cleanup<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        future_into_py(py, async move {
            inner
                .shutdown_controller()
                .cleanup()
                .await
                .map_err(to_pyerr)?;
            Ok(())
        })
    }

    /// Wait for cleanup to finish, including after its deadline has elapsed.
    /// Call begin_shutdown first. Cancelling this awaitable does not cancel cleanup.
    #[pyo3(signature = () -> "typing.Awaitable[ShutdownResult]")]
    fn completed<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let inner = Arc::clone(&self.inner);
        future_into_py(py, async move {
            inner
                .shutdown_controller()
                .completed()
                .await
                .map(ShutdownResult::from)
                .map_err(to_pyerr)
        })
    }

    /// Wait for cleanup to finish, as `completed` does, blocking this thread
    /// rather than awaiting: for the exit, which runs no event loop and
    /// leaves the runtime nothing to complete. Call begin_shutdown first.
    #[pyo3(signature = () -> "ShutdownResult")]
    fn wait_completed(&self, py: Python<'_>) -> PyResult<ShutdownResult> {
        let controller = self.inner.shutdown_controller();
        // The wait needs no runtime: this thread may be in one's context.
        py.detach(|| futures::executor::block_on(controller.completed()))
            .map(ShutdownResult::from)
            .map_err(to_pyerr)
    }

    /// Block this thread until Encore asks the process to stop through the
    /// event it gave it on Windows: True then, and False at once when there
    /// is none to wait for, as on Unix. Waiting tells Encore to ask through
    /// the event rather than with Ctrl-Break: wait only where the request
    /// starts the shutdown. Raises OSError if the event can't be waited on.
    #[pyo3(signature = () -> "bool")]
    fn wait_stop_request(&self, py: Python<'_>) -> PyResult<bool> {
        Ok(py.detach(encore_sdk_core::shutdown::wait_stop_request)?)
    }

    /// Whether each test has infrastructure of its own: the process runs
    /// tests, under `encore test` or a test runner.
    #[pyo3(signature = () -> "bool")]
    fn testing(&self) -> bool {
        self.inner.test_scopes().is_some()
    }

    /// Whether the process's tests are system tests: it runs as no service,
    /// against the app's test session, where the services run.
    #[pyo3(signature = () -> "bool")]
    fn system_test(&self) -> bool {
        self.inner.system_test().is_some()
    }

    /// The URL of the gateway or frontend `name` in the test session a
    /// system test's process runs against. None if the app has neither, and
    /// in any other process.
    #[pyo3(signature = (name) -> "typing.Optional[str]")]
    fn system_test_url(&self, name: &str) -> Option<String> {
        self.inner.system_test()?.url(name).map(str::to_owned)
    }

    /// The names of the gateways of the test session a system test's process
    /// runs against, sorted. Empty in any other process.
    #[pyo3(signature = () -> "list[str]")]
    fn system_test_gateways(&self) -> Vec<String> {
        let Some(session) = self.inner.system_test() else {
            return Vec::new();
        };
        let mut names: Vec<String> = session.gateway_urls().keys().cloned().collect();
        names.sort_unstable();
        names
    }

    /// Begins a test: a scope whose resources are each provisioned when the
    /// test first uses it. `name` is for diagnostics only.
    #[pyo3(signature = (name=None) -> "TestScope")]
    fn begin_test(&self, name: Option<&str>) -> PyResult<TestScope> {
        let scopes = self.test_scopes()?;
        Ok(TestScope::new(self.inner.clone(), scopes.begin(name)))
    }

    /// Asks for the fixture `name`, which starts from the fixture `parent`
    /// if there is one. Waits while another process builds it. None once it
    /// is built; or a scope, starting from `parent`, for the caller to build
    /// it in: run its setup there, then `save_fixture`, or `fail_fixture`.
    #[pyo3(signature = (name, parent=None) -> "typing.Optional[TestScope]")]
    fn acquire_fixture(
        &self,
        py: Python<'_>,
        name: &str,
        parent: Option<&str>,
    ) -> PyResult<Option<TestScope>> {
        let scopes = self.test_scopes()?;
        match py
            .detach(|| scopes.acquire_fixture(name, parent))
            .map_err(scope_err)?
        {
            FixtureBuild::Ready => Ok(None),
            FixtureBuild::Build(scope) => Ok(Some(TestScope::new(self.inner.clone(), scope))),
        }
    }

    /// Saves what the setup left in `built`'s resources as the fixture
    /// `name`, and ends `built`. Waits until the daemon has saved them.
    #[pyo3(signature = (name, built) -> "None")]
    fn save_fixture(&self, py: Python<'_>, name: &str, built: &TestScope) -> PyResult<()> {
        let scopes = self.test_scopes()?;
        let scope = built.core()?;
        let saved = py.detach(|| scopes.save_fixture(name, &scope));
        built.end(py);
        saved.map_err(scope_err)
    }

    /// Gives up building the fixture `name`, with the reason to show
    /// whoever waits for it.
    #[pyo3(signature = (name, message) -> "None")]
    fn fail_fixture(&self, py: Python<'_>, name: &str, message: &str) -> PyResult<()> {
        let scopes = self.test_scopes()?;
        py.detach(|| scopes.fail_fixture(name, message));
        Ok(())
    }

    /// What the app's .env files set for a test process, as (name, value):
    /// for those the environment does not have already. Empty outside
    /// test mode.
    #[pyo3(signature = () -> "list[tuple[str, str]]")]
    fn test_dotenv(&self) -> Vec<(String, String)> {
        self.inner.test_dotenv()
    }

    /// The version of the Encore runtime in use.
    #[staticmethod]
    #[pyo3(signature = () -> "str")]
    fn version() -> String {
        encore_sdk_core::version().to_string()
    }
}
