use crate::clickhouse::ClickHouseDatabase;
use crate::napi_util::EnvMap;
use crate::postgres::SQLDatabase;
use crate::pubsub::{PubSubSubscription, PubSubSubscriptionConfig, PubSubTopic};
use crate::redis::RedisDatabase;
use crate::secret::Secret;
use crate::{meta, objects, runtime_config};
use encore_sdk_core::pubsub::SubName;
use napi::Ref;
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Error, JsUnknown, Status};
use napi::{JsFunction, bindgen_prelude::*};
use napi_derive::napi;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::thread;

// TODO: remove storing of result after `get_or_try_init` is stabilized
static RUNTIME: OnceLock<napi::Result<Arc<encore_sdk_core::Runtime>>> = OnceLock::new();

// Type constructors registered from javascript so we can create those type from rust
static TYPE_CONSTRUCTORS: EnvMap<Arc<TypeConstructorRefs>> = EnvMap::new();

struct TypeConstructorRefs {
    decimal: Ref<()>,
}

/// A shutdown result as JavaScript is told it.
fn result_name(result: encore_sdk_core::shutdown::ShutdownResult) -> &'static str {
    use encore_sdk_core::shutdown::ShutdownResult;
    match result {
        ShutdownResult::Success => "success",
        ShutdownResult::Timeout => "timeout",
        ShutdownResult::Failed => "failed",
    }
}

#[napi]
pub struct Runtime {
    pub(crate) runtime: Arc<encore_sdk_core::Runtime>,
}

#[napi]
impl Runtime {
    pub fn create_decimal(env: Env, val: &str) -> napi::Result<JsUnknown> {
        let constructors = TYPE_CONSTRUCTORS.get(env).ok_or_else(|| {
            Error::new(Status::GenericFailure, "Type constructors not initialized")
        })?;

        let constructor: JsFunction = env.get_reference_value(&constructors.decimal)?;
        constructor.call(None, &[env.create_string(val)?])
    }
}

#[napi(object)]
pub struct RuntimeTypeConstructors {
    pub decimal: JsFunction,
}

#[napi(object)]
pub struct RuntimeOptions {
    pub test_mode: Option<bool>,
    /// Whether the process is a test runner's, as the SDK finds from its
    /// environment: it is then in test mode without `encore test`, unless the
    /// core finds otherwise (`ENCORE_TEST=0`, `ENCORE_EXEC`, a runtime config
    /// in the environment).
    pub test_runner: Option<bool>,
    pub type_constructors: RuntimeTypeConstructors,
}

fn init_runtime(test_mode: bool, test_runner: bool) -> napi::Result<encore_sdk_core::Runtime> {
    // Initialize logging.
    encore_sdk_core::log::init();

    // `with_test_mode_from_env` / `with_exec_mode_from_env` connect to the
    // daemon's orchestration stream when `ENCORE_TEST` / `ENCORE_EXEC` is set,
    // or a test runner runs the process, supplying the runtime config (and
    // lazily provisioning infrastructure). They are no-ops otherwise, so the
    // env-var fallbacks below still apply for a normal run.
    encore_sdk_core::Runtime::builder()
        .with_test_mode(test_mode)
        .with_test_runner(test_runner)
        .with_test_mode_from_env()
        .with_exec_mode_from_env()
        .with_runtime_config_from_env()
        .build()
        .map_err(|e| {
            Error::new(
                Status::GenericFailure,
                format!("failed to initialize runtime: {e:?}"),
            )
        })
}

#[napi]
impl Runtime {
    #[napi(constructor)]
    pub fn new(env: Env, options: RuntimeOptions) -> napi::Result<Self> {
        // Test mode is on when explicitly requested, when running under a test
        // framework (`NODE_ENV=test`), or when `encore test` set `ENCORE_TEST`
        // (which also drives daemon-orchestrated infra provisioning).
        let test_mode = options.test_mode.unwrap_or_else(|| {
            std::env::var("NODE_ENV").is_ok_and(|val| val == "test")
                || std::env::var("ENCORE_TEST").is_ok_and(|val| !val.is_empty())
        });
        let test_runner = options.test_runner.unwrap_or(false);

        TYPE_CONSTRUCTORS.get_or_init(env, || {
            Arc::new(TypeConstructorRefs {
                decimal: env
                    .create_reference(options.type_constructors.decimal)
                    .expect("couldn't create reference to Decimal"),
            })
        });

        // One per process, in test mode too: each test's scope keeps its
        // infrastructure apart from the others'.
        let runtime = RUNTIME
            .get_or_init(|| {
                let runtime = Arc::new(init_runtime(test_mode, test_runner)?);
                if test_mode || runtime.test_scopes().is_some() {
                    // If we're running tests, there's no specific entrypoint so
                    // start the runtime in the background immediately.
                    let rt = runtime.clone();
                    thread::spawn(move || {
                        rt.run_blocking();
                    });
                }
                Ok(runtime)
            })
            .clone()?;

        Ok(Self { runtime })
    }

