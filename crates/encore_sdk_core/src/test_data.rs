//! A test's own data, in a service of a test session.
//!
//! A system test's services are shared by every test of the session, and
//! their data is not: each test has instances of the app's databases, Redis
//! databases and buckets of its own, as a service's test has, which every
//! process that does work for the test uses. The test's process asks for
//! them through its test scope. A service finds out which test its work is
//! for where the work is done: every call and message of a test carries the
//! test's id, as the Request Context field [`TEST_FIELD`], so the context an
//! operation on a resource is begun in says whose data it is for
//! ([`current_test`]). The resource then does the operation on the test's
//! instance of itself, which it asks the session for on first use, through
//! the [`ResourceResolver`] here.
//!
//! What a service does in a context of no test — at startup, in a Worker's
//! loop, for a request that lost its context — is done on the session's own
//! data, which the service was started with.
//!
//! A process is such a service when the session says so, in
//! [`SESSION_ENV`]: a deployed process is never told, and an edge strips the
//! field from what it lets in.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use opentelemetry::Context;
use opentelemetry::trace::TraceContextExt;

use crate::encore::runtime::v1 as runtimepb;
use crate::reqctx;
use crate::resolver::{ResourceKind, ResourceResolver};
use crate::telemetry::propagation::TEST_FIELD;
use crate::telemetry::{SpanContext, SpanContextExt};

/// Finds the context of the test a thread's work is part of.
static TEST_CONTEXT: std::sync::OnceLock<fn(&Context) -> Context> = std::sync::OnceLock::new();

/// Says how the context of what is done now is made the test's: `of_test`
/// gives the context it is handed with the current test added where it has
/// none (`TestScope::outgoing_context`).
/// For an SDK that calls the core in the caller's own context and knows
/// which test a thread belongs to, in a system test's process: the spans
/// the core records for what a test's own code does — a query, an object
/// read — are then the test's, children of its span and carrying its id,
/// as its calls are. The first one set stays.
pub fn set_test_context(of_test: fn(&Context) -> Context) {
    let _ = TEST_CONTEXT.set(of_test);
}

/// The context an infra operation begun now records its spans in: the
/// current one, made the current test's where that is known
/// ([`set_test_context`]).
pub(crate) fn current_context() -> Context {
    let cx = Context::current();
    match TEST_CONTEXT.get() {
        Some(of_test) => of_test(&cx),
        None => cx,
    }
}

/// The context a host's infra operation records its spans in: `span`, the
/// host's active span context in its 25-byte wire form, as their parent, and
/// `test`, the wire form of the [`TEST_FIELD`] of the host's context, empty
/// where it holds none.
///
/// A host keeps its Request Context to itself, and the core starts an
/// operation's spans in a context of nothing but their parent. So under test
/// the host hands over this one field with the parent, and the spans the
/// core records for the operation carry the test's id (`encore.test.id`) as
/// the host's own do. How the two reach the core is each binding's own
/// framing. A `span` that is no valid context is no parent. A `test` that
/// is no field's wire form means the bytes are not what this reads, and
/// nothing is made of them: an empty context.
pub fn host_context(span: &[u8], test: &[u8]) -> Context {
    // A field's wire form is base64url, without padding.
    let wire = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    let Some(test) = std::str::from_utf8(test)
        .ok()
        .filter(|_| test.iter().all(wire))
    else {
        return Context::new();
    };
    let cx = SpanContext::from_bytes(span)
        .map(|ctx| Context::new().with_remote_span_context(ctx))
        .unwrap_or_default();
    if test.is_empty() {
        return cx;
    }
    let fields = BTreeMap::from([(TEST_FIELD.to_string(), test.to_string())]);
    reqctx::Values::from_map(fields).in_context(&cx)
}

/// The environment variable a test session starts its services with, set
/// to `1`. The session is the one of the app the service runs in: of the
/// app its working directory is in.
pub const SESSION_ENV: &str = "ENCORE_TEST_SESSION";

/// The id of the test the work done in the current context is for: what its
/// Request Context field [`TEST_FIELD`] holds. `None` in a context of no
/// test, and for a value that is no id.
pub(crate) fn current_test() -> Option<String> {
    let cx = current_context();
    let values = reqctx::Values::of(&cx);
    let field = values.get(TEST_FIELD)?;
    let id: String = serde_json::from_slice(&reqctx::decode(field).ok()?).ok()?;
    valid_id(&id).then_some(id)
}

