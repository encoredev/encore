//! Testing support.
//!
//! Under `encore test`, every test receives isolated infrastructure—its own
//! databases, buckets, and topics—with no manual setup required:
//!
//! ```ignore
//! #[tokio::test]
//! async fn creates_a_user() -> Result<(), encore::Error> {
//!     create_user("ada").await?; // uses the `static DB`, isolated to this test
//!     let row = DB.query_one("SELECT count(*) FROM users", &[]).await?;
//!     assert_eq!(row.get::<_, i64>(0), 1);
//!     Ok(())
//! }
//! ```
//!
//! Encore associates each call with the right test automatically, whether it
//! runs on the test's own thread (named after the test by the test harness) or
//! on a Tokio runtime thread created for the test (including spawned tasks and
//! `spawn_blocking`). A test's infrastructure is released when the test ends.
//!
//! # Running without `encore test`
//!
//! `cargo test`, `cargo-nextest`, and IDE test runners also work. Encore
//! locates the enclosing app and starts the local daemon via `encore` on `PATH`
//! if it is not already running. Secrets and configs use their test values just
//! as under `encore test`. The app's `.env` files are not loaded automatically;
//! set any needed environment variables in your test. Set `ENCORE_TEST=0` to
//! disable this behavior, or `ENCORE_TEST=1` to enable it for an unrecognized
//! test runner.
//!
//! # `#[encore::test]`
//!
//! Standard `#[test]` and `#[tokio::test]` attributes work out of the box.
//! [`#[encore::test]`](macro@crate::test) behaves like `#[tokio::test]` (with
//! the same `flavor` and `worker_threads` options) while registering the test
//! with Encore before it starts rather than on first resource use. Its runtime
//! threads belong to the test from the start, and its infrastructure is
//! released immediately when the test returns.
//!
//! ```ignore
//! #[encore::test(flavor = "multi_thread")]
//! async fn handles_concurrent_requests() -> Result<(), encore::Error> {
//!     // …
//! }
//! ```
//!
//! # Fixtures
//!
//! By default, each test starts with freshly provisioned resources (empty,
//! migrated databases and empty buckets). A [`Fixture`] saves a populated
//! starting state built once by your setup function and copies it for each test
//! that loads it. See [`Fixture`] and [`fixture!`](crate::fixture).
//!
//! # Other threads
//!
//! Threads spawned directly with `std::thread::spawn` are not automatically
//! associated with a test, so using an Encore resource on them returns an
//! error. (The exception is a multi-threaded Tokio runtime created on such a
//! thread, which Encore treats as its own test with its own infrastructure.)
//! Propagate the test context to manually spawned threads with [`TestScope`]:
//!
//! ```ignore
//! let scope = encore::testing::current()?;
//! std::thread::spawn(move || {
//!     let _guard = scope.enter();
//!     // … part of the test from here on
//! });
//! ```

#[cfg(feature = "chromiumoxide")]
pub mod chromiumoxide;
mod fixture;
pub mod system;

pub use fixture::{Fixture, SetupFn, without_fixture};

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::marker::PhantomData;
use std::pin::pin;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use encore_sdk_core::objects;
use encore_sdk_core::postgres::{Access, Pool};
use encore_sdk_core::test_scope::{self, FixtureChoiceError, TestScope as CoreScope};
use tokio::runtime::{Handle, Id, RuntimeFlavor};

use crate::config;
use crate::error::{ErrCode, Error};
use crate::runtime::core;
use crate::secrets;

/// Returns a [`TestScope`] handle for the test running on the calling thread.
///
/// Fails outside `encore test` or on a thread that Encore cannot associate with
/// a test. See the [module documentation](self).
pub fn current() -> Result<TestScope, Error> {
    match active()? {
        Some(scope) => Ok(TestScope { scope }),
        None => Err(Error::new(
            ErrCode::FailedPrecondition,
            "there is no current test: the process is not running under `encore test`",
        )),
    }
}

/// Returns all messages published to `topic` during the current test, in
/// publish order (both directly by the test and by code it called).
///
/// Under `encore test`, subscriptions do not run automatically. Use this
/// function to inspect published messages or pass them to handlers directly.
///
/// ```ignore
/// signed_up("ada").await?;
/// let published = encore::testing::published(&SIGNUPS)?;
/// assert_eq!(published.len(), 1);
/// assert_eq!(published[0].data.user_id, "ada");
/// send_welcome(published[0].clone()).await?;
/// ```
pub fn published<T, E: crate::pubsub::Encoding<T>, O>(
    topic: &crate::pubsub::Topic<T, E, O>,
) -> Result<Vec<crate::pubsub::Message<T>>, Error> {
    if core().system_test().is_some() {
        return Err(Error::new(
            ErrCode::Unimplemented,
            "messages published in a system test are delivered to services rather than \
             buffered locally; wait for `encore::testing::system::settled` and inspect \
             the resulting state instead",
        ));
    }
    match active()? {
        Some(test) => topic.published_in(&test),
        None => Err(Error::new(
            ErrCode::FailedPrecondition,
            "there is no current test: the process is not running under `encore test`",
        )),
    }
}

