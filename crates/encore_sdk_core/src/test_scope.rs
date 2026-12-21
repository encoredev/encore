//! Per-test isolation under `encore test`.
//!
//! In test mode every [`TestScope`] is one test's infrastructure: its own
//! instances of the app's Postgres databases, Redis databases and buckets,
//! provisioned through the daemon when the test first uses each, and released
//! when the scope is dropped. A scope also holds what the test published, and
//! the values it gave secrets and configs in place of the app's.
//!
//! A scope is named by an opaque id, [`TestScope::id`], which is also the
//! instance id its resources are provisioned under. Which test a call belongs
//! to is the SDK's to work out — from the thread, the task, a context value —
//! as only the SDK knows its language's test runners. An SDK that hands the id
//! across a language boundary looks the scope up again with
//! [`TestScopes::get`].
//!
//! The scopes exist only in `encore test` test mode: see
//! [`Runtime::test_scopes`](crate::Runtime::test_scopes).
//!
//! # Fixtures
//!
//! A test starts from its resources' initial state — an empty, migrated
//! database, an empty bucket — or from a fixture: a state a setup saved, built
//! once per test run and copied for each test that starts from it. What a
//! test starts from is settled at its first use of a resource, and can't
//! change after that ([`TestScope::use_fixture`]). A fixture is built in a
//! scope of its own: [`TestScopes::acquire_fixture`], then
//! [`TestScopes::save_fixture`].
//!
//! # Delivering
//!
//! Nothing handles what a test publishes on its own. A test hands it to a
//! subscription's handler itself, through its SDK's `deliver`, which asks
//! [`TestScope::next_delivery`] for each message in turn and settles it with
//! [`TestScope::settle_delivery`]. Each (topic, subscription) has a cursor of
//! its own, so two subscriptions to a topic each see every message once, and
//! a message the subscription's filter does not match is never handed over.
//!
//! # System tests
//!
//! In a system test's process ([`system_test`](crate::system_test)) the
//! services run, in the app's test session, and a scope is the test as the
//! session knows it rather than a set of instances of its own:
//!
//! - its id is unique to this run of the test, and travels with every call
//!   and message the test makes as the Request Context field `encore-test`
//!   ([`TestScope::carry`]), so that what the app did for the test can be
//!   found;
//! - it has a span, the root of the test's trace, which its calls are
//!   children of;
//! - what it publishes is sent, and the subscriptions handle it where they
//!   run: a test waits for that with [`TestScope::settled`], and delivers
//!   nothing itself;
//! - its instances of the resources are the test's across the session:
//!   the ones the services do the test's work on
//!   ([`test_data`](crate::test_data)), unless its suite's tests share the
//!   session's own data.
//!
//! # Not here yet
//!
//! - A service URL given for one test (`set_service_url`) would be one more
//!   override beside [`TestScope::set_secret`], read where an SDK looks up a
//!   service's base URL.
//! - Metrics recorded under test (`recorded`) would need the meter provider to
//!   record per scope; nothing records metrics under test today.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::SystemTime;

use opentelemetry::KeyValue;
use opentelemetry::trace::{Span as _, SpanContext, SpanKind, Tracer as _};

use crate::encore::parser::meta::v2::PubSubFilter;
use crate::names::EncoreName;
use crate::postgres::{Access, Pool};
use crate::resolver::{FixtureAcquired, ResourceResolver};
use crate::system_test::{Outcome, SystemTest, TEST_FIELD};
use crate::telemetry::propagation;
use crate::telemetry::semconv::attr;
use crate::telemetry::{Span, SpanContextExt};
use crate::{Resources, cache, clickhouse, objects, reqctx};

/// The test scopes of a runtime in `encore test` test mode.
pub struct TestScopes {
    resources: Arc<Resources>,
    resolver: Arc<dyn ResourceResolver>,
    /// The scopes that are alive, by id: dropped scopes remove themselves.
    live: Arc<Registry>,
    /// The filters of the app's subscriptions, by topic and subscription.
    filters: Arc<Filters>,
    /// The test session the process's tests run against, when they are
    /// system tests.
    system: Option<Arc<SystemTest>>,
}

type Registry = Mutex<HashMap<String, Weak<TestScope>>>;

type Filters = HashMap<(EncoreName, EncoreName), encore_pubsub_filter::Filter>;

/// The filter whose tree the metadata holds: `None` if the tree is missing a
/// part.
fn filter_from_proto(filter: &PubSubFilter) -> Option<encore_pubsub_filter::Filter> {
    use crate::encore::parser::meta::v2::pub_sub_filter::{Expr, expr, test};
    use encore_pubsub_filter::{Condition, Expr as Tree, Test};

    fn tree(e: &Expr) -> Option<Tree> {
        let exprs = |es: &[Expr]| es.iter().map(tree).collect::<Option<Vec<_>>>();
        Some(match e.expr.as_ref()? {
            expr::Expr::AllOf(all) => Tree::AllOf(exprs(&all.exprs)?),
            expr::Expr::AnyOf(any) => Tree::AnyOf(exprs(&any.exprs)?),
            expr::Expr::Test(t) => Tree::Test(Test {
                attribute: t.attribute.clone(),
                negated: t.negated,
                condition: match t.condition.as_ref()? {
                    test::Condition::Present(()) => Condition::Present,
                    test::Condition::Values(v) => Condition::In(v.values.clone()),
                    test::Condition::Prefix(p) => Condition::HasPrefix(p.clone()),
                },
            }),
        })
    }

    tree(filter.expr.as_ref()?).map(encore_pubsub_filter::Filter::from_expr)
}

/// The most messages an SDK's `deliver` hands over in one call: more is a
/// handler that publishes to its own topic for ever.
pub const MAX_DELIVERIES: usize = 10_000;

/// What [`TestScopes::acquire_fixture`] says to do.
pub enum FixtureBuild {
    /// The fixture is built: tests can start from it.
    Ready,
    /// The caller is to build it: run the fixture's setup with this scope's
    /// resources, then [`TestScopes::save_fixture`], or
    /// [`TestScopes::fail_fixture`] if the setup fails.
    Build(Arc<TestScope>),
}

/// A test cannot have what it asks to start from: it has used a resource
/// already, or has not said what it starts from where it must. Every other
/// error from a scope's resources is a failure to provision them.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct FixtureChoiceError(String);

impl TestScopes {
    pub(crate) fn new(resources: Arc<Resources>, resolver: Arc<dyn ResourceResolver>) -> Self {
        Self {
            resources,
            resolver,
            live: Arc::default(),
            filters: Arc::default(),
            system: None,
        }
    }

    /// Makes every test begun from here on a system test's, of the session
    /// `system`. Before any test begins.
    pub(crate) fn set_system(&mut self, system: Arc<SystemTest>) {
        self.system = Some(system);
    }

    /// The test session the process's tests run against, when they are
    /// system tests.
    pub fn system(&self) -> Option<&Arc<SystemTest>> {
        self.system.as_ref()
    }

    /// Notes the filters of the app's subscriptions, as the daemon gave them
    /// the process: `(topic, subscription, filter)`, the filter as the
    /// metadata holds it. Before any test begins. One the daemon did not
    /// send the tree of, as a daemon from before filters were CEL does not,
    /// filters nothing.
    pub(crate) fn set_filters<'a>(
        &mut self,
        filters: impl IntoIterator<Item = (&'a str, &'a str, Option<&'a PubSubFilter>)>,
    ) {
        let mut read = Filters::new();
        for (topic, subscription, filter) in filters {
            match filter.and_then(filter_from_proto) {
                Some(filter) => {
                    read.insert((topic.into(), subscription.into()), filter);
                }
                None => tracing::warn!(
                    "the encore daemon did not send the filter of subscription \
                     {subscription:?} on topic {topic:?}, so a test delivers it every message; \
                     use the same version of the encore CLI as of the SDK"
                ),
            }
        }
        self.filters = Arc::new(read);
    }