    /// Runs until shutdown completes, returning the process exit code: waits
    /// for a shutdown signal, then drains the infrastructure integrations. A
    /// `cooperative` shutdown cleans up once the app has drained its own work
    /// too ([`Runtime::mark_application_drained`]), or the deadline passed.
    /// The JS caller exits the process from Node's main thread with the
    /// returned code. `on_begin` is called on the event loop once the
    /// shutdown begins on a signal, so the app's shutdown work begins too: the
    /// app may not hear the signal itself, as it doesn't the console closing
    /// on Windows. The promise resolves only once it has returned.
    #[napi(ts_args_type = "cooperative?: boolean, onBegin?: () => void")]
    pub async fn run_forever(
        &self,
        cooperative: Option<bool>,
        on_begin: Option<ThreadsafeFunction<(), ErrorStrategy::Fatal>>,
    ) -> i32 {
        let cooperative = cooperative.unwrap_or(false);
        let runtime = self.runtime.clone();

        let handle = runtime.tokio_handle().clone();
        let done = handle.spawn(async move {
            let shutdown = encore_sdk_core::shutdown::run(runtime.shutdown_config().clone()).await;
            shutdown.cancelled().await;

            runtime.shutdown_controller().begin(cooperative);
            if let Some(on_begin) = on_begin {
                // Waits for it to have run: a non-cooperative cleanup can
                // complete before the event loop gets to it, and the caller
                // exits the process once this resolves.
                let (ran, has_run) = tokio::sync::oneshot::channel();
                on_begin.call_with_return_value(
                    (),
                    ThreadsafeFunctionCallMode::NonBlocking,
                    move |_: JsUnknown| {
                        let _ = ran.send(());
                        Ok(())
                    },
                );
                // Dropped unsent if it could not be called, or threw.
                let _ = has_run.await;
            }
            let result = match runtime.shutdown_controller().completed().await {
                Ok(result) => result,
                Err(err) => {
                    ::log::error!("failed to await shutdown completion: {err}");
                    encore_sdk_core::shutdown::ShutdownResult::Failed
                }
            };
            match result {
                encore_sdk_core::shutdown::ShutdownResult::Success => {
                    ::log::info!("shutdown complete");
                    0
                }
                encore_sdk_core::shutdown::ShutdownResult::Timeout
                | encore_sdk_core::shutdown::ShutdownResult::Failed => 1,
            }
        });

        done.await.unwrap_or(1)
    }

    /// Starts the shutdown once; the first call chooses the mode. A
    /// cooperative shutdown waits for [`Runtime::mark_application_drained`]
    /// (or the deadline) before cleanup.
    #[napi]
    pub fn begin_shutdown(&self, cooperative: bool) {
        let _guard = self.runtime.tokio_handle().enter();
        self.runtime.shutdown_controller().begin(cooperative);
    }

    /// Tells the runtime the application has drained its work.
    #[napi]
    pub fn mark_application_drained(&self) {
        self.runtime
            .shutdown_controller()
            .mark_application_drained();
    }