/// Delivers all unhandled messages published to `subscription`'s topic during
/// the current test, invoking its handler one message at a time in publish
/// order. Returns the number of messages handled.
///
/// Because subscriptions do not run automatically in unit tests, call this to
/// trigger a handler explicitly. Matching behaves like production delivery:
/// subscription filters are evaluated, Request Context fields are preserved,
/// and `delivery_attempt` starts at `1`. Any messages the handler publishes to
/// the same topic are also delivered during the same call.
///
/// Delivery stops on the first handler error and returns it. The failed message
/// remains unhandled and will be redelivered on the next call with an
/// incremented `delivery_attempt`. Retry policies, ack deadlines, and
/// dead-letter topics are not applied.
///
/// ```ignore
/// signup("ada").await?; // publishes to SIGNUPS
/// assert_eq!(encore::testing::deliver(&SEND_WELCOME).await?, 1);
/// ```
pub async fn deliver<T: Send + 'static>(
    subscription: &'static crate::pubsub::Subscription<T>,
) -> Result<usize, Error> {
    if core().system_test().is_some() {
        return Err(Error::new(
            ErrCode::FailedPrecondition,
            "subscriptions run on their own in system tests inside the services that \
             declare them; wait for delivery with `encore::testing::system::settled`",
        ));
    }
    match active()? {
        Some(test) => subscription.deliver_in(&test).await,
        None => Err(Error::new(
            ErrCode::FailedPrecondition,
            "there is no current test: the process is not running under `encore test`",
        )),
    }
}

/// Overrides `secret` with `value` for the current test only.
///
/// Other tests do not see the override, and it is discarded when the test ends.
/// Not supported in system tests (where services read their own values); set
/// test secret values in `secrets.test.toml` instead.
///
/// ```ignore
/// encore::testing::set_secret(&API_KEY, "test-key")?;
/// assert_eq!(*API_KEY.value(), "test-key");
/// ```
pub fn set_secret(
    secret: &impl secrets::SecretHandle,
    value: impl AsRef<[u8]>,
) -> Result<(), Error> {
    if core().system_test().is_some() {
        return Err(Error::new(
            ErrCode::FailedPrecondition,
            SECRET_IN_SYSTEM_TEST,
        ));
    }
    match active()? {
        Some(test) => {
            // A secret name has one scope across the app.
            test.core_scope()?
                .set_secret(secret.secret_name(), value.as_ref());
            Ok(())
        }
        None => Err(Error::new(
            ErrCode::FailedPrecondition,
            "there is no current test: the process is not running under `encore test`",
        )),
    }
}

/// Overrides `config` with `value` for the current test only.
///
/// Other tests do not see the override, and it is discarded when the test ends.
/// `value` is validated against the config schema and decoded into `T`
/// immediately.
///
/// Pass either a value of type `T` (if it derives `Serialize`) or an equivalent
/// JSON value. Secret fields and fields that serialize to `null` (such as
/// `Option::None`) are omitted so secrets continue to resolve normally.
///
/// Not supported in system tests (where services read their own values); set
/// test config values in the service's `test` config file instead.
///
/// ```ignore
/// encore::testing::set_config(&CHECKOUT, &Checkout { max_items: 2, ..CHECKOUT.get().clone() })?;
/// encore::testing::set_config(&CHECKOUT, serde_json::json!({"max_items": 2}))?;
/// assert_eq!(CHECKOUT.get().max_items, 2);
/// ```
pub fn set_config<T: config::ConfigType>(
    config: &config::Config<T>,
    value: impl serde::Serialize,
) -> Result<(), Error> {
    if core().system_test().is_some() {
        return Err(Error::new(
            ErrCode::FailedPrecondition,
            CONFIG_IN_SYSTEM_TEST,
        ));
    }
    match active()? {
        Some(test) => {
            let name = config.key();
            let mut value = serde_json::to_value(value).map_err(|err| {
                Error::invalid_argument(format!("the value for config {name:?} is not JSON: {err}"))
            })?;
            config_form(&mut value);
            let value = test
                .core_scope()?
                .set_config(name, value)
                .map_err(|errors| {
                    Error::invalid_argument(format!(
                        "the value for config {name:?} does not satisfy its schema: {}",
                        errors.join("; ")
                    ))
                })?;
            let value = config::test_value::<T>(name, value)?;
            test.configs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(name, value);
            Ok(())
        }
        None => Err(Error::new(
            ErrCode::FailedPrecondition,
            "there is no current test: the process is not running under `encore test`",
        )),
    }
}

/// Makes `value` what a config's files would hold: without its secret
/// fields, which serialize as their placeholders and which config can't set,
/// and without the fields that are `null`, which a file leaves out.
fn config_form(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(fields) => {
            fields.retain(|_, field| !field.is_null() && !is_secret_placeholder(field));
            fields.values_mut().for_each(config_form);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(config_form),
        _ => {}
    }
}

/// Whether `value` is the placeholder a secret field serializes as.
fn is_secret_placeholder(value: &serde_json::Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.len() == 1
            && fields
                .get(encore_sdk_core::config::PLACEHOLDER_KEY)
                .is_some_and(serde_json::Value::is_string)
    })
}

/// The error of [`set_secret`] in a system test.
const SECRET_IN_SYSTEM_TEST: &str = "system tests cannot override secrets per test because \
     services read their own values; configure test secrets in `secrets.test.toml` instead";

/// The error of [`set_config`] in a system test.
const CONFIG_IN_SYSTEM_TEST: &str = "system tests cannot override config per test because \
     services read their own values; configure test values in `<name>.test.config.toml` instead";

/// A handle to a running test, returned by [`current`].
///
/// Cheap to clone and `Send`, so it can be passed to spawned threads or tasks
/// to associate their work with the test. The test's infrastructure stays alive
/// until both the test and all handles to it are dropped.
#[derive(Clone)]
pub struct TestScope {
    scope: Arc<Scope>,
}