    /// Begins a test: a scope with no resources yet, each provisioned when
    /// the test first asks for it. `name` is for diagnostics only. The
    /// test's resources are released when the last `Arc` to it is dropped.
    pub fn begin(&self, name: Option<&str>) -> Arc<TestScope> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = match &self.system {
            // Unique within the process, whose id keeps it apart from other
            // processes' tests: the daemon names the instances after it.
            None => format!(
                "t{:x}x{:x}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ),
            // Unique to this run of the test, like a span's: what the test
            // caused is found by it in the session's telemetry, which
            // outlives the process.
            Some(_) => format!("{:016x}", rand::random::<u64>()),
        };
        let run = self
            .system
            .as_ref()
            .map(|system| SystemRun::begin(system.clone(), &self.resources, &id, name));
        let scope = Arc::new(TestScope {
            id: id.clone(),
            run,
            name: name.map(str::to_string),
            resources: self.resources.clone(),
            live: Arc::downgrade(&self.live),
            fixture: Mutex::default(),
            databases: Mutex::default(),
            buckets: Mutex::default(),
            redis: Mutex::default(),
            clickhouse: Mutex::default(),
            published: Mutex::default(),
            filters: self.filters.clone(),
            deliveries: Mutex::default(),
            secrets: Mutex::default(),
            configs: Mutex::default(),
        });
        lock(&self.live).insert(id, Arc::downgrade(&scope));
        scope
    }

    /// The scope with the id `id`, if it is alive.
    pub fn get(&self, id: &str) -> Option<Arc<TestScope>> {
        lock(&self.live).get(id).and_then(Weak::upgrade)
    }

    /// Asks for the fixture `name`, which starts from the fixture `parent` if
    /// there is one. Blocks while another process builds it, and may return
    /// [`FixtureBuild::Build`]: a scope starting from `parent`, for the caller
    /// to build the fixture in. Call it off any async runtime's threads.
    pub fn acquire_fixture(
        &self,
        name: &str,
        parent: Option<&str>,
    ) -> anyhow::Result<FixtureBuild> {
        let scope = self.begin(Some(&format!("fixture {name:?}")));
        scope.use_fixture(parent)?;
        match self.resolver.acquire_fixture(name, &scope.id)? {
            FixtureAcquired::Ready => Ok(FixtureBuild::Ready),
            FixtureAcquired::Build => Ok(FixtureBuild::Build(scope)),
        }
    }

    /// Saves what the setup left in `built`'s resources as the fixture `name`.
    /// They are the fixture's from then on: dropping `built` no longer
    /// releases them, and it must not be used again. Blocks until the daemon
    /// has saved them.
    pub fn save_fixture(&self, name: &str, built: &TestScope) -> anyhow::Result<()> {
        let parent = match &lock(&built.fixture).choice {
            Choice::Named(parent) => parent.clone(),
            Choice::None | Choice::Unset => String::new(),
        };
        // A system test's fixture is what the app made of its setup: what
        // the setup set in motion is part of it, and is waited for.
        if built.is_system() {
            built.settled(None)?;
        }
        built.forget();
        self.resolver.save_fixture(name, &built.id, &parent)
    }

    /// Gives up building the fixture `name`, with the reason to show whoever
    /// is waiting for it.
    pub fn fail_fixture(&self, name: &str, message: &str) {
        self.resolver.fail_fixture(name, message);
    }
}

/// A system test as its app's test session knows it: what its scope holds
/// beside a service test's.
struct SystemRun {
    system: Arc<SystemTest>,
    /// The test's own span, the root of its trace, until the test ends.
    span: Mutex<Option<Span>>,
    /// The span's context, marked as a request Encore handed a service is
    /// (`encore=rc`): what a call made for the test continues, so that the
    /// session's proxy sees a call that carries its context. Invalid when
    /// the process records no spans.
    context: SpanContext,
    /// The test's id as the Request Context field `encore-test` carries
    /// it: its wire form.
    field: String,
    /// How the test ended, once its runner has said.
    outcome: Mutex<Outcome>,
    /// When the test began, and the name its process's spans are recorded
    /// under: for its own span, where it is read before it has ended.
    started_unix_nanos: u64,
    service: String,
}

impl SystemRun {
    fn begin(system: Arc<SystemTest>, resources: &Resources, id: &str, name: Option<&str>) -> Self {
        let name = name.unwrap_or("test");
        let tracer = resources.telemetry().tracer();
        let builder = tracer
            .span_builder(name.to_string())
            .with_kind(SpanKind::Internal)
            .with_attributes(vec![
                KeyValue::new(attr::ENCORE_TEST_ID, id.to_string()),
                KeyValue::new(attr::ENCORE_TEST_NAME, name.to_string()),
                KeyValue::new(attr::ENCORE_TEST_SUITE, system.suite().to_string()),
            ]);
        // A test's trace is always kept: it is what the test is read back
        // from.
        let span = tracer.build_sampled(builder, &opentelemetry::Context::new());
        let own = span.span_context().clone();
        let state = own
            .trace_state()
            .insert(propagation::MARK_KEY, propagation::mark(true))
            .unwrap_or_else(|_| own.trace_state().clone());
        let context = SpanContext::new(
            own.trace_id(),
            own.span_id(),
            own.trace_flags(),
            own.is_remote(),
            state,
        );
        let trace_id = match own.is_valid() {
            true => own.trace_id().to_string(),
            false => String::new(),
        };
        system.began(id, name, &trace_id);
        // A field's value travels as its JSON, here a string's.
        let json = serde_json::Value::String(id.to_string()).to_string();
        SystemRun {
            system,
            span: Mutex::new(Some(span)),
            context,
            field: reqctx::encode(json.as_bytes()),
            outcome: Mutex::default(),
            started_unix_nanos: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|since| since.as_nanos() as u64)
                .unwrap_or_default(),
            service: resources
                .telemetry()
                .resource()
                .attrs()
                .iter()
                .find(|kv| kv.key.as_str() == attr::SERVICE_NAME)
                .map(|kv| kv.value.as_str().into_owned())
                .unwrap_or_default(),
        }
    }

    fn end(&self, id: &str) {
        let outcome = *lock(&self.outcome);
        if let Some(mut span) = lock(&self.span).take() {
            if outcome == Outcome::Failed {
                span.set_status(opentelemetry::trace::Status::error("the test failed"));
            }
            span.end();
        }
        self.system.ended(id, outcome);
    }
}

/// One test's infrastructure and overrides. See the [module docs](self).
pub struct TestScope {
    id: String,
    /// The test as its app's test session knows it: a system test's only.
    run: Option<SystemRun>,
    name: Option<String>,
    resources: Arc<Resources>,
    live: Weak<Registry>,
    /// What the test's resources start from.
    fixture: Mutex<FixtureState>,
    databases: Mutex<HashMap<EncoreName, Arc<Pool>>>,
    /// The buckets the test has an instance of.
    buckets: Mutex<HashSet<EncoreName>>,
    /// The test's client for each Redis database it has an instance of.
    redis: Mutex<HashMap<EncoreName, Arc<cache::Client>>>,
    /// The ClickHouse databases provisioned for this test.
    clickhouse: Mutex<HashMap<EncoreName, Arc<clickhouse::Database>>>,
    /// What the test has published, by topic.
    published: Mutex<HashMap<EncoreName, Vec<Published>>>,
    /// The filters of the app's subscriptions.
    filters: Arc<Filters>,
    /// How far each subscription is in what the test published to its topic,
    /// by topic and subscription.
    deliveries: Mutex<HashMap<(EncoreName, EncoreName), Cursor>>,
    /// The values the test has given secrets, in place of the app's.
    secrets: Mutex<HashMap<EncoreName, Arc<[u8]>>>,
    /// The values the test has given configs, checked against their schemas.
    /// A config name has one scope across the app, so it is the name alone.
    configs: Mutex<HashMap<String, serde_json::Value>>,
}