    /// Calls `handler` on the event loop as the shutdown begun with
    /// [`Runtime::begin_shutdown`] reaches each phase: `"started"`,
    /// `"cleanup"`, then `"completed"` with its result, `"success"`,
    /// `"timeout"` or `"failed"`. Unlike [`Runtime::shutdown_completed`],
    /// watching holds no handle open on the event loop.
    #[napi(ts_args_type = "handler: (phase: string, result?: string) => void")]
    pub fn watch_shutdown(&self, env: Env, handler: JsFunction) -> napi::Result<()> {
        type Update = (&'static str, Option<&'static str>);
        let mut tsfn: ThreadsafeFunction<Update, ErrorStrategy::Fatal> = handler
            .create_threadsafe_function(0, |ctx: ThreadSafeCallContext<Update>| {
                let (phase, result) = ctx.value;
                let phase = ctx.env.create_string(phase)?.into_unknown();
                Ok(match result {
                    Some(result) => vec![phase, ctx.env.create_string(result)?.into_unknown()],
                    None => vec![phase],
                })
            })?;
        tsfn.unref(&env)?;
        let runtime = self.runtime.clone();
        self.runtime.tokio_handle().spawn(async move {
            let controller = runtime.shutdown_controller();
            if controller.started().await.is_ok() {
                tsfn.call(("started", None), ThreadsafeFunctionCallMode::NonBlocking);
            }
            if controller.cleanup().await.is_ok() {
                tsfn.call(("cleanup", None), ThreadsafeFunctionCallMode::NonBlocking);
            }
            let result = match controller.completed().await {
                Ok(result) => result_name(result),
                Err(err) => {
                    ::log::error!("failed to await shutdown completion: {err}");
                    "failed"
                }
            };
            tsfn.call(
                ("completed", Some(result)),
                ThreadsafeFunctionCallMode::NonBlocking,
            );
        });
        Ok(())
    }

    /// Calls `handler` on the event loop once the daemon asks this process to
    /// stop through the event it gave it, as it does on Windows, which has no
    /// SIGTERM, instead of sending Ctrl-Break. Returns false, and calls
    /// nothing, when there is no such request to wait for: on Unix, or when
    /// the process was not given an event. Waiting holds no handle open on
    /// the event loop.
    ///
    /// Waiting tells the daemon not to send Ctrl-Break: watch only where the
    /// request begins the shutdown, as SIGTERM does.
    #[napi(ts_args_type = "handler: () => void")]
    pub fn watch_stop_request(&self, env: Env, handler: JsFunction) -> napi::Result<bool> {
        // Made first, so that nothing fails once the daemon is told this
        // process listens.
        let mut tsfn: ThreadsafeFunction<(), ErrorStrategy::Fatal> = handler
            .create_threadsafe_function(0, |_: ThreadSafeCallContext<()>| {
                Ok(Vec::<JsUnknown>::new())
            })?;
        tsfn.unref(&env)?;
        let requested = match encore_sdk_core::shutdown::listen_stop_request() {
            Ok(Some(requested)) => requested,
            Ok(None) => return Ok(false),
            Err(err) => {
                // The daemon then sends Ctrl-Break, as it does to a process
                // that doesn't listen.
                ::log::warn!("failed to listen for the stop request: {err}");
                return Ok(false);
            }
        };
        self.runtime.tokio_handle().spawn(async move {
            requested.await;
            tsfn.call((), ThreadsafeFunctionCallMode::NonBlocking);
        });
        Ok(true)
    }