impl TestScope {
    /// Makes the calling thread part of the test, until the guard is dropped.
    pub fn enter(&self) -> ScopeGuard<'_> {
        THREAD.with(|thread| thread.borrow_mut().entered.push(self.scope.clone()));
        ScopeGuard {
            _scope: PhantomData,
            _not_send: PhantomData,
        }
    }

    /// Runs a future as part of the test, on whatever thread polls it.
    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        let mut future = pin!(future);
        poll_fn(|cx| {
            let _guard = self.enter();
            future.as_mut().poll(cx)
        })
        .await
    }

    /// Returns the test name as reported by the test harness (its path within
    /// the crate, such as `tests::creates_a_user`), or `None` if the test has
    /// only been observed on worker threads so far.
    pub fn name(&self) -> Option<&str> {
        self.scope.name.get().map(String::as_str)
    }
}

/// Keeps the thread part of a test. Returned by [`TestScope::enter`].
pub struct ScopeGuard<'a> {
    _scope: PhantomData<&'a TestScope>,
    /// Entered on one thread, so left on it.
    _not_send: PhantomData<*const ()>,
}

impl Drop for ScopeGuard<'_> {
    fn drop(&mut self) {
        THREAD.with(|thread| thread.borrow_mut().entered.pop());
    }
}

/// What `#[encore::test]` expands to. Not for use by hand: it changes with the
/// macro.
#[doc(hidden)]
pub mod __private {
    use super::*;

    /// The test, as the macro sees it where it is written.
    pub struct TestInfo {
        pub module: &'static str,
        pub name: &'static str,
        pub file: &'static str,
        pub line: u32,
    }

    pub use super::fixture::FIXTURES;
    pub use linkme;

    /// The runtime to run the test in, from the macro's arguments.
    pub struct RuntimeConfig {
        pub multi_thread: bool,
        pub worker_threads: Option<usize>,
    }

    /// The fixture the test starts from, from the macro's arguments.
    pub enum FixtureArg {
        /// Its module's, if a module it is in has one.
        Module,
        Named(&'static Fixture),
        None,
    }

    /// Loads the test's fixture, before the test runs. Only in test mode:
    /// anywhere else there is nothing to load it into.
    async fn load_fixture(info: &TestInfo, fixture: FixtureArg) {
        // What the test starts from, when there is something to say.
        let choice = match fixture {
            FixtureArg::Module => fixture::for_module(info.module, true).map(Some),
            FixtureArg::Named(fixture) => Some(Some(fixture)),
            FixtureArg::None => Some(None),
        };
        let Some(choice) = choice else {
            return;
        };
        if core().test_scopes().is_none() {
            return;
        }
        let loaded = match choice {
            Some(fixture) => fixture.load().await,
            None => without_fixture(),
        };
        if let Err(err) = loaded {
            panic!("{}", err.message);
        }
    }

    /// Ends the test on this thread when dropped: its scope is let go of, and
    /// with it — once the runtime's threads have, too — its infrastructure.
    pub(in crate::testing) struct EndTest;

    impl Drop for EndTest {
        fn drop(&mut self) {
            THREAD.with(|thread| thread.borrow_mut().own = None);
        }
    }

    /// Begins the test on this thread: a scope of its own, before any call.
    fn begin(info: &TestInfo) -> (Arc<Scope>, EndTest) {
        // The process is a test runner's: see `runner_detected`.
        BEGUN.store(true, std::sync::atomic::Ordering::Relaxed);
        let scope = Scope::new();
        scope.set_module(info.module.to_string(), true);
        // As the test harness names it: the path within the crate.
        let module = info.module.split_once("::").map_or("", |(_, rest)| rest);
        let name = if module.is_empty() {
            info.name.to_string()
        } else {
            format!("{module}::{}", info.name)
        };
        let _ = scope.name.set(name);
        THREAD.with(|thread| thread.borrow_mut().own = Some(scope.clone()));
        (scope, EndTest)
    }

    /// Runs an `async fn` test: in a runtime of its own, as `#[tokio::test]`
    /// does, that is the test's from the start.
    pub fn run<R, F: Future<Output = R>>(
        info: TestInfo,
        config: RuntimeConfig,
        fixture: FixtureArg,
        failed: fn(&R) -> bool,
        test: F,
    ) -> R {
        // Dropped last, after the runtime has stopped its threads.
        let (scope, _end) = begin(&info);
        let reported = system::Reported::new(scope.clone());
        let mut builder = if config.multi_thread {
            tokio::runtime::Builder::new_multi_thread()
        } else {
            tokio::runtime::Builder::new_current_thread()
        };
        if let Some(threads) = config.worker_threads {
            builder.worker_threads(threads);
        }
        let runtime = builder
            .enable_all()
            .build()
            .expect("failed to build the test's Tokio runtime");
        with_runtimes(|runtimes| link(runtimes, runtime.handle().id(), &scope));
        drop(scope);
        let result = runtime.block_on(async {
            load_fixture(&info, fixture).await;
            test.await
        });
        reported.ended(failed(&result));
        result
    }

    /// What a test returned, for the macro to say whether it failed where
    /// it knows the type: an `Err` is a failure, as a panic is, and nothing
    /// else a test may return says. In a system test, a failed test says
    /// what it caused in the app.
    ///
    /// `(&Probe(&result)).failed()` is [`FailedIfErr`]'s for a `Result`,
    /// which it finds first, and [`NeverFailed`]'s for anything else.
    pub struct Probe<'a, R>(pub &'a R);

    pub trait FailedIfErr {
        fn failed(&self) -> bool;
    }