#[derive(Default)]
struct FixtureState {
    choice: Choice,
    /// Settled: the test has asked for a resource, so what it starts from
    /// can't change.
    used: bool,
    /// Why the test must say what it starts from before its first use of a
    /// resource, if it must.
    unsaid: Option<String>,
}

/// What a test's resources start from.
#[derive(Clone, Default, PartialEq, Eq)]
enum Choice {
    /// Not said yet: settled at the first use of a resource.
    #[default]
    Unset,
    /// Their initial state.
    None,
    /// The fixture of this name.
    Named(String),
}

/// How far a subscription is in what a test published to its topic: the
/// index of the next message to hand it, and how many times that one has been
/// handed over and not handled.
#[derive(Default)]
struct Cursor {
    next: usize,
    failed: u32,
}

/// What a system test's calls and messages carry of the test: see
/// [`TestScope::carry`].
#[derive(Debug, Clone, Copy)]
pub struct Carried<'a> {
    /// The value of the Request Context field [`TEST_FIELD`], in a field's
    /// wire form.
    pub field: &'a str,
    /// The test's span, marked as a request handed to a service is. `None`
    /// where the process records no spans.
    pub context: Option<&'a SpanContext>,
}

impl Carried<'_> {
    /// The name of the header the field travels in on a call.
    pub fn header_name() -> String {
        format!("{}{TEST_FIELD}", reqctx::HEADER_PREFIX)
    }

    /// The name of the attribute the field travels in on a message.
    pub fn attribute_name() -> String {
        format!("{}{TEST_FIELD}", reqctx::ATTRIBUTE_PREFIX)
    }

    /// The headers a call made for the test carries, as lowercase names and
    /// values: the field, and the test's span as `traceparent` and
    /// `tracestate`. For a client that is not the SDK's own, which adds
    /// them itself where a request has none.
    pub fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![(Self::header_name(), self.field.to_string())];
        headers.extend(
            self.traceparent()
                .map(|value| ("traceparent".to_string(), value)),
        );
        headers.extend(
            self.tracestate()
                .map(|value| ("tracestate".to_string(), value)),
        );
        headers
    }

    /// The test's span as a `traceparent` header's value, where the
    /// process records spans.
    pub fn traceparent(&self) -> Option<String> {
        self.context.map(|context| context.to_traceparent())
    }

    /// The `tracestate` that goes with [`traceparent`](Self::traceparent):
    /// Encore's mark of a request handed to a service.
    pub fn tracestate(&self) -> Option<String> {
        self.context
            .map(|context| context.trace_state().header())
            .filter(|state| !state.is_empty())
    }

    /// The test's span in the host wire form
    /// ([`SpanContextExt::to_bytes`]), for a binding that names a span's
    /// parent so: what a publish made for the test is under.
    pub fn context_bytes(&self) -> Option<[u8; crate::telemetry::context::CONTEXT_BYTES_LEN]> {
        self.context.map(|context| context.to_bytes())
    }

    /// Adds the field to a message's attributes, unless it has it already.
    pub fn stamp_attributes(&self, attributes: &mut HashMap<String, String>) {
        attributes
            .entry(Self::attribute_name())
            .or_insert_with(|| self.field.to_string());
    }
}

/// A message to hand a subscription's handler, from
/// [`TestScope::next_delivery`].
#[derive(Debug, Clone)]
pub struct Delivery {
    pub message: Published,
    /// Which delivery of the message this is: 1 the first time.
    pub attempt: u32,
}

/// A message a test published.
#[derive(Clone, Debug)]
pub struct Published {
    pub id: String,
    pub payload: Vec<u8>,
    pub attributes: HashMap<String, String>,
    pub ordering_key: Option<String>,
    pub publish_time: SystemTime,
}

impl TestScope {
    /// The scope's id: the instance id the test's resources are provisioned
    /// under, and what [`TestScopes::get`] finds it by. A system test's is
    /// what its calls and messages carry.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The test session the test runs against, when it is a system test.
    pub fn system(&self) -> Option<&Arc<SystemTest>> {
        self.run.as_ref().map(|run| &run.system)
    }

    /// Whether the test is a system test: its services run, what it
    /// publishes is sent, and it delivers nothing itself.
    pub fn is_system(&self) -> bool {
        self.run.is_some()
    }

    /// The context of a system test's own span, for a call made for the
    /// test to continue: marked as a request handed to a service is. `None`
    /// for any other test, and where the process records no spans.
    pub fn span_context(&self) -> Option<&SpanContext> {
        self.run
            .as_ref()
            .map(|run| &run.context)
            .filter(|context| context.is_valid())
    }