    /// The shutdown's phase: `"not-started"`, `"started"`, `"cleanup"` or
    /// `"completed"`.
    #[napi]
    pub fn shutdown_phase(&self) -> &'static str {
        use encore_sdk_core::shutdown::ShutdownPhase;
        match self.runtime.shutdown_controller().phase() {
            ShutdownPhase::NotStarted => "not-started",
            ShutdownPhase::Started => "started",
            ShutdownPhase::Cleanup => "cleanup",
            ShutdownPhase::Completed => "completed",
        }
    }

    /// How long the shutdown may take before cleanup begins regardless, in
    /// milliseconds from its beginning.
    #[napi]
    pub fn shutdown_timeout_ms(&self) -> f64 {
        self.runtime.shutdown_config().total.as_secs_f64() * 1000.0
    }

    /// Begins cleanup without waiting for the app to drain. Fails if the
    /// shutdown has not begun.
    #[napi]
    pub fn force_shutdown_cleanup(&self) -> napi::Result<()> {
        self.runtime
            .shutdown_controller()
            .force_cleanup()
            .map_err(|err| Error::new(Status::GenericFailure, err.to_string()))
    }

    /// Finishes the shutdown of an app that is exiting on its own, blocking
    /// until cleanup completes: from `process.on('exit')`, after which no
    /// JavaScript runs. Returns the exit code, as
    /// [`Runtime::shutdown_completed`] does.
    #[napi]
    pub fn finish_shutdown_sync(&self) -> i32 {
        let handle = self.runtime.tokio_handle();
        let controller = self.runtime.shutdown_controller();
        {
            let _guard = handle.enter();
            controller.begin(false);
        }
        controller.mark_application_drained();
        // Work waiting on JavaScript, as a Pub/Sub handler does, cannot finish.
        let _ = controller.force_cleanup();
        match handle.block_on(controller.completed()) {
            Ok(result) => result.code(),
            Err(err) => {
                ::log::error!("failed to await shutdown completion: {err}");
                1
            }
        }
    }

    /// Waits for cleanup to complete after [`Runtime::begin_shutdown`],
    /// returning its result: `"success"` when it finished within the
    /// deadline, `"timeout"` when it did not, or `"failed"`.
    #[napi]
    pub async fn shutdown_completed(&self) -> &'static str {
        match self.runtime.shutdown_controller().completed().await {
            Ok(result) => result_name(result),
            Err(err) => {
                ::log::error!("failed to await shutdown completion: {err}");
                "failed"
            }
        }
    }

    #[napi]
    pub fn sql_database(&self, encore_name: String) -> SQLDatabase {
        let encore_name: encore_sdk_core::EncoreName = encore_name.into();
        let db = self.runtime.postgres().database(&encore_name);
        SQLDatabase::new(db)
    }

    #[napi]
    pub fn clickhouse_database(&self, encore_name: String) -> ClickHouseDatabase {
        let encore_name: encore_sdk_core::EncoreName = encore_name.into();
        ClickHouseDatabase::new(self.runtime.clickhouse().database(&encore_name))
    }

    #[napi]
    pub fn pubsub_topic(&self, encore_name: String) -> napi::Result<PubSubTopic> {
        let topic = self
            .runtime
            .pubsub()
            .topic(encore_name.into())
            .ok_or_else(|| Error::new(Status::GenericFailure, "topic not found"))?;
        Ok(PubSubTopic::new(topic))
    }

    #[napi]
    pub fn bucket(&self, encore_name: String) -> napi::Result<objects::Bucket> {
        let bkt = self
            .runtime
            .objects()
            .bucket(encore_name.into())
            .ok_or_else(|| Error::new(Status::GenericFailure, "bucket not found"))?;
        Ok(objects::Bucket::new(
            bkt,
            self.runtime.tokio_handle().clone(),
        ))
    }

    #[napi]
    pub fn redis_database(&self, encore_name: String) -> RedisDatabase {
        RedisDatabase::new(self.runtime.cache().cluster(&encore_name.into()))
    }

    #[napi]
    pub fn pubsub_subscription(
        &self,
        env: Env,
        cfg: PubSubSubscriptionConfig,
    ) -> napi::Result<PubSubSubscription> {
        let handler = Arc::new(cfg.to_handler(env)?);
        let sub = self
            .runtime
            .pubsub()
            .subscription(SubName {
                topic: cfg.topic_name.into(),
                subscription: cfg.subscription_name.into(),
            })
            .ok_or_else(|| Error::new(Status::GenericFailure, "subscription not found"))?;
        Ok(PubSubSubscription::new(sub, handler))
    }

    /// Each test's infrastructure: null outside test mode.
    #[napi]
    pub fn test_scopes(&self) -> Option<crate::test_scope::TestScopes> {
        self.runtime
            .test_scopes()
            .map(|_| crate::test_scope::TestScopes::new(self.runtime.clone()))
    }

    /// What the app's .env files set for a test process, for the SDK to set
    /// those `process.env` lacks: `encore test` started it with them, a test
    /// runner did not. Empty outside test mode.
    #[napi]
    pub fn test_dotenv(&self) -> HashMap<String, String> {
        self.runtime.test_dotenv().into_iter().collect()
    }

    /// How the Request Context field `name` travels, as the app declares it;
    /// null when the runtime config lists no such field.
    #[napi]
    pub fn reqctx_field(&self, name: String) -> Option<ReqctxField> {
        let field = self.runtime.reqctx_fields().get(&name)?;
        Some(ReqctxField {
            pubsub: field.pubsub,
            trace: field.trace,
        })
    }

    /// The config given to the service this process hosts, whatever its
    /// scope, if the runtime config has one of the name: a config name has one
    /// scope across the app.
    #[napi]
    pub fn config(&self, encore_name: String) -> Option<crate::config::Config> {
        self.runtime
            .configs()
            .get(&encore_name)
            .map(|c| crate::config::Config::new(c, self.runtime.tokio_handle().clone()))
    }

    /// The secret given to the service this process hosts, whatever its scope:
    /// a name has one scope across the app.
    #[napi]
    pub fn secret(&self, encore_name: String) -> Option<Secret> {
        self.runtime
            .secrets()
            .get(encore_name.into())
            .map(Secret::new)
    }

    /// Whether a secret [`secret`](Self::secret) has no value of reads as `""`
    /// rather than failing: only where the app runs locally, as `encore run`
    /// and `encore test` do, where a secret lacks a value until it is set.
    #[napi]
    pub fn unset_secrets_read_empty(&self) -> bool {
        self.runtime.secrets().unset_reads_empty()
    }

    /// The telemetry pipeline's span lifecycle calls.
    #[napi]
    pub fn telemetry(&self) -> crate::telemetry::Pipeline {
        crate::telemetry::Pipeline::new(self.runtime.telemetry().clone())
    }

    /// The meter provider's instrument calls.
    #[napi]
    pub fn meters(&self) -> crate::meter::Meters {
        crate::meter::Meters::new(self.runtime.host_meters())
    }

    /// Returns the version of the Encore runtime being used
    #[napi]
    pub fn version() -> String {
        encore_sdk_core::version().to_string()
    }

    #[napi]
    pub fn redact(&self, spec: String, payload: Buffer) -> napi::Result<String> {
        let bytes = encore_sdk_core::redaction_binding::apply(
            self.runtime.redactor(),
            spec.as_bytes(),
            &payload,
        )
        .map_err(Error::from_reason)?;
        String::from_utf8(bytes).map_err(|_| Error::from_reason("invalid redaction result"))
    }

    #[napi]
    pub fn app_meta(&self) -> meta::AppMeta {
        let md = self.runtime.app_meta();
        md.clone().into()
    }

    /// The gateways and frontends the service is given, by name.
    #[napi]
    pub fn components(&self) -> meta::Components {
        self.runtime.components().into()
    }

    #[napi]
    pub fn runtime_config(&self) -> runtime_config::RuntimeConfig {
        let rt = self.runtime.runtime_config();
        rt.clone().into()
    }

    /// Tells the runtime that the service's Pub/Sub subscriptions have been
    /// started, enabling missing-handler warnings for declared subscriptions
    /// without a handler.
    #[napi]
    pub fn subscriptions_started(&self) {
        self.runtime.pubsub().subscriptions_started();
    }
}