    impl<T, E> FailedIfErr for Probe<'_, Result<T, E>> {
        fn failed(&self) -> bool {
            self.0.is_err()
        }
    }

    pub trait NeverFailed {
        fn failed(&self) -> bool;
    }

    impl<R> NeverFailed for &Probe<'_, R> {
        fn failed(&self) -> bool {
            false
        }
    }

    /// Runs a test that is not `async`.
    pub fn run_sync<R, F: FnOnce() -> R>(
        info: TestInfo,
        fixture: FixtureArg,
        failed: fn(&R) -> bool,
        test: F,
    ) -> R {
        let (scope, _end) = begin(&info);
        let reported = system::Reported::new(scope);
        // Loading a fixture is `async`, though the test is not.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to build a Tokio runtime to load the test's fixture")
            .block_on(load_fixture(&info, fixture));
        let result = test();
        reported.ended(failed(&result));
        result
    }
}

/// One test, as this SDK tracks it: the threads and runtimes that are part of
/// it, and its infrastructure, which the core's test scope holds and releases
/// when the last thread that is part of the test lets go of it.
pub(crate) struct Scope {
    name: OnceLock<String>,
    /// The module the test is in, and whether that is its full path (with the
    /// crate, from `#[encore::test]`) or the test harness's (without).
    module: OnceLock<(String, bool)>,
    /// The core's scope, which holds the test's infrastructure and the values
    /// it gave secrets and configs: begun when the test first needs it, as
    /// only under `encore test` is there one.
    core: OnceLock<Arc<CoreScope>>,
    /// The values the test has given configs, in place of the app's, each
    /// already read as the config's type.
    configs: Mutex<HashMap<ConfigKey, Arc<dyn std::any::Any + Send + Sync>>>,
}

/// The scope and name a config is held under.
/// A config's name: a config name has one scope across the app.
type ConfigKey = &'static str;

impl Scope {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            name: OnceLock::new(),
            module: OnceLock::new(),
            core: OnceLock::new(),
            configs: Mutex::new(HashMap::new()),
        })
    }

    /// The scope a fixture is built in: the core's.
    fn building(core: Arc<CoreScope>, name: String) -> Arc<Self> {
        let scope = Self::new();
        let _ = scope.name.set(name);
        let _ = scope.core.set(core);
        scope
    }

    /// The core's scope for the test, begun if this is the first the test
    /// needs it.
    pub(crate) fn core_scope(&self) -> Result<&Arc<CoreScope>, Error> {
        if let Some(scope) = self.core.get() {
            return Ok(scope);
        }
        let scopes = core().test_scopes().ok_or_else(|| {
            Error::new(
                ErrCode::FailedPrecondition,
                "there is no current test: the process is not running under `encore test`",
            )
        })?;
        let scope = self
            .core
            .get_or_init(|| scopes.begin(self.name.get().map(String::as_str)));
        self.require_module_fixture();
        Ok(scope)
    }

    /// Notes the module the test is in.
    fn set_module(&self, module: String, full: bool) {
        let _ = self.module.set((module, full));
        self.require_module_fixture();
    }

    /// Makes a test in a module with a fixture of its own say what it starts
    /// from before it first uses a resource, rather than start from nothing:
    /// once both the module and the core's scope are known.
    fn require_module_fixture(&self) {
        let (Some(core), Some((module, full))) = (self.core.get(), self.module.get()) else {
            return;
        };
        if let Some(reason) = unloaded_module_fixture(module, *full) {
            core.require_use_fixture(reason);
        }
    }

    /// Sets what the test's resources start from. An error once it has some,
    /// unless it is what they started from.
    pub(crate) fn choose(&self, fixture: Option<&'static Fixture>) -> Result<(), Error> {
        self.core_scope()?
            .use_fixture(fixture.map(Fixture::name))
            .map_err(infra_err)
    }

    /// The value the test has given the secret, if it has.
    pub(crate) fn secret(&self, name: &str) -> Option<Arc<[u8]>> {
        self.core.get()?.secret(name)
    }

    /// The value the test has given the config, if it has.
    pub(crate) fn config(
        &self,
        name: &'static str,
    ) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        self.configs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    /// What the test has published to the topic `name`, in order.
    pub(crate) fn published(&self, name: &str) -> Vec<test_scope::Published> {
        self.core
            .get()
            .map(|core| core.published(name))
            .unwrap_or_default()
    }

    /// The test's instance of the bucket `name`, provisioned for this test
    /// when first asked for.
    pub(crate) fn bucket(&self, name: &'static str) -> Result<objects::Bucket, Error> {
        self.core_scope()?.bucket(&name.into()).map_err(infra_err)
    }

    /// The test's pool for the database `name`, on an instance of the database
    /// provisioned for this test when first asked for.
    pub(crate) fn database_pool(&self, name: &'static str) -> Result<Arc<Pool>, Error> {
        self.core_scope()?.database(&name.into()).map_err(infra_err)
    }

    /// The test's instance of the ClickHouse database `name`, provisioned and
    /// migrated for this test when first asked for.
    pub(crate) fn clickhouse_database(
        &self,
        name: &'static str,
    ) -> Result<Arc<encore_sdk_core::clickhouse::Database>, Error> {
        self.core_scope()?
            .clickhouse(&name.into())
            .map_err(infra_err)
    }

    /// The test's client for the Redis database `name`, on an instance of the
    /// database provisioned for this test when first asked for: with keys and
    /// channels no other test sees, and holding what the test's fixture left
    /// in it, or nothing.
    pub(crate) fn redis_client(
        &self,
        name: &'static str,
    ) -> Result<Arc<encore_sdk_core::cache::Client>, Error> {
        self.core_scope()?.redis(&name.into()).map_err(infra_err)
    }

    /// The connection string of the test's instance of the database `name`,
    /// for `access`.
    pub(crate) fn database_connection_string(
        &self,
        name: &'static str,
        access: Access,
    ) -> Result<String, Error> {
        self.core_scope()?
            .database_instance(&name.into())
            .map(|db| db.proxy_url(access))
            .map_err(infra_err)
    }
}