    /// What a system test's calls and messages carry of the test, for those
    /// its context does not already hold: the Request Context field
    /// `encore-test`, with the test's id in a field's wire form, and the
    /// test's span to continue. `None` for any other test.
    pub fn carry(&self) -> Option<Carried<'_>> {
        let run = self.run.as_ref()?;
        Some(Carried {
            field: &run.field,
            context: self.span_context(),
        })
    }

    /// The context a call or a publish the test makes in `cx` is made in:
    /// `cx`, with what [`carry`](Self::carry) gives added where `cx` has
    /// none — the field `encore-test`, and the test's span for one that
    /// holds no span. `cx` as it is for a test that is no system test.
    pub fn outgoing_context(&self, cx: &opentelemetry::Context) -> opentelemetry::Context {
        use opentelemetry::trace::TraceContextExt as _;
        let Some(carried) = self.carry() else {
            return cx.clone();
        };
        let mut out = cx.clone();
        let values = reqctx::Values::of(cx);
        if values.get(TEST_FIELD).is_none() {
            // Encore's own field, of a few bytes: not held to the limits an
            // app's fields are set within. A context the app has filled to
            // them carries the test all the same, or the call would be made
            // for no test, and done on data the test does not see.
            let mut fields: std::collections::BTreeMap<String, String> = values
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            fields.insert(TEST_FIELD.to_string(), carried.field.to_string());
            out = reqctx::Values::from_map(fields).in_context(&out);
        }
        if !cx.span().span_context().is_valid()
            && let Some(context) = carried.context
        {
            out = out.with_remote_span_context(context.clone());
        }
        out
    }

    /// Waits until nothing the test set in motion is still running or
    /// queued in the test session (see [`SystemTest::settled`]), for at most
    /// `timeout`. An error for a test that is no system test, which has
    /// nothing running to wait for.
    pub fn settled(&self, timeout: Option<std::time::Duration>) -> anyhow::Result<()> {
        match &self.run {
            Some(run) => run.system.settled(&self.id, timeout),
            None => anyhow::bail!(
                "only system tests can wait for the app to settle; unit tests run inside a \
                 single service and deliver published messages directly"
            ),
        }
    }

    /// What the test session recorded for the test so far: every span of
    /// what it caused, in the services it reached and between them, and the
    /// lines logged in them. With `settle`, once the session has settled
    /// (see [`settled`](Self::settled), with `timeout`), which is when all of
    /// it is there. An error for a test that is no system test, which
    /// records nothing.
    pub fn telemetry(
        &self,
        settle: bool,
        timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<crate::system_test::Telemetry> {
        let Some(run) = &self.run else {
            anyhow::bail!(
                "telemetry is only recorded for system tests, not single-service unit tests"
            );
        };
        if settle {
            run.system.settled(&self.id, timeout)?;
        }
        let recorded = run.system.recorded(&self.id)?;
        // The test's own span is exported when the test ends.
        let own = self
            .span_context()
            .map(|context| crate::system_test::telemetry::OwnSpan {
                name: self.name.as_deref().unwrap_or("test"),
                service: &run.service,
                trace_id: context.trace_id().to_string(),
                span_id: context.span_id().to_string(),
                start_unix_nanos: run.started_unix_nanos,
            });
        Ok(
            crate::system_test::Telemetry::decode(&self.id, &recorded.spans, &recorded.logs, own)?
                .with_strays(&recorded.strays)
                .with_recording(recorded.recording),
        )
    }

    /// The test's browser, which the test session runs for it (see
    /// [`SystemTest::browser`](crate::system_test::SystemTest::browser)):
    /// started at the first ask, the same one after that. An error for a
    /// test that is no system test, which has no app running to browse.
    pub fn browser(
        &self,
        options: &crate::system_test::BrowserOptions,
    ) -> anyhow::Result<crate::system_test::Browser> {
        let Some(run) = &self.run else {
            anyhow::bail!(
                "browsers are only available in system tests, not single-service unit tests"
            );
        };
        let headers = self
            .carry()
            .map(|carried| carried.headers())
            .unwrap_or_default();
        run.system.browser(&self.id, headers, options)
    }

    /// Says how the test ended, for the session to record when the scope
    /// ends. Nothing for a test that is no system test.
    pub fn set_outcome(&self, outcome: Outcome) {
        if let Some(run) = &self.run {
            *lock(&run.outcome) = outcome;
        }
    }

    /// The name the scope was begun with.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Makes the test's resources start from the fixture `fixture`, or from
    /// their initial state for `None`. The fixture must be built already
    /// (see [`TestScopes::acquire_fixture`]). A [`FixtureChoiceError`] once
    /// the test has used a resource, unless it is what they started from.
    pub fn use_fixture(&self, fixture: Option<&str>) -> anyhow::Result<()> {
        let choice = match fixture {
            Some(name) => Choice::Named(name.to_string()),
            None => Choice::None,
        };
        let mut state = lock(&self.fixture);
        if state.choice == choice {
            return Ok(());
        }
        if state.used {
            return Err(FixtureChoiceError(
                "the test has already used a resource, so what it starts from can no longer \
                 change: load the fixture before the test first uses one"
                    .to_string(),
            )
            .into());
        }
        // A system test's data is the session's to make, for whichever
        // process first uses it: the session is told what it starts from.
        if let (Some(run), Choice::Named(name)) = (&self.run, &choice) {
            run.system.use_fixture(&self.id, name).map_err(|err| {
                FixtureChoiceError(format!(
                    "the test's data cannot start from the fixture {name:?}: {err:#}"
                ))
            })?;
        }
        state.choice = choice;
        Ok(())
    }

    /// Makes the test's first use of a resource fail with a
    /// [`FixtureChoiceError`] saying `reason`, unless it has called
    /// [`Self::use_fixture`] first: for a test that would otherwise start
    /// from the wrong data, such as one in a module with a fixture of its own.
    /// Without it, a test that has not said starts from no fixture.
    pub fn require_use_fixture(&self, reason: impl Into<String>) {
        lock(&self.fixture).unsaid = Some(reason.into());
    }

    /// The fixture a resource provisioned now starts from — empty for none —
    /// settling it if this is the test's first use of one.
    fn first_use(&self) -> anyhow::Result<String> {
        let mut state = lock(&self.fixture);
        if state.choice == Choice::Unset {
            if let Some(reason) = &state.unsaid {
                return Err(FixtureChoiceError(reason.clone()).into());
            }
            state.choice = Choice::None;
        }
        state.used = true;
        Ok(match &state.choice {
            Choice::Named(name) => name.clone(),
            Choice::None | Choice::Unset => String::new(),
        })
    }

    /// The test's pool for the database `name`, on an instance of it
    /// provisioned for this test when first asked for. Blocks while the
    /// daemon provisions it.
    pub fn database(&self, name: &EncoreName) -> anyhow::Result<Arc<Pool>> {
        let mut databases = lock(&self.databases);
        if let Some(pool) = databases.get(name) {
            return Ok(pool.clone());
        }
        let fixture = self.first_use()?;
        let pool = self
            .resources
            .postgres()
            .try_database_instance_from(name, &self.id, &fixture)
            .and_then(|db| db.pool())?;
        let pool = Arc::new(pool);
        databases.insert(name.clone(), pool.clone());
        Ok(pool)
    }

    /// The database instance the proxy routes to, provisioned on first use.
    pub fn database_instance(
        &self,
        name: &EncoreName,
    ) -> anyhow::Result<Arc<dyn crate::postgres::Database>> {
        self.database(name)?;
        self.resources
            .postgres()
            .try_database_instance(name, &self.id)
    }

    /// The connection string of the test's instance of the database `name`,
    /// for `access`: through the runtime's local proxy, as for the app's own.
    pub fn connection_string(&self, name: &EncoreName, access: Access) -> anyhow::Result<String> {
        Ok(self.database_instance(name)?.proxy_conn_string(access))
    }

    /// The test's instance of the ClickHouse database `name`, provisioned
    /// (and migrated) for this test when first asked for. Blocks while the
    /// daemon provisions it.
    pub fn clickhouse(&self, name: &EncoreName) -> anyhow::Result<Arc<clickhouse::Database>> {
        let mut databases = lock(&self.clickhouse);
        if let Some(db) = databases.get(name) {
            return Ok(db.clone());
        }
        let fixture = self.first_use()?;
        let db = self
            .resources
            .clickhouse()
            .try_database_instance_from(name, &self.id, &fixture)?;
        databases.insert(name.clone(), db.clone());
        Ok(db)
    }

    /// The test's instance of the bucket `name`, provisioned for this test
    /// when first asked for.
    pub fn bucket(&self, name: &EncoreName) -> anyhow::Result<objects::Bucket> {
        let mut buckets = lock(&self.buckets);
        let fixture = if buckets.contains(name) {
            // Provisioned already: the runtime has it by its id.
            String::new()
        } else {
            self.first_use()?
        };
        let bucket =
            self.resources
                .objects()
                .try_bucket_instance_from(name.clone(), &self.id, &fixture)?;
        buckets.insert(name.clone());
        Ok(bucket)
    }

    /// The test's client for the Redis database `name`, on an instance
    /// provisioned for this test when first asked for: with keys and channels
    /// no other test sees. Called in a Tokio context, as the client is made
    /// in one.
    pub fn redis(&self, name: &EncoreName) -> anyhow::Result<Arc<cache::Client>> {
        let mut clients = lock(&self.redis);
        if let Some(client) = clients.get(name) {
            return Ok(client.clone());
        }
        let fixture = self.first_use()?;
        let client = self
            .resources
            .cache()
            .cluster_instance_from(name, &self.id, &fixture)
            .client()?;
        let client = Arc::new(client);
        clients.insert(name.clone(), client.clone());
        Ok(client)
    }

    /// Records a message the test published to the topic `topic`, returning
    /// its id. It is not sent: nothing handles what a test publishes, so
    /// the test reads it back with [`Self::published`] instead.
    pub fn record_published(
        &self,
        topic: &str,
        payload: Vec<u8>,
        attributes: HashMap<String, String>,
        ordering_key: Option<String>,
    ) -> String {
        let id = xid::new().to_string();
        lock(&self.published)
            .entry(topic.into())
            .or_default()
            .push(Published {
                id: id.clone(),
                payload,
                attributes,
                ordering_key,
                publish_time: SystemTime::now(),
            });
        id
    }

    /// What the test has published to the topic `topic`, in the order it was
    /// published.
    pub fn published(&self, topic: &str) -> Vec<Published> {
        lock(&self.published)
            .get(topic)
            .cloned()
            .unwrap_or_default()
    }

    /// The next message the test published to `topic` that `subscription`
    /// has not handled, in publish order, or `None` once it has handled them
    /// all. A message the subscription's filter does not match is passed
    /// over: it is never delivered to the subscription. Settle it with
    /// [`Self::settle_delivery`] before asking for the next.
    pub fn next_delivery(&self, topic: &str, subscription: &str) -> Option<Delivery> {
        let published = lock(&self.published);
        let messages = published.get(topic)?;
        let key: (EncoreName, EncoreName) = (topic.into(), subscription.into());
        let filter = self.filters.get(&key);
        let mut deliveries = lock(&self.deliveries);
        let cursor = deliveries.entry(key).or_default();
        let (at, message) = messages
            .iter()
            .enumerate()
            .skip(cursor.next)
            .find(|(_, msg)| {
                filter.is_none_or(|filter| {
                    filter.matches(|name| msg.attributes.get(name).map(String::as_str))
                })
            })?;
        if at != cursor.next {
            *cursor = Cursor {
                next: at,
                failed: 0,
            };
        }
        Some(Delivery {
            message: message.clone(),
            attempt: cursor.failed + 1,
        })
    }

    /// Settles the message [`Self::next_delivery`] last handed
    /// `subscription`: past it once handled, or handed over again next time,
    /// as its next attempt, if not.
    pub fn settle_delivery(&self, topic: &str, subscription: &str, handled: bool) {
        let mut deliveries = lock(&self.deliveries);
        let cursor = deliveries
            .entry((topic.into(), subscription.into()))
            .or_default();
        if handled {
            *cursor = Cursor {
                next: cursor.next + 1,
                failed: 0,
            };
        } else {
            cursor.failed += 1;
        }
    }

    /// Gives the secret `name` a value for this test, in place of the app's.
    /// A secret name has one scope across the app, so it is the name alone.
    pub fn set_secret(&self, name: &str, value: impl Into<Arc<[u8]>>) {
        lock(&self.secrets).insert(name.into(), value.into());
    }

    /// The value the test has given the secret `name`, if it has.
    pub fn secret(&self, name: &str) -> Option<Arc<[u8]>> {
        lock(&self.secrets).get(name).cloned()
    }

    /// Gives the config `name` a value for this test, in place of the app's,
    /// once it satisfies the config's schema, if the runtime has the config.
    /// Returns the value as the runtime would hold it — with placeholders for
    /// its secret fields — for the SDK to read as the config's type, or the
    /// reasons it does not satisfy the schema.
    pub fn set_config(
        &self,
        name: &str,
        value: serde_json::Value,
    ) -> Result<serde_json::Value, Vec<String>> {
        let value = match self.resources.configs().get(name) {
            Some(config) => config.prepare(value)?,
            // No schema to check it against.
            None => value,
        };
        lock(&self.configs).insert(name.to_string(), value.clone());
        Ok(value)
    }

    /// The value the test has given the config `name`, if it has.
    pub fn config(&self, name: &str) -> Option<serde_json::Value> {
        lock(&self.configs).get(name).cloned()
    }

    /// Lets go of the test's resources without releasing them: they are a
    /// fixture's now.
    fn forget(&self) {
        lock(&self.databases).clear();
        lock(&self.buckets).clear();
        lock(&self.redis).clear();
        lock(&self.clickhouse).clear();
    }
}

