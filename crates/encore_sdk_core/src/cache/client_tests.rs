use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::cache::Command;
use crate::cache::client::Client;
use crate::cache::error::Error;
use crate::cache::miniredis::MiniredisServer;
use crate::telemetry;
use bb8_redis::redis::Value;
use opentelemetry::Context;

static TEST_MINIREDIS: OnceLock<MiniredisServer> = OnceLock::new();
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn new_test_pool() -> Client {
    let server = TEST_MINIREDIS.get_or_init(|| {
        // Spawn a dedicated thread with its own runtime for miniredis,
        // since we can't create a Runtime from within a #[tokio::test].
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Runtime::new().expect("failed to create runtime");
            let server = rt
                .block_on(MiniredisServer::start())
                .expect("failed to start miniredis for tests");
            tx.send(server).expect("failed to send server");
            // Park forever to keep the runtime (and its server task) alive.
            loop {
                std::thread::park();
            }
        });
        rx.recv().expect("failed to receive miniredis server")
    });
    let url = format!("redis://{}", server.addr());
    let client = bb8_redis::redis::Client::open(url).expect("failed to create redis client");
    // Use a unique key prefix per test to avoid interference between parallel tests.
    let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let prefix = format!("test{}:", id);
    Client::new(
        client,
        "test",
        Some(prefix),
        telemetry::Pipeline::noop(),
        true,
        0,
        10,
    )
    .expect("failed to create cache client")
}

/// Sets `key` to `value` through `client`.
async fn set(client: &Client, key: &str, value: &[u8]) {
    let set = Command::new("set", "SET", true).key(key).arg(value);
    client.execute(&set).await.expect("SET");
}

/// The value of `key` through `client`, if it has one.
async fn get(client: &Client, key: &str) -> Option<Vec<u8>> {
    let get = Command::new("get", "GET", false).key(key);
    match client.execute(&get).await.expect("GET") {
        Value::BulkString(bytes) => Some(bytes),
        Value::Nil => None,
        other => panic!("GET replied {other:?}"),
    }
}

/// A transaction with nothing to run still forgets what was watched, so a
/// change to a key it watched does not abort the next one.
#[tokio::test]
async fn test_empty_watched_transaction_stops_watching() {
    let p = new_test_pool();
    let mut conn = p.acquire().await.unwrap();
    conn.watch(&[b"watched".to_vec()]).await.unwrap();
    assert_eq!(conn.execute_all(&[], true).await.unwrap(), Some(vec![]));

    set(&p, "watched", b"changed").await;
    let set = Command::new("set", "SET", true).key("other").arg("v");
    let replies = conn.execute_all(&[set], true).await.unwrap();
    assert!(replies.is_some(), "the transaction must not be aborted");
    assert_eq!(get(&p, "other").await, Some(b"v".to_vec()));
}

mod spans {
    use std::sync::Arc;

    use encore_telemetry::otlp::trace::v1::{Span, status::StatusCode};
    use opentelemetry::trace::{FutureExt as _, SpanKind, TraceContextExt as _, Tracer as _};

    use super::*;
    use crate::telemetry::encode::kind_to_otlp;
    use crate::telemetry::semconv::attr;
    use crate::telemetry::testing::{find_span, parent_id, str_attr, trace_id};
    use crate::telemetry::{CollectingExporter, SpanContext, TraceId};

    /// A client whose backend is never contacted, recording keys or not.
    fn traced_client_capturing(capture_keys: bool) -> (Client, Arc<CollectingExporter>) {
        let (p, exp) = telemetry::Pipeline::for_test();
        let redis = bb8_redis::redis::Client::open("redis://127.0.0.1:1").unwrap();
        let client = Client::new(redis, "sessions", None, p, capture_keys, 0, 1).unwrap();
        (client, exp)
    }

    fn traced_client() -> (Client, Arc<CollectingExporter>) {
        traced_client_capturing(true)
    }

    /// Runs `f` as `client` traces what it runs.
    async fn traced<Fut>(
        client: &Client,
        operation: &'static str,
        keys: &[&str],
        f: impl FnOnce() -> Fut,
    ) -> crate::cache::OpResult<()>
    where
        Fut: std::future::Future<Output = crate::cache::Result<()>>,
    {
        crate::cache::client::traced(
            &client.tracer,
            client.capture_keys,
            &client.database,
            operation,
            keys,
            f,
        )
        .await
    }