/// Why a test in the module `module` must say what it starts from, if a
/// module it is in has a fixture. `module` is a full path when `full`.
fn unloaded_module_fixture(module: &str, full: bool) -> Option<String> {
    let fixture = fixture::for_module(module, full)?;
    Some(format!(
        "this test is in a module with default fixture {:?}, but has not loaded it. \
         Use `#[encore::test]` to load it automatically, or call `.load().await?` on the \
         fixture (or `encore::testing::without_fixture()?`) before using any resources",
        fixture.name()
    ))
}

/// An error of the core's test scope: a test that cannot start from what it
/// asks for, or infrastructure that could not be provisioned.
fn infra_err(err: anyhow::Error) -> Error {
    if err.downcast_ref::<FixtureChoiceError>().is_some() {
        Error::new(ErrCode::FailedPrecondition, err.to_string())
    } else {
        Error::wrap(ErrCode::Unavailable, format!("{err:#}"))
    }
}

/// Runs `work` on the calling thread as the scope `scope`'s: in a runtime of
/// its own, whose threads are the scope's too.
fn run_in_scope<R>(scope: Arc<Scope>, work: impl Future<Output = R>) -> R {
    THREAD.with(|thread| thread.borrow_mut().own = Some(scope.clone()));
    // Dropped last, after the runtime has stopped its threads.
    let _end = __private::EndTest;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build a Tokio runtime");
    with_runtimes(|runtimes| link(runtimes, runtime.handle().id(), &scope));
    drop(scope);
    runtime.block_on(work)
}

/// The context a call to a service, or a publish, made now in `cx` is made
/// in. In a system test that is `cx` with the test added where `cx` has
/// none: the Request Context field that carries the test's id, and the
/// test's span for a context with no span, so that what the app does for
/// the test can be found. Anywhere else it is `cx`.
///
/// It panics on a thread no test can be told from: a call made there would
/// carry no test, and what the app did for it would be done on data no test
/// sees, and waited for by none. That is a mistake in the test, not a
/// failure for the caller to handle.
pub(crate) fn outgoing(
    cx: &encore_sdk_core::telemetry::opentelemetry::Context,
) -> encore_sdk_core::telemetry::opentelemetry::Context {
    try_outgoing(cx).unwrap_or_else(|err| panic!("{}", err.message))
}

/// [`outgoing`], for what is only recorded, as an operation's span: on a
/// thread no test can be told from, `cx`. The operation says so if it
/// needs a test.
pub(crate) fn outgoing_if_known(
    cx: &encore_sdk_core::telemetry::opentelemetry::Context,
) -> encore_sdk_core::telemetry::opentelemetry::Context {
    try_outgoing(cx).unwrap_or_else(|_| cx.clone())
}

/// [`outgoing`], failing where it panics.
fn try_outgoing(
    cx: &encore_sdk_core::telemetry::opentelemetry::Context,
) -> Result<encore_sdk_core::telemetry::opentelemetry::Context, Error> {
    if core().system_test().is_none() {
        return Ok(cx.clone());
    }
    outgoing_for(active(), cx)
}

/// [`outgoing`] in a system test's process, for `test`, the test the
/// calling thread belongs to as [`active`] finds it.
fn outgoing_for(
    test: Result<Option<Arc<Scope>>, Error>,
    cx: &encore_sdk_core::telemetry::opentelemetry::Context,
) -> Result<encore_sdk_core::telemetry::opentelemetry::Context, Error> {
    let Some(test) = test? else {
        return Ok(cx.clone());
    };
    Ok(test.core_scope()?.outgoing_context(cx))
}

/// The test the calling thread belongs to, if the process runs under `encore
/// test`: `None` otherwise, where resources are the app's own.
pub(crate) fn active() -> Result<Option<Arc<Scope>>, Error> {
    if core().test_scopes().is_none() {
        return Ok(None);
    }
    resolve().map(Some)
}

/// What a thread holds of the tests it is part of. Dropped when the thread
/// exits, which is what ends a test: its own thread exits when it is done, and
/// its runtime's threads with it.
#[derive(Default)]
struct ThreadScopes {
    /// The test this thread is the test harness's thread of.
    own: Option<Arc<Scope>>,
    /// The tests this thread joined through their runtime, kept alive by it.
    joined: Vec<Arc<Scope>>,
    /// The tests entered with [`TestScope::enter`], innermost last.
    entered: Vec<Arc<Scope>>,
}

thread_local! {
    static THREAD: RefCell<ThreadScopes> = RefCell::new(ThreadScopes::default());
}

/// Which test a Tokio runtime belongs to.
enum Link {
    Test(Weak<Scope>),
    /// Several tests run on it, so its threads belong to none in particular.
    Shared,
}

static RUNTIMES: Mutex<Option<HashMap<Id, Link>>> = Mutex::new(None);

fn with_runtimes<T>(f: impl FnOnce(&mut HashMap<Id, Link>) -> T) -> T {
    let mut runtimes = RUNTIMES.lock().unwrap_or_else(|e| e.into_inner());
    f(runtimes.get_or_insert_with(HashMap::new))
}

/// The name of the test a thread of this name is the test harness's thread of.
/// The harness names each test's thread after the test; the process's main
/// thread, unnamed threads and Tokio's own are not one.
/// Whether an `#[encore::test]` has begun in this process.
static BEGUN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the process is a test runner's, for the core to be in test mode
/// without `encore test`: an `#[encore::test]` has begun, cargo-nextest runs
/// it, or the thread asking is one the test harness named after its test.
/// Called on the thread that first needs the core.
pub(crate) fn runner_detected() -> bool {
    BEGUN.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var_os("NEXTEST").is_some()
        || test_name(std::thread::current().name()).is_some()
}