impl Drop for TestScope {
    fn drop(&mut self) {
        if let Some(live) = self.live.upgrade() {
            lock(&live).remove(&self.id);
        }
        if let Some(run) = &self.run {
            run.end(&self.id);
        }
        let databases = std::mem::take(self.databases.get_mut().unwrap_or_else(|e| e.into_inner()));
        // Close the pools first: the instances are dropped with them still open
        // otherwise.
        let names: Vec<EncoreName> = databases.keys().cloned().collect();
        drop(databases);
        for name in names {
            self.resources.postgres().release_instance(&name, &self.id);
        }
        let clickhouse =
            std::mem::take(self.clickhouse.get_mut().unwrap_or_else(|e| e.into_inner()));
        for name in clickhouse.into_keys() {
            self.resources
                .clickhouse()
                .release_instance(&name, &self.id);
        }
        let redis = std::mem::take(self.redis.get_mut().unwrap_or_else(|e| e.into_inner()));
        // The clients first, as with the database pools.
        let names: Vec<EncoreName> = redis.keys().cloned().collect();
        drop(redis);
        for name in names {
            self.resources.cache().release_instance(&name, &self.id);
        }
        let buckets = std::mem::take(self.buckets.get_mut().unwrap_or_else(|e| e.into_inner()));
        for name in buckets {
            self.resources.objects().release_instance(&name, &self.id);
        }
    }
}

impl std::fmt::Debug for TestScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestScope")
            .field("id", &self.id)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Locks a mutex, whether or not another thread panicked holding it: what a