/// Whether `id` can be a test's: it names databases and prefixes keys.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Where a service of a test session asks for the instances of a test's
/// data: the session, over a stream the service opens when a test's work
/// first reaches it. A service no test reaches opens none.
pub(crate) struct SessionData {
    /// Where the service runs: a directory of the app.
    dir: String,
    service: String,
    session: OnceLock<Result<Session, String>>,
}

/// The stream, and the resolver that asks over it.
struct Session {
    resolver: Arc<dyn ResourceResolver>,
    /// Ends the stream when dropped.
    #[cfg(feature = "test-orchestration")]
    _stream: crate::test_mode::OrchestrationSession,
}

impl SessionData {
    /// The session the process is a service of, if it is one: the service
    /// `service`, told so in its environment.
    pub(crate) fn from_env(service: Option<&str>) -> Option<Arc<dyn ResourceResolver>> {
        std::env::var(SESSION_ENV)
            .ok()
            .filter(|v| !v.is_empty() && v != "0")?;
        let dir = std::env::current_dir().ok()?;
        Some(Arc::new(SessionData {
            dir: dir.to_string_lossy().into_owned(),
            service: service?.to_string(),
            session: OnceLock::new(),
        }))
    }

    fn resolver(&self) -> anyhow::Result<&Arc<dyn ResourceResolver>> {
        let session = self.session.get_or_init(|| {
            #[cfg(feature = "test-orchestration")]
            {
                // On a thread of its own: opening the stream builds a Tokio
                // runtime, which a thread inside one must not do.
                let (dir, service) = (self.dir.clone(), self.service.clone());
                let opened = std::thread::scope(|scope| {
                    scope
                        .spawn(move || crate::test_mode::service_bootstrap(dir, service))
                        .join()
                });
                match opened {
                    Ok(Ok(stream)) => Ok(Session {
                        resolver: stream.resolver(),
                        _stream: stream,
                    }),
                    Ok(Err(err)) => Err(format!("{err:#}")),
                    Err(_) => Err("opening the stream panicked".to_string()),
                }
            }
            #[cfg(not(feature = "test-orchestration"))]
            {
                let _ = (&self.dir, &self.service);
                Err("this runtime is built without test orchestration".to_string())
            }
        });
        match session {
            Ok(session) => Ok(&session.resolver),
            Err(err) => Err(anyhow::anyhow!(
                "could not reach the test session for a test's data: {err}"
            )),
        }
    }
}

impl ResourceResolver for SessionData {
    fn create_instance(
        &self,
        kind: ResourceKind,
        encore_name: &str,
        subscription_name: Option<&str>,
        instance_id: &str,
    ) -> anyhow::Result<runtimepb::RuntimeConfig> {
        self.resolver()?
            .create_instance(kind, encore_name, subscription_name, instance_id)
    }

    /// A test's data is the session's to drop, when the test ends.
    fn release_instance(&self, _kind: ResourceKind, _encore_name: &str, _instance_id: &str) {}
}

/// How long a service keeps what it holds for a test — a connection pool, a
/// key prefix — after last using it. A test's data is dropped when the test
/// ends, which a service is not told: it lets go of what it stopped using.
pub(crate) const IDLE: std::time::Duration = std::time::Duration::from_secs(60);

/// What a resource holds for each test it did work for, by the test's id:
/// made on first use, dropped once unused for [`IDLE`].
pub(crate) struct PerTest<T> {
    held: std::sync::Mutex<std::collections::HashMap<String, (T, std::time::Instant)>>,
    /// The tests something is being made for, each with what whoever else
    /// wants it waits on.
    making: std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<()>>>>,
}

impl<T> Default for PerTest<T> {
    fn default() -> Self {
        Self {
            held: Default::default(),
            making: Default::default(),
        }
    }
}