fn test_name(thread: Option<&str>) -> Option<&str> {
    thread.filter(|name| *name != "main" && !name.starts_with("tokio-"))
}

/// The test the calling thread belongs to: the one it entered, the one it is
/// the test harness's thread of, or the one whose runtime it is a thread of.
fn resolve() -> Result<Arc<Scope>, Error> {
    let handle = Handle::try_current().ok();
    let runtime = handle.as_ref().map(Handle::id);
    let thread = std::thread::current();
    THREAD.with(|state| {
        let mut state = state.borrow_mut();
        if let Some(scope) = state.entered.last() {
            return Ok(scope.clone());
        }

        // `#[encore::test]` began the test on this thread, whatever it is named.
        if let Some(scope) = &state.own {
            let scope = scope.clone();
            if let Some(id) = runtime {
                with_runtimes(|runtimes| link(runtimes, id, &scope));
            }
            return Ok(scope);
        }

        if let Some(name) = test_name(thread.name()) {
            let scope = match &state.own {
                Some(scope) => scope.clone(),
                None => {
                    // The runtime's other threads may have got here first.
                    let scope = runtime
                        .and_then(|id| {
                            with_runtimes(|runtimes| match runtimes.get(&id) {
                                Some(Link::Test(scope)) => {
                                    scope.upgrade().filter(|scope| scope.name.get().is_none())
                                }
                                _ => None,
                            })
                        })
                        .unwrap_or_else(Scope::new);
                    let _ = scope.name.set(name.to_string());
                    let module = name.rsplit_once("::").map_or("", |(module, _)| module);
                    scope.set_module(module.to_string(), false);
                    state.own = Some(scope.clone());
                    scope
                }
            };
            if let Some(id) = runtime {
                with_runtimes(|runtimes| link(runtimes, id, &scope));
            }
            return Ok(scope);
        }

        let Some(id) = runtime else {
            return Err(not_a_test_thread(thread.name()));
        };
        let scope = with_runtimes(|runtimes| {
            match runtimes.get(&id) {
                Some(Link::Shared) => return Err(shared_runtime(thread.name())),
                Some(Link::Test(scope)) => {
                    if let Some(scope) = scope.upgrade() {
                        return Ok(scope);
                    }
                }
                None => {}
            }
            // The first use of the runtime. If it has worker threads, this is
            // one, and got here before the test thread driving it: a test of
            // its own, which that thread adopts when it gets here. One without
            // is driven by this thread, which is not a test's.
            let multi_thread = handle
                .as_ref()
                .is_some_and(|handle| handle.runtime_flavor() != RuntimeFlavor::CurrentThread);
            if !multi_thread {
                return Err(not_a_test_thread(thread.name()));
            }
            let scope = Scope::new();
            link(runtimes, id, &scope);
            Ok(scope)
        })?;
        if !state
            .joined
            .iter()
            .any(|joined| Arc::ptr_eq(joined, &scope))
        {
            state.joined.push(scope.clone());
        }
        Ok(scope)
    })
}

/// Records that the runtime `id` is `scope`'s — or, if it already is another
/// running test's, that it is shared.
fn link(runtimes: &mut HashMap<Id, Link>, id: Id, scope: &Arc<Scope>) {
    let shared = match runtimes.get(&id) {
        Some(Link::Shared) => true,
        Some(Link::Test(current)) => current
            .upgrade()
            .is_some_and(|current| !Arc::ptr_eq(&current, scope)),
        None => false,
    };
    if !shared {
        // Runtimes that have ended leave their entries behind.
        runtimes.retain(|_, link| match link {
            Link::Test(scope) => scope.strong_count() > 0,
            Link::Shared => true,
        });
    }
    let link = if shared {
        Link::Shared
    } else {
        Link::Test(Arc::downgrade(scope))
    };
    runtimes.insert(id, link);
}

fn thread_label(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("thread {name:?}"),
        None => "an unnamed thread".to_string(),
    }
}

fn not_a_test_thread(thread: Option<&str>) -> Error {
    Error::new(
        ErrCode::FailedPrecondition,
        format!(
            "an Encore resource was used on {}, which Encore cannot link to a running test. \
             Each test gets infrastructure of its own, so Encore needs to know which test \
             this thread belongs to.\n\n\
             In the test, capture the scope and enter it on the new thread:\n\n    \
             let scope = encore::testing::current()?;\n    \
             std::thread::spawn(move || {{\n        \
             let _guard = scope.enter();\n        \
             …\n    \
             }});",
            thread_label(thread)
        ),
    )
}