#[napi]
pub struct Decimal {
    inner: encore_sdk_core::api::Decimal,
}

#[napi]
impl Decimal {
    #[napi(constructor)]
    pub fn new(value: String) -> napi::Result<Self> {
        match encore_sdk_core::api::Decimal::from_str(&value) {
            Ok(decimal) => Ok(Self { inner: decimal }),
            Err(err) => Err(Error::new(
                Status::InvalidArg,
                format!("Invalid decimal format: '{}'", err),
            )),
        }
    }

    #[napi(js_name = "toString")]
    pub fn js_to_string(&self) -> String {
        self.inner.to_string()
    }

    #[napi]
    pub fn add(&self, other: &Decimal) -> Decimal {
        use std::ops::Add;
        Decimal {
            inner: self.inner.add(&other.inner),
        }
    }

    #[napi]
    pub fn sub(&self, other: &Decimal) -> Decimal {
        use std::ops::Sub;
        Decimal {
            inner: self.inner.sub(&other.inner),
        }
    }

    #[napi]
    pub fn mul(&self, other: &Decimal) -> Decimal {
        use std::ops::Mul;
        Decimal {
            inner: self.inner.mul(&other.inner),
        }
    }

    #[napi]
    pub fn div(&self, other: &Decimal) -> Decimal {
        use std::ops::Div;
        Decimal {
            inner: self.inner.div(&other.inner),
        }
    }
}

/// How a declared Request Context field travels.
#[napi(object)]
pub struct ReqctxField {
    /// Carried on the Pub/Sub messages published with it set.
    pub pubsub: bool,
    /// Put on the spans started with it set.
    pub trace: bool,
}