    /// The span's `encore.cache.key`: every key, in order.
    fn keys_attr(span: &Span) -> Option<Vec<String>> {
        use encore_telemetry::otlp::common::v1::any_value::Value;
        let value = span
            .attributes
            .iter()
            .find(|kv| kv.key == attr::ENCORE_CACHE_KEY)?
            .value
            .as_ref()?
            .value
            .as_ref()?;
        match value {
            Value::ArrayValue(array) => Some(
                array
                    .values
                    .iter()
                    .filter_map(|v| match v.value.as_ref()? {
                        Value::StringValue(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        }
    }

    async fn run(result: crate::cache::Result<()>) -> Span {
        let (client, exp) = traced_client();
        let req = client
            .tracer
            .start_with_context("req", &Context::new())
            .into_start()
            .ctx;
        let parent = Context::new().with_remote_span_context(req.clone());
        let _ = traced(&client, "get", &["k"], || async { result })
            .with_context(parent)
            .await;
        let spans = exp.spans();
        let span = find_span(&spans, "get sessions").clone();
        assert_eq!(parent_id(&span), Some(req.span_id()));
        assert_eq!(span.kind, kind_to_otlp(Some(&SpanKind::Client)));
        assert_eq!(str_attr(&span, attr::ENCORE_CACHE_OPERATION), Some("get"));
        assert_eq!(str_attr(&span, attr::ENCORE_CACHE_PROVIDER), Some("redis"));
        assert_eq!(keys_attr(&span), Some(vec!["k".to_string()]));
        span
    }

    fn status(s: &Span) -> i32 {
        s.status.as_ref().map_or(0, |s| s.code)
    }

    #[tokio::test]
    async fn result_mapping() {
        let s = run(Ok(())).await;
        assert_eq!(str_attr(&s, attr::ENCORE_CACHE_RESULT), Some("ok"));
        assert_eq!(status(&s), StatusCode::Unset as i32);

        let s = run(Err(Error::PoolTimeout)).await;
        assert_eq!(str_attr(&s, attr::ENCORE_CACHE_RESULT), Some("error"));
        assert_eq!(status(&s), StatusCode::Error as i32);
    }

    /// Every key of a call on several is recorded, in order.
    #[tokio::test]
    async fn every_key_is_recorded() {
        let (client, exp) = traced_client();
        let _ = traced(&client, "multi get", &["a", "b", "c"], || async { Ok(()) }).await;
        let spans = exp.spans();
        let s = find_span(&spans, "multi get sessions");
        assert_eq!(
            keys_attr(s),
            Some(vec!["a".to_string(), "b".to_string(), "c".to_string()])
        );
    }

    /// Keys often hold user data: without the runtime config's say-so, a span
    /// records what was done and how it went, but on what key.
    #[tokio::test]
    async fn keys_are_left_out_unless_captured() {
        let (client, exp) = traced_client_capturing(false);
        let _ = traced(&client, "get", &["user:ada@example.com"], || async {
            Ok(())
        })
        .await;
        let spans = exp.spans();
        let s = find_span(&spans, "get sessions");
        assert_eq!(str_attr(s, attr::ENCORE_CACHE_OPERATION), Some("get"));
        assert!(
            s.attributes
                .iter()
                .all(|kv| kv.key != attr::ENCORE_CACHE_KEY),
            "{:?}",
            s.attributes
        );
    }

    /// A span is named after the operation and the database it ran on, and
    /// records the database's declared name.
    #[tokio::test]
    async fn spans_are_named_after_the_database() {
        let (client, exp) = traced_client();
        let _ = traced(&client, "get", &["k"], || async { Ok(()) }).await;
        let spans = exp.spans();
        let s = find_span(&spans, "get sessions");
        assert_eq!(str_attr(s, attr::ENCORE_CACHE_DATABASE), Some("sessions"));
        assert_eq!(str_attr(s, attr::ENCORE_CACHE_OPERATION), Some("get"));
    }

    #[tokio::test]
    async fn no_current_context_starts_a_new_trace() {
        let (client, exp) = traced_client();
        let _ = traced(&client, "get", &["k"], || async { Ok(()) }).await;
        let spans = exp.spans();
        assert_eq!(spans.len(), 1);
        assert!(spans[0].parent_span_id.is_empty());
        assert_ne!(trace_id(&spans[0]), TraceId::INVALID);
    }

    #[tokio::test]
    async fn invalid_parent_starts_a_new_trace() {
        let (client, exp) = traced_client();
        let parent = Context::new().with_remote_span_context(SpanContext::empty_context());
        let _ = traced(&client, "get", &["k"], || async { Ok(()) })
            .with_context(parent)
            .await;
        let spans = exp.spans();
        assert_eq!(spans.len(), 1);
        assert!(spans[0].parent_span_id.is_empty());
        assert_ne!(trace_id(&spans[0]), TraceId::INVALID);
    }
}

mod of_tests {
    use super::*;
    use crate::cache::client::TestKeys;
    use crate::encore::runtime::v1 as pb;
    use crate::resolver::{ResourceKind, ResourceResolver};
    use opentelemetry::trace::FutureExt as _;
    use std::sync::Arc;

    /// The session of a service of a test session: each test's keys are
    /// under `base` and the test's id.
    struct Session {
        base: String,
        asked: std::sync::Mutex<Vec<String>>,
    }

    impl ResourceResolver for Session {
        fn create_instance(
            &self,
            kind: ResourceKind,
            encore_name: &str,
            _subscription_name: Option<&str>,
            instance_id: &str,
        ) -> anyhow::Result<pb::RuntimeConfig> {
            assert_eq!((kind, encore_name), (ResourceKind::CacheCluster, "test"));
            anyhow::ensure!(instance_id != "ended", "the test has ended");
            self.asked.lock().unwrap().push(instance_id.to_string());
            Ok(pb::RuntimeConfig {
                infra: Some(pb::Infrastructure {
                    resources: Some(pb::infrastructure::Resources {
                        redis_clusters: vec![pb::RedisCluster {
                            databases: vec![pb::RedisDatabase {
                                encore_name: encore_name.to_string(),
                                key_prefix: Some(format!("{}{instance_id}/", self.base)),
                                ..Default::default()
                            }],
                            ..Default::default()
                        }],
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            })
        }

        fn release_instance(&self, _kind: ResourceKind, _name: &str, _instance_id: &str) {}
    }

    /// A context of work done for the test `id`.
    fn for_test(id: &str) -> Context {
        let field = crate::reqctx::encode(format!("{id:?}").as_bytes());
        crate::reqctx::Values::from_map(std::collections::BTreeMap::from([(
            crate::telemetry::propagation::TEST_FIELD.to_string(),
            field,
        )]))
        .in_context(&Context::new())
    }

    /// In a service of a test session, what is done for a test is stored
    /// under the test's own keys, and what is done for none under the
    /// session's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn in_a_test_session_a_tests_keys_are_its_own() {
        let shared = new_test_pool();
        let session = Arc::new(Session {
            base: shared.key_prefix().unwrap().to_string(),
            asked: Default::default(),
        });
        let client = shared.clone().with_test_keys(Some(Arc::new(TestKeys::new(
            session.clone(),
            "test".into(),
        ))));

        set(&client, "k", b"the session's").await;
        let (t1, t2) = (for_test("t1"), for_test("t2"));
        // A test starts without what the session has, and without another's.
        assert_eq!(get(&client, "k").with_context(t1.clone()).await, None);
        set(&client, "k", b"one's").with_context(t1.clone()).await;
        assert_eq!(get(&client, "k").with_context(t2.clone()).await, None);
        assert_eq!(
            get(&client, "k").with_context(t1).await.as_deref(),
            Some(&b"one's"[..])
        );
        assert_eq!(
            get(&client, "k").await.as_deref(),
            Some(&b"the session's"[..])
        );
        // Where the session says, which it is asked once for each test.
        assert_eq!(get(&shared, "t1/k").await.as_deref(), Some(&b"one's"[..]));
        assert_eq!(*session.asked.lock().unwrap(), ["t1", "t2"]);

        // A test whose keys cannot be had never reads or writes the session's.
        let lost = for_test("ended");
        set(&client, "k", b"lost").with_context(lost).await;
        assert_eq!(
            get(&client, "k").await.as_deref(),
            Some(&b"the session's"[..])
        );
    }
}