fn shared_runtime(thread: Option<&str>) -> Error {
    Error::new(
        ErrCode::FailedPrecondition,
        format!(
            "an Encore resource was used on {}, in a Tokio runtime that several tests share, \
             so Encore cannot tell which test it belongs to. Each test gets infrastructure of \
             its own.\n\n\
             Run the work as part of its test:\n\n    \
             let scope = encore::testing::current()?;\n    \
             runtime.spawn(async move {{ scope.scope(work()).await }});",
            thread_label(thread)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_whose_test_cannot_be_told_is_refused() {
        // Sent, it would carry no test: what the app did for it would be
        // done on data no test sees. `outgoing` panics with the message.
        let cx = encore_sdk_core::telemetry::opentelemetry::Context::new();
        for (untold, says) in [
            (
                not_a_test_thread(Some("worker")),
                "cannot link to a running test",
            ),
            (shared_runtime(None), "several tests share"),
        ] {
            let err = outgoing_for(Err(untold), &cx).unwrap_err();
            assert_eq!(err.code, ErrCode::FailedPrecondition);
            assert!(err.message.contains(says), "{err}");
        }
        // Outside any test it carries none.
        assert!(outgoing_for(Ok(None), &cx).is_ok());
    }

    #[test]
    fn a_typed_config_value_is_given_in_its_files_form() {
        #[derive(serde::Serialize)]
        struct Limits {
            max: u32,
            timeout: config::Duration,
            key: secrets::Secret,
            note: Option<String>,
            tiers: Vec<Tier>,
        }
        #[derive(serde::Serialize)]
        struct Tier {
            name: &'static str,
            key: secrets::Secret,
        }
        let mut value = serde_json::to_value(Limits {
            max: 5,
            timeout: config::Duration(std::time::Duration::from_millis(1500)),
            key: secrets::Secret::new("StripeKey"),
            note: None,
            tiers: vec![Tier {
                name: "gold",
                key: secrets::Secret::new("GoldKey"),
            }],
        })
        .unwrap();
        config_form(&mut value);
        assert_eq!(
            value,
            serde_json::json!({
                "max": 5,
                "timeout": "1500000us",
                "tiers": [{"name": "gold"}],
            })
        );
        // The duration reads back as itself.
        assert_eq!(
            config::parse_duration("1500000us"),
            Some(std::time::Duration::from_millis(1500))
        );
    }

    /// The test the calling thread resolves to, by name and identity.
    fn here() -> Result<(Option<String>, usize), String> {
        resolve()
            .map(|scope| (scope.name.get().cloned(), Arc::as_ptr(&scope) as usize))
            .map_err(|err| err.message)
    }

    #[test]
    fn a_test_thread_is_its_test() {
        let (name, id) = here().unwrap();
        assert_eq!(
            name.as_deref(),
            Some("testing::tests::a_test_thread_is_its_test")
        );
        // The same test every time.
        assert_eq!(here().unwrap().1, id);
    }

    #[test]
    fn a_thread_the_test_starts_is_not_part_of_it_until_it_enters() {
        let (_, id) = here().unwrap();
        let scope = TestScope {
            scope: resolve().unwrap(),
        };

        let err = std::thread::spawn(here).join().unwrap().unwrap_err();
        assert!(err.contains("an unnamed thread"), "{err}");
        assert!(err.contains("scope.enter()"), "{err}");

        let entered = std::thread::spawn(move || {
            let inside = {
                let _guard = scope.enter();
                here()
            };
            (inside, here())
        })
        .join()
        .unwrap();
        assert_eq!(entered.0.unwrap().1, id);
        // Only while the guard is held.
        assert!(entered.1.is_err());
    }

    #[tokio::test]
    async fn a_current_thread_runtime_is_its_test() {
        let (name, id) = here().unwrap();
        assert!(name.is_some());
        assert_eq!(tokio::spawn(async { here() }).await.unwrap().unwrap().1, id);
        assert_eq!(
            tokio::task::spawn_blocking(here).await.unwrap().unwrap().1,
            id
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_multi_thread_runtime_is_its_test() {
        let (_, id) = here().unwrap();
        for _ in 0..8 {
            assert_eq!(tokio::spawn(async { here() }).await.unwrap().unwrap().1, id);
        }
        assert_eq!(
            tokio::task::spawn_blocking(here).await.unwrap().unwrap().1,
            id
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_test_adopts_what_its_runtime_started() {
        // A worker gets there first: a test with no name yet.
        let (name, id) = tokio::spawn(async { here() }).await.unwrap().unwrap();
        assert_eq!(name, None);
        // The test thread is that same test, and names it.
        let (name, adopted) = here().unwrap();
        assert_eq!(adopted, id);
        assert!(
            name.unwrap()
                .ends_with("a_test_adopts_what_its_runtime_started")
        );
        let (name, again) = tokio::spawn(async { here() }).await.unwrap().unwrap();
        assert_eq!(again, id);
        assert!(name.is_some());
    }

    #[test]
    fn tests_sharing_a_runtime_make_its_workers_ambiguous() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        // One test, holding its scope on the runtime…
        let first = std::thread::Builder::new()
            .name("tests::first".to_string())
            .spawn({
                let handle = handle.clone();
                move || {
                    let _enter = handle.enter();
                    let id = here().unwrap().1;
                    ready_tx.send(id).unwrap();
                    let _ = done_rx.recv();
                }
            })
            .unwrap();
        let first_id = ready_rx.recv().unwrap();
        // …while another starts on the same one.
        let second_id = std::thread::Builder::new()
            .name("tests::second".to_string())
            .spawn({
                let handle = handle.clone();
                move || {
                    let _enter = handle.enter();
                    here().unwrap().1
                }
            })
            .unwrap()
            .join()
            .unwrap();
        assert_ne!(first_id, second_id);

        // Each test thread is still its own test; the workers are neither's.
        let err = runtime.block_on(async { tokio::spawn(async { here() }).await.unwrap() });
        // `block_on` here runs on this test's own thread; the spawned task on a worker.
        let err = err.unwrap_err();
        assert!(err.contains("several tests share"), "{err}");
        assert!(err.contains("scope.scope("), "{err}");

        done_tx.send(()).unwrap();
        first.join().unwrap();
    }

    #[tokio::test]
    async fn a_future_runs_as_part_of_the_test_it_is_scoped_to() {
        let (_, id) = here().unwrap();
        let scope = TestScope {
            scope: resolve().unwrap(),
        };
        assert!(scope.name().unwrap().ends_with("it_is_scoped_to"));
        // On a thread of another runtime, which is no test's.
        let other = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(async {
                    let outside = here();
                    let inside = scope.scope(async { here().unwrap().1 }).await;
                    (outside, inside)
                })
        })
        .join()
        .unwrap();
        let err = other.0.unwrap_err();
        assert!(err.contains("cannot link to a running test"), "{err}");
        assert_eq!(other.1, id);
    }

    #[encore::test]
    async fn the_macro_runs_a_test_in_its_own_runtime() {
        let (name, id) = here().unwrap();
        // Named as the harness names it, without the crate.
        assert_eq!(
            name.as_deref(),
            Some("testing::tests::the_macro_runs_a_test_in_its_own_runtime")
        );
        assert_eq!(tokio::spawn(async { here() }).await.unwrap().unwrap().1, id);
        // A current-thread runtime, as `#[tokio::test]` gives by default.
        assert_eq!(
            Handle::current().runtime_flavor(),
            RuntimeFlavor::CurrentThread
        );
    }

    #[encore::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_macro_links_the_runtime_before_the_test_runs() -> Result<(), String> {
        // A worker gets there first, and already knows the test by name.
        let (name, id) = tokio::spawn(async { here() }).await.unwrap()?;
        assert!(name.unwrap().ends_with("before_the_test_runs"));
        assert_eq!(here()?.1, id);
        assert_eq!(Handle::current().metrics().num_workers(), 2);
        Ok(())
    }

    #[encore::test]
    #[should_panic(expected = "as any test")]
    async fn the_macro_keeps_the_tests_other_attributes() {
        panic!("as any test");
    }

    #[encore::test]
    fn the_macro_takes_a_test_that_is_not_async() {
        let (name, _) = here().unwrap();
        assert!(name.unwrap().ends_with("is_not_async"));
    }

    #[test]
    fn the_macro_ends_the_test_when_it_returns() {
        let weak = std::thread::spawn(|| {
            let weak = __private::run(
                __private::TestInfo {
                    module: "app::tests",
                    name: "returns",
                    file: file!(),
                    line: line!(),
                },
                __private::RuntimeConfig {
                    multi_thread: true,
                    worker_threads: Some(1),
                },
                __private::FixtureArg::Module,
                |_| false,
                async {
                    tokio::spawn(async { here().unwrap() }).await.unwrap();
                    Arc::downgrade(&resolve().unwrap())
                },
            );
            // Gone already, though this thread lives on.
            assert!(weak.upgrade().is_none());
            assert!(here().is_err());
        })
        .join();
        weak.unwrap();
    }

    mod billing {
        crate::fixture! {
            /// The module's fixture.
            pub static SEEDED for mod = async { Ok(()) };

            /// One to load by hand.
            pub static EXTRA: SEEDED = async { Ok(()) };
        }

        pub mod invoices {
            crate::fixture! {
                pub static INVOICED for mod: super::SEEDED = async { Ok(()) };
            }
        }
    }

    #[test]
    fn a_fixture_is_named_after_where_it_is_declared() {
        assert_eq!(
            billing::SEEDED.name(),
            "encore::testing::tests::billing::SEEDED"
        );
        assert_eq!(
            billing::invoices::INVOICED.name(),
            "encore::testing::tests::billing::invoices::INVOICED"
        );
        // Whether or not it is a module's.
        assert_eq!(
            billing::EXTRA.name(),
            "encore::testing::tests::billing::EXTRA"
        );
    }

    #[test]
    fn a_modules_fixture_is_found_from_the_tests_inside_it() {
        let found = |module: &str, full: bool| fixture::for_module(module, full).map(Fixture::name);
        // By the full path `#[encore::test]` knows a test by…
        assert_eq!(
            found("encore::testing::tests::billing", true),
            Some(billing::SEEDED.name())
        );
        assert_eq!(
            found("encore::testing::tests::billing::reports::monthly", true),
            Some(billing::SEEDED.name())
        );
        // …the innermost module's winning…
        assert_eq!(
            found("encore::testing::tests::billing::invoices", true),
            Some(billing::invoices::INVOICED.name())
        );
        // …and by the path without the crate the test harness names it by.
        assert_eq!(
            found("testing::tests::billing::invoices::overdue", false),
            Some(billing::invoices::INVOICED.name())
        );
        // A module that merely starts the same is not inside it, and a
        // fixture that is not a module's is nobody's.
        assert_eq!(found("encore::testing::tests::billing_reports", true), None);
        assert_eq!(found("encore::testing::tests", true), None);
        assert_eq!(found("testing::tests", false), None);
    }

    #[test]
    fn a_test_in_a_module_with_a_fixture_has_to_say_what_it_starts_from() {
        // One way or the other: the core's scope fails its first use of a
        // resource with this until it does.
        let reason = unloaded_module_fixture("testing::tests::billing::reports", false).unwrap();
        assert!(reason.contains("has not loaded it"), "{reason}");
        assert!(reason.contains(billing::SEEDED.name()), "{reason}");
        assert!(reason.contains("without_fixture()"), "{reason}");

        // Anywhere else, nothing said is no fixture.
        assert_eq!(unloaded_module_fixture("testing::tests", false), None);
    }

    #[test]
    fn a_scope_ends_with_the_threads_that_are_part_of_it() {
        let weak = std::thread::Builder::new()
            .name("tests::short_lived".to_string())
            .spawn(|| Arc::downgrade(&resolve().unwrap()))
            .unwrap()
            .join()
            .unwrap();
        assert!(weak.upgrade().is_none());

        // A handle keeps it alive past its thread.
        let scope = std::thread::Builder::new()
            .name("tests::held".to_string())
            .spawn(|| TestScope {
                scope: resolve().unwrap(),
            })
            .unwrap()
            .join()
            .unwrap();
        let weak = Arc::downgrade(&scope.scope);
        assert!(weak.upgrade().is_some());
        drop(scope);
        assert!(weak.upgrade().is_none());
    }
}