impl<T: Clone> PerTest<T> {
    /// What is held for `test`, if anything is.
    pub(crate) fn get(&self, test: &str) -> Option<T> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let (value, used) = held.get_mut(test)?;
        *used = std::time::Instant::now();
        Some(value.clone())
    }

    /// What is held for `test`, made with `make` if nothing is: by one
    /// caller at a time, the others waiting for what it makes. Several
    /// requests of a test reach a service at once, and the session is asked
    /// for a test's instance of a resource once. It blocks while it is made.
    pub(crate) fn get_or_make<E>(
        &self,
        test: &str,
        make: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        if let Some(value) = self.get(test) {
            return Ok(value);
        }
        let gate = self
            .making
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(test.to_string())
            .or_default()
            .clone();
        let _making = gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(value) = self.get(test) {
            return Ok(value);
        }
        let made = make();
        self.making
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(test);
        made.map(|value| self.insert(test, value))
    }

    /// Holds `value` for `test`, unless something is held already, which is
    /// kept. Returns what is held.
    fn insert(&self, test: &str, value: T) -> T {
        let now = std::time::Instant::now();
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        held.retain(|_, (_, used)| now.duration_since(*used) < IDLE);
        held.entry(test.to_string())
            .or_insert((value, now))
            .0
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::FutureExt as _;
    fn in_test(id: &str) -> Context {
        let field = reqctx::encode(format!("{id:?}").as_bytes());
        reqctx::Values::from_map(BTreeMap::from([(TEST_FIELD.to_string(), field)]))
            .in_context(&Context::new())
    }

    #[tokio::test]
    async fn the_current_test_is_the_one_the_context_s_field_names() {
        assert_eq!(current_test(), None);
        let found = async { current_test() }
            .with_context(in_test("4f2a91c03b7d5e68"))
            .await;
        assert_eq!(found.as_deref(), Some("4f2a91c03b7d5e68"));
        // What could not name a database is no test's id.
        for id in ["", "a/b", "a b", &"a".repeat(65)] {
            assert_eq!(
                async { current_test() }.with_context(in_test(id)).await,
                None
            );
        }
    }

    #[test]
    fn what_is_held_for_a_test_is_kept_while_it_is_used() {
        let held = PerTest::<u32>::default();
        assert_eq!(held.get("a"), None);
        assert_eq!(held.get_or_make("a", || Ok::<_, ()>(1)), Ok(1));
        // Made once: what is held is what the next one gets.
        assert_eq!(held.get_or_make("a", || Ok::<_, ()>(2)), Ok(1));
        assert_eq!(held.get("a"), Some(1));
        assert_eq!(held.get_or_make("b", || Ok::<_, ()>(3)), Ok(3));
        assert_eq!(held.get("a"), Some(1));
        // What could not be made is asked for again.
        assert_eq!(held.get_or_make("c", || Err::<u32, _>("no")), Err("no"));
        assert_eq!(held.get_or_make("c", || Ok::<_, &str>(4)), Ok(4));
    }

    #[test]
    fn what_several_want_at_once_is_made_once() {
        let held = Arc::new(PerTest::<u32>::default());
        let made = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (held, made) = (held.clone(), made.clone());
                std::thread::spawn(move || {
                    held.get_or_make("a", || {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        Ok::<_, ()>(made.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
                    })
                })
            })
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap(), Ok(0));
        }
        assert_eq!(made.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    use crate::telemetry::context::CONTEXT_BYTES_LEN;
    use opentelemetry::trace::SpanId;

    fn span_bytes() -> [u8; CONTEXT_BYTES_LEN] {
        let mut bytes = [1u8; CONTEXT_BYTES_LEN];
        bytes[16..24].copy_from_slice(&[2; 8]);
        bytes
    }

    fn test_of(cx: &Context) -> Option<String> {
        reqctx::Values::of(cx).get(TEST_FIELD).map(str::to_string)
    }

    #[test]
    fn host_context_holds_the_parent_and_the_test() {
        let cx = host_context(&span_bytes(), b"");
        assert_eq!(test_of(&cx), None);
        assert_eq!(
            cx.span().span_context().span_id(),
            SpanId::from_bytes([2; 8])
        );

        let cx = host_context(&span_bytes(), b"InQxIg");
        assert_eq!(test_of(&cx).as_deref(), Some("InQxIg"));
        assert_eq!(
            cx.span().span_context().span_id(),
            SpanId::from_bytes([2; 8])
        );
    }

    #[test]
    fn host_context_takes_each_without_the_other() {
        // An operation with no span is done for the test all the same.
        let cx = host_context(&[0; CONTEXT_BYTES_LEN], b"InQxIg");
        assert_eq!(test_of(&cx).as_deref(), Some("InQxIg"));
        assert!(!cx.span().span_context().is_valid());

        // What is no wire form is not read at all.
        let cx = host_context(&span_bytes(), b"not base64url!");
        assert_eq!(test_of(&cx), None);
        assert!(!cx.span().span_context().is_valid());

        let cx = host_context(&span_bytes()[..24], b"");
        assert!(!cx.span().span_context().is_valid());
    }
}