/// scope holds stays consistent across a panic.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Runtime;
    use crate::encore::runtime::v1 as pb;
    use crate::resolver::{InstanceStrategy, ResourceKind};

    /// A resolver standing in for the daemon: Redis instances on a server
    /// nothing connects to (clients connect lazily), no databases or
    /// buckets, and fixtures that are built by whoever asks first.
    #[derive(Default)]
    struct FakeResolver {
        /// (kind, name, instance, fixture) of each create.
        created: Mutex<Vec<(ResourceKind, String, String, String)>>,
        /// (kind, name, instance) of each release.
        released: Mutex<Vec<(ResourceKind, String, String)>>,
        /// The fixtures built, with the instance and parent they were saved from.
        saved: Mutex<HashMap<String, (String, String)>>,
        failed: Mutex<Vec<(String, String)>>,
    }

    impl ResourceResolver for FakeResolver {
        fn create_instance(
            &self,
            kind: ResourceKind,
            encore_name: &str,
            subscription_name: Option<&str>,
            instance_id: &str,
        ) -> anyhow::Result<pb::RuntimeConfig> {
            self.create_instance_from(kind, encore_name, subscription_name, instance_id, "")
        }

        fn create_instance_from(
            &self,
            kind: ResourceKind,
            encore_name: &str,
            _subscription_name: Option<&str>,
            instance_id: &str,
            fixture: &str,
        ) -> anyhow::Result<pb::RuntimeConfig> {
            lock(&self.created).push((
                kind,
                encore_name.to_string(),
                instance_id.to_string(),
                fixture.to_string(),
            ));
            anyhow::ensure!(
                kind == ResourceKind::CacheCluster,
                "the fake daemon has no {kind:?}"
            );
            Ok(redis_delta(encore_name, instance_id))
        }

        fn release_instance(&self, kind: ResourceKind, encore_name: &str, instance_id: &str) {
            lock(&self.released).push((kind, encore_name.to_string(), instance_id.to_string()));
        }

        fn acquire_fixture(
            &self,
            name: &str,
            _instance_id: &str,
        ) -> anyhow::Result<FixtureAcquired> {
            Ok(if lock(&self.saved).contains_key(name) {
                FixtureAcquired::Ready
            } else {
                FixtureAcquired::Build
            })
        }

        fn save_fixture(&self, name: &str, instance_id: &str, parent: &str) -> anyhow::Result<()> {
            lock(&self.saved).insert(
                name.to_string(),
                (instance_id.to_string(), parent.to_string()),
            );
            Ok(())
        }

        fn fail_fixture(&self, name: &str, message: &str) {
            lock(&self.failed).push((name.to_string(), message.to_string()));
        }
    }

    fn redis_delta(encore_name: &str, instance_id: &str) -> pb::RuntimeConfig {
        let role_rid = "redis-role:test".to_string();
        pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    redis_clusters: vec![pb::RedisCluster {
                        rid: "redis-cluster:test".to_string(),
                        servers: vec![pb::RedisServer {
                            rid: "redis-server:test".to_string(),
                            host: "127.0.0.1:1".to_string(),
                            kind: pb::ServerKind::Primary as i32,
                            tls_config: None,
                        }],
                        databases: vec![pb::RedisDatabase {
                            rid: format!("redis-db:{encore_name}"),
                            encore_name: encore_name.to_string(),
                            database_idx: 0,
                            key_prefix: Some(format!("{instance_id}/{encore_name}/")),
                            conn_pools: vec![pb::RedisConnectionPool {
                                is_readonly: false,
                                role_rid: role_rid.clone(),
                                min_connections: 0,
                                max_connections: 0,
                            }],
                        }],
                        in_memory: false,
                    }],
                    ..Default::default()
                }),
                credentials: Some(pb::infrastructure::Credentials {
                    redis_roles: vec![pb::RedisRole {
                        rid: role_rid,
                        client_cert_rid: None,
                        auth: None,
                    }],
                    ..Default::default()
                }),
            }),
            ..Default::default()
        }
    }

    /// A test-mode runtime on `resolver`, hosting the service `users`, with a
    /// config `limits` of its own.
    fn runtime(resolver: Arc<FakeResolver>, strategy: InstanceStrategy) -> Runtime {
        let schema = json!({
            "type": "object",
            "properties": {"max": {"type": "integer"}},
            "required": ["max"],
        });
        let config = |service: &str, max: i64| pb::AppConfig {
            rid: format!("config:{service}.limits"),
            encore_name: "limits".to_string(),
            services: vec![service.to_string()],
            json_schema: schema.to_string(),
            value: json!({ "max": max }).to_string().into_bytes(),
        };
        let cfg = pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    app_configs: vec![config("users", 1)],
                    ..Default::default()
                }),
                ..Default::default()
            }),
            deployment: Some(pb::Deployment {
                hosted_services: vec![pb::HostedService {
                    name: "users".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        Runtime::new(cfg, true, Some(resolver), strategy).expect("runtime")
    }

    /// A system test's process: tests begun in it are of the session the
    /// returned fake plays.
    fn system_runtime() -> (Runtime, crate::test_mode::FakeSession) {
        let cfg = pb::RuntimeConfig {
            deployment: Some(pb::Deployment {
                hosted_services: vec![pb::HostedService {
                    name: "users".to_string(),
                    ..Default::default()
                }],
                reqctx_fields: vec![pb::ReqctxField {
                    name: TEST_FIELD.to_string(),
                    pubsub: true,
                    trace: true,
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let resolver: Arc<dyn ResourceResolver> = Arc::new(FakeResolver::default());
        let mut rt = Runtime::with_mode(
            cfg,
            crate::ProcessMode::SystemTest,
            Some(resolver),
            InstanceStrategy::UniquePerManager,
        )
        .expect("runtime");
        let (link, session) = crate::test_mode::FakeSession::link();
        let info = crate::daemon_pb::SystemTest {
            suite: "checkout".to_string(),
            session: "s-4f2a9c".to_string(),
            proxy_url: "http://127.0.0.1:4000".to_string(),
            gateway_urls: [("api".to_string(), "http://127.0.0.1:4001".to_string())].into(),
            default_gateway: "api".to_string(),
            frontend_urls: [("web".to_string(), "http://127.0.0.1:5173".to_string())].into(),
        };
        rt.test_scopes
            .as_mut()
            .expect("scopes")
            .set_system(Arc::new(SystemTest::new(info, link)));
        (rt, session)
    }

    #[test]
    fn a_system_test_has_an_id_its_calls_and_messages_carry() {
        use crate::daemon_pb::system_request::Req;
        let (rt, mut session) = system_runtime();
        let scopes = rt.test_scopes().unwrap();
        let test = scopes.begin(Some("places_an_order"));
        assert!(test.is_system());

        // An id of its own, not the process's count: 16 hex digits.
        let id = test.id().to_string();
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        assert_ne!(scopes.begin(None).id(), id);

        // The session is told, with the trace of the test's own span.
        let began = session.sent();
        let Some(Req::TestBegin(begin)) = began[0].req.clone() else {
            panic!("{began:?}");
        };
        assert_eq!(began[0].id, 0, "told, not asked");
        assert_eq!(
            (begin.test_id.as_str(), begin.name.as_str()),
            (id.as_str(), "places_an_order")
        );
        let context = test.span_context().expect("the test's span").clone();
        assert_eq!(begin.trace_id, context.trace_id().to_string());

        // What a call carries: the id as the field `encore-test`, in a
        // field's wire form, and the test's span, marked as a request's is.
        let carried = test.carry().unwrap();
        let json = reqctx::decode(carried.field).unwrap();
        assert_eq!(serde_json::from_slice::<String>(&json).unwrap(), id);
        let headers: HashMap<String, String> = carried.headers().into_iter().collect();
        assert_eq!(headers["x-encore-meta-ctx-encore-test"], carried.field);
        assert_eq!(headers["traceparent"], context.to_traceparent());
        assert_eq!(headers["tracestate"], "encore=rc");
        // And a message: the field, unless it has it.
        let mut attributes = HashMap::new();
        carried.stamp_attributes(&mut attributes);
        assert_eq!(attributes["encore_ctx_encore-test"], carried.field);
        let mut other = HashMap::from([("encore_ctx_encore-test".to_string(), "x".to_string())]);
        carried.stamp_attributes(&mut other);
        assert_eq!(other["encore_ctx_encore-test"], "x");

        // The span attribute of a request made for the test is the id as it
        // is, whatever a field's is.
        let values = reqctx::Values::default()
            .with(TEST_FIELD, carried.field.to_string(), Default::default())
            .unwrap();
        assert_eq!(
            rt.reqctx_fields().span_attributes(&values),
            [KeyValue::new("encore.test.id", id.clone())]
        );

        // The session is told how the test ended, when it does.
        test.set_outcome(Outcome::Failed);
        drop(test);
        let ended = session.sent();
        let Some(Req::TestEnd(end)) = ended.last().and_then(|r| r.req.clone()) else {
            panic!("{ended:?}");
        };
        assert_eq!(end.test_id, id);
        assert_eq!(end.outcome(), crate::daemon_pb::test_end::Outcome::Failed);
    }

    #[test]
    fn a_system_test_s_context_is_added_where_a_call_has_none() {
        use opentelemetry::trace::TraceContextExt as _;
        let (rt, _session) = system_runtime();
        let test = rt.test_scopes().unwrap().begin(Some("t"));
        let carried = test.carry().unwrap();

        // A context with nothing gets the field and the test's span.
        let out = test.outgoing_context(&opentelemetry::Context::new());
        assert_eq!(
            reqctx::Values::of(&out).get(TEST_FIELD),
            Some(carried.field)
        );
        assert_eq!(
            out.span().span_context().span_id(),
            test.span_context().unwrap().span_id()
        );

        // One that has its own keeps them: a call made while handling
        // another test's request is that test's.
        let theirs = reqctx::Values::default()
            .with(TEST_FIELD, "theirs".to_string(), Default::default())
            .unwrap();
        let cx = theirs.in_context(&opentelemetry::Context::new());
        let out = test.outgoing_context(&cx);
        assert_eq!(reqctx::Values::of(&out).get(TEST_FIELD), Some("theirs"));

        // One whose fields are as big as an app's may be carries the test
        // too: the field is Encore's, and not counted among them.
        let mut full = reqctx::Values::default();
        for name in ["a", "b"] {
            let half = "x".repeat(reqctx::MAX_SIZE / 2);
            full = full.with(name, half, Default::default()).unwrap();
        }
        assert_eq!(full.size(), reqctx::MAX_SIZE);
        let out = test.outgoing_context(&full.in_context(&opentelemetry::Context::new()));
        let sent = reqctx::Values::of(&out);
        assert_eq!(sent.get(TEST_FIELD), Some(carried.field));
        assert_eq!(sent.len(), 3);

        // A service's test carries nothing.
        let (unit, _) = test_runtime();
        let unit = unit.test_scopes().unwrap().begin(Some("t"));
        assert!(!unit.is_system() && unit.carry().is_none());
        assert!(unit.settled(None).is_err());
    }

    #[test]
    fn a_system_test_waits_for_its_session_to_settle() {
        use crate::daemon_pb::SettledResponse;
        use crate::daemon_pb::system_request::Req;
        use crate::daemon_pb::system_response::Resp;
        let (rt, mut session) = system_runtime();
        let test = rt.test_scopes().unwrap().begin(Some("t"));
        session.sent();

        let ask = |answer: SettledResponse, session: &mut crate::test_mode::FakeSession| {
            std::thread::scope(|threads| {
                let waiting =
                    threads.spawn(|| test.settled(Some(std::time::Duration::from_secs(5))));
                // The request, once the test has made it.
                let request = loop {
                    if let Some(request) = session.sent().pop() {
                        break request;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                };
                let Some(Req::Settled(settled)) = &request.req else {
                    panic!("{request:?}");
                };
                assert_eq!(settled.test_id, test.id());
                assert_eq!(settled.timeout_ms, 5000);
                session.answer(request.id, Resp::Settled(answer));
                waiting.join().unwrap()
            })
        };
        ask(
            SettledResponse {
                settled: true,
                pending: Vec::new(),
            },
            &mut session,
        )
        .expect("settled");
        let err = ask(
            SettledResponse {
                settled: false,
                pending: vec!["subscription charge of topic placed: 1 waiting".to_string()],
            },
            &mut session,
        )
        .unwrap_err();
        let not_settled = err
            .downcast_ref::<crate::system_test::NotSettled>()
            .expect("a NotSettled");
        assert_eq!(not_settled.pending.len(), 1);
        assert!(err.to_string().contains("1 waiting"), "{err}");

        // What the session is at, for a client of the test's own.
        let system = test.system().unwrap();
        assert_eq!(system.suite(), "checkout");
        assert_eq!(system.gateway_url(None), Some("http://127.0.0.1:4001"));
        assert_eq!(system.url("web"), Some("http://127.0.0.1:5173"));
        assert_eq!(system.url("nope"), None);
    }

    fn test_runtime() -> (Runtime, Arc<FakeResolver>) {
        let resolver = Arc::new(FakeResolver::default());
        (
            runtime(resolver.clone(), InstanceStrategy::UniquePerManager),
            resolver,
        )
    }

    #[test]
    fn scopes_exist_only_where_instances_are_isolated() {
        let (rt, _) = test_runtime();
        assert!(rt.test_scopes().is_some());

        // `encore exec`: the run's own infrastructure, shared.
        let exec = runtime(Arc::default(), InstanceStrategy::SharedDefault);
        assert!(exec.test_scopes().is_none());
    }

    #[test]
    fn a_scope_is_found_by_its_id_while_it_lives() {
        let (rt, _) = test_runtime();
        let scopes = rt.test_scopes().unwrap();
        let a = scopes.begin(Some("tests::a"));
        let b = scopes.begin(None);
        assert_ne!(a.id(), b.id());
        assert_eq!(a.name(), Some("tests::a"));
        assert!(Arc::ptr_eq(&scopes.get(a.id()).unwrap(), &a));

        let id = b.id().to_string();
        drop(b);
        assert!(scopes.get(&id).is_none());
        assert!(scopes.get("nonsense").is_none());
    }

    #[test]
    fn each_scope_has_instances_of_its_own_released_when_it_is_dropped() {
        let (rt, resolver) = test_runtime();
        // A Redis client is made in a Tokio context.
        let _entered = rt.tokio_handle().enter();
        let scopes = rt.test_scopes().unwrap();
        let (a, b) = (scopes.begin(None), scopes.begin(None));
        let name = EncoreName::from("sessions");

        let first = a.redis(&name).unwrap();
        // Provisioned once per scope, and the same client after.
        assert!(Arc::ptr_eq(&first, &a.redis(&name).unwrap()));
        b.redis(&name).unwrap();
        let created: Vec<_> = lock(&resolver.created)
            .iter()
            .map(|(kind, name, instance, _)| (*kind, name.clone(), instance.clone()))
            .collect();
        assert_eq!(
            created,
            [
                (
                    ResourceKind::CacheCluster,
                    "sessions".into(),
                    a.id().to_string()
                ),
                (
                    ResourceKind::CacheCluster,
                    "sessions".into(),
                    b.id().to_string()
                ),
            ]
        );

        // A failure to provision is an error, not a resource that does nothing.
        let Err(err) = a.database(&"users".into()) else {
            panic!("the fake daemon has no databases");
        };
        assert!(format!("{err:#}").contains("no SqlDatabase"), "{err:#}");
        assert!(err.downcast_ref::<FixtureChoiceError>().is_none());

        let id = a.id().to_string();
        drop(first);
        drop(a);
        assert_eq!(
            *lock(&resolver.released),
            [(ResourceKind::CacheCluster, "sessions".to_string(), id)]
        );
    }

    #[test]
    fn what_a_test_starts_from_is_settled_at_first_use() {
        let (rt, resolver) = test_runtime();
        // A Redis client is made in a Tokio context.
        let _entered = rt.tokio_handle().enter();
        let scopes = rt.test_scopes().unwrap();
        let name = EncoreName::from("sessions");

        let scope = scopes.begin(None);
        scope.use_fixture(Some("extra")).unwrap();
        scope.use_fixture(Some("seeded")).unwrap();
        scope.redis(&name).unwrap();
        assert_eq!(lock(&resolver.created)[0].3, "seeded");
        // Settled: the same choice again is fine, another is not.
        scope.use_fixture(Some("seeded")).unwrap();
        let err = scope.use_fixture(None).unwrap_err();
        assert!(err.downcast_ref::<FixtureChoiceError>().is_some());
        assert!(err.to_string().contains("already used a resource"), "{err}");

        // Nothing said is no fixture, which is settled too.
        let plain = scopes.begin(None);
        plain.redis(&name).unwrap();
        assert_eq!(lock(&resolver.created)[1].3, "");
        assert!(plain.use_fixture(Some("seeded")).is_err());
        plain.use_fixture(None).unwrap();

        // Unless the test has to say.
        let unsaid = scopes.begin(None);
        unsaid.require_use_fixture("say which fixture");
        let Err(err) = unsaid.redis(&name) else {
            panic!("the test has not said what it starts from");
        };
        assert!(err.downcast_ref::<FixtureChoiceError>().is_some());
        assert_eq!(err.to_string(), "say which fixture");
        // Failing to say settles nothing.
        unsaid.use_fixture(None).unwrap();
        unsaid.redis(&name).unwrap();
    }

    #[test]
    fn a_fixture_is_built_once_in_a_scope_of_its_own_and_saved_from_it() {
        let (rt, resolver) = test_runtime();
        // A Redis client is made in a Tokio context.
        let _entered = rt.tokio_handle().enter();
        let scopes = rt.test_scopes().unwrap();
        let name = EncoreName::from("sessions");

        let FixtureBuild::Build(built) =
            scopes.acquire_fixture("invoiced", Some("seeded")).unwrap()
        else {
            panic!("the first to ask builds it");
        };
        // The setup's resources start from the parent.
        built.redis(&name).unwrap();
        assert_eq!(lock(&resolver.created)[0].3, "seeded");
        let id = built.id().to_string();
        scopes.save_fixture("invoiced", &built).unwrap();
        assert_eq!(
            lock(&resolver.saved)["invoiced"],
            (id.clone(), "seeded".to_string())
        );
        // The fixture's now: not released with the scope.
        drop(built);
        assert!(lock(&resolver.released).is_empty());
        assert!(scopes.get(&id).is_none());

        assert!(matches!(
            scopes.acquire_fixture("invoiced", Some("seeded")).unwrap(),
            FixtureBuild::Ready
        ));

        scopes.fail_fixture("broken", "its setup failed");
        assert_eq!(
            *lock(&resolver.failed),
            [("broken".to_string(), "its setup failed".to_string())]
        );
    }

    #[test]
    fn a_test_reads_back_what_it_published() {
        let (rt, _) = test_runtime();
        let scopes = rt.test_scopes().unwrap();
        let (a, b) = (scopes.begin(None), scopes.begin(None));

        let first = a.record_published(
            "signups",
            b"ada".to_vec(),
            HashMap::from([("source".to_string(), "web".to_string())]),
            None,
        );
        let second = a.record_published(
            "signups",
            b"grace".to_vec(),
            HashMap::new(),
            Some("k".into()),
        );
        assert_ne!(first, second);

        let published = a.published("signups");
        assert_eq!(
            published.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            [first.as_str(), second.as_str()]
        );
        assert_eq!(published[0].payload, b"ada");
        assert_eq!(published[0].attributes["source"], "web");
        assert_eq!(published[1].ordering_key.as_deref(), Some("k"));
        // Another topic's, or another test's, are not.
        assert!(a.published("orders").is_empty());
        assert!(b.published("signups").is_empty());
    }

    /// Publishes `body` with `attrs` to `topic` for the test `scope`.
    fn publish(scope: &TestScope, topic: &str, body: &str, attrs: &[(&str, &str)]) {
        let attrs = attrs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        scope.record_published(topic, body.as_bytes().to_vec(), attrs, None);
    }

    /// The body of the next message `sub` is handed, and its attempt.
    fn next(scope: &TestScope, topic: &str, sub: &str) -> Option<(String, u32)> {
        let delivery = scope.next_delivery(topic, sub)?;
        Some((
            String::from_utf8(delivery.message.payload).unwrap(),
            delivery.attempt,
        ))
    }

    #[test]
    fn each_subscription_is_handed_each_message_once_in_order() {
        let (rt, _) = test_runtime();
        let scopes = rt.test_scopes().unwrap();
        let test = scopes.begin(None);
        publish(&test, "signups", "ada", &[]);
        publish(&test, "signups", "grace", &[]);

        assert_eq!(next(&test, "signups", "welcome"), Some(("ada".into(), 1)));
        // Not settled: handed over again.
        assert_eq!(next(&test, "signups", "welcome"), Some(("ada".into(), 1)));
        test.settle_delivery("signups", "welcome", true);
        assert_eq!(next(&test, "signups", "welcome"), Some(("grace".into(), 1)));
        test.settle_delivery("signups", "welcome", true);
        assert_eq!(next(&test, "signups", "welcome"), None);

        // Another subscription to the topic has a cursor of its own.
        assert_eq!(next(&test, "signups", "audit"), Some(("ada".into(), 1)));
        // What is published later is handed over next.
        publish(&test, "signups", "linus", &[]);
        assert_eq!(next(&test, "signups", "welcome"), Some(("linus".into(), 1)));
        // Delivering changes nothing of what was published.
        assert_eq!(test.published("signups").len(), 3);
        // Another test's messages are its own.
        assert_eq!(next(&scopes.begin(None), "signups", "welcome"), None);
    }

    #[test]
    fn a_message_not_handled_is_handed_over_again_as_its_next_attempt() {
        let (rt, _) = test_runtime();
        let test = rt.test_scopes().unwrap().begin(None);
        publish(&test, "signups", "ada", &[]);
        publish(&test, "signups", "grace", &[]);

        assert_eq!(next(&test, "signups", "welcome"), Some(("ada".into(), 1)));
        test.settle_delivery("signups", "welcome", false);
        assert_eq!(next(&test, "signups", "welcome"), Some(("ada".into(), 2)));
        test.settle_delivery("signups", "welcome", false);
        assert_eq!(next(&test, "signups", "welcome"), Some(("ada".into(), 3)));
        test.settle_delivery("signups", "welcome", true);
        // The next message starts over.
        assert_eq!(next(&test, "signups", "welcome"), Some(("grace".into(), 1)));
    }

    #[test]
    fn a_subscription_is_never_handed_what_its_filter_does_not_match() {
        let (mut rt, _) = test_runtime();
        use crate::encore::parser::meta::v2::pub_sub_filter as pb;
        // `attrs.region == "eu"`, and a tree missing its condition.
        let eu = PubSubFilter {
            source: r#"attrs.region == "eu""#.into(),
            expr: Some(pb::Expr {
                expr: Some(pb::expr::Expr::Test(pb::Test {
                    attribute: "region".into(),
                    negated: false,
                    condition: Some(pb::test::Condition::Values(pb::Values {
                        values: vec!["eu".into()],
                    })),
                })),
            }),
        };
        let broken = PubSubFilter {
            source: "attrs.region ==".into(),
            expr: None,
        };
        rt.test_scopes.as_mut().unwrap().set_filters([
            ("orders", "eu", Some(&eu)),
            ("orders", "broken", Some(&broken)),
            ("orders", "unsent", None),
        ]);
        let test = rt.test_scopes().unwrap().begin(None);
        publish(&test, "orders", "us-1", &[("region", "us")]);
        publish(&test, "orders", "eu-1", &[("region", "eu")]);
        publish(&test, "orders", "none", &[]);
        publish(&test, "orders", "eu-2", &[("region", "eu")]);

        assert_eq!(next(&test, "orders", "eu"), Some(("eu-1".into(), 1)));
        test.settle_delivery("orders", "eu", false);
        assert_eq!(next(&test, "orders", "eu"), Some(("eu-1".into(), 2)));
        test.settle_delivery("orders", "eu", true);
        assert_eq!(next(&test, "orders", "eu"), Some(("eu-2".into(), 1)));
        test.settle_delivery("orders", "eu", true);
        assert_eq!(next(&test, "orders", "eu"), None);

        // A subscription without a filter is handed them all, and so is one
        // whose filter the daemon did not send whole.
        assert_eq!(next(&test, "orders", "all"), Some(("us-1".into(), 1)));
        assert_eq!(next(&test, "orders", "broken"), Some(("us-1".into(), 1)));
        assert_eq!(next(&test, "orders", "unsent"), Some(("us-1".into(), 1)));
    }

    #[test]
    fn a_tests_secret_values_are_its_own() {
        let (rt, _) = test_runtime();
        let scopes = rt.test_scopes().unwrap();
        let (a, b) = (scopes.begin(None), scopes.begin(None));
        a.set_secret("api_key", b"test-key".as_slice());
        assert_eq!(a.secret("api_key").as_deref(), Some(b"test-key".as_slice()));
        assert!(b.secret("api_key").is_none());
        assert!(a.secret("other").is_none());
    }

    #[test]
    fn a_tests_config_values_are_checked_and_its_own() {
        let (rt, _) = test_runtime();
        let scopes = rt.test_scopes().unwrap();
        let (a, b) = (scopes.begin(None), scopes.begin(None));

        let value = a.set_config("limits", json!({"max": 5})).unwrap();
        assert_eq!(value, json!({"max": 5}));
        assert_eq!(a.config("limits"), Some(json!({"max": 5})));
        assert!(b.config("limits").is_none());

        // Checked against the schema: a value that fails is not kept.
        let errors = a.set_config("limits", json!({"max": "many"})).unwrap_err();
        assert!(!errors.is_empty());
        assert_eq!(a.config("limits"), Some(json!({"max": 5})));

        // A config the runtime has no schema for is taken as given.
        a.set_config("unknown", json!([1])).unwrap();
        assert_eq!(a.config("unknown"), Some(json!([1])));
    }

    #[test]
    fn scopes_are_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<TestScope>();
        check::<TestScopes>();
    }
}
