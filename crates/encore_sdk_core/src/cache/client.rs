use std::future::Future;
use std::sync::Arc;

use super::lifecycle::RedisConnectionManager;
use crate::resource_lifecycle::{Lifecycle, Resource};
use bb8::{ErrorSink, Pool as Bb8Pool, RunError};
use bb8_redis::redis;
use opentelemetry::trace::{Span as _, SpanKind, Status, Tracer as _};
use opentelemetry::{Array, KeyValue, StringValue, Value};

use crate::cache::error::{Error, OpError, OpResult, Result};
use crate::telemetry::semconv::{attr, value::encore_cache_provider, value::encore_cache_result};
use crate::telemetry::{self, Tracer};

#[derive(Debug, Clone)]
struct RedisErrorSink {
    lifecycle: Lifecycle,
    database: String,
}

impl ErrorSink<redis::RedisError> for RedisErrorSink {
    fn sink(&self, err: redis::RedisError) {
        if self.lifecycle.is_closed() {
            return;
        }
        tracing::error!(
            "Redis database {}: connection pool error: {:?}",
            self.database,
            err
        );
    }

    fn boxed_clone(&self) -> Box<dyn ErrorSink<redis::RedisError>> {
        Box::new(self.clone())
    }
}

pub(super) struct RedisBackend {
    pool: Resource<Bb8Pool<RedisConnectionManager>>,
    pub(super) lifecycle: Lifecycle,
}

impl RedisBackend {
    fn new(
        client: redis::Client,
        database: String,
        min_conns: u32,
        max_conns: u32,
        lifecycle: Lifecycle,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(!lifecycle.is_closed(), "cache manager is shut down");
        let mgr = RedisConnectionManager::new(client, lifecycle.clone());

        let mut pool = Bb8Pool::builder()
            .error_sink(Box::new(RedisErrorSink {
                database,
                lifecycle: lifecycle.clone(),
            }))
            .max_size(if max_conns > 0 {
                max_conns
            } else {
                (std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(4)
                    * 10) as u32
            })
            .connection_timeout(std::time::Duration::from_secs(10));

        if min_conns > 0 {
            pool = pool.min_idle(Some(min_conns));
        }

        let pool = pool.build_unchecked(mgr);
        Ok(Self {
            pool: lifecycle.resource(pool),
            lifecycle,
        })
    }

    pub(super) async fn conn(
        &self,
    ) -> Result<bb8::PooledConnection<'static, RedisConnectionManager>> {
        self.conn_owned().await
    }

    pub(super) async fn conn_owned(
        &self,
    ) -> Result<bb8::PooledConnection<'static, RedisConnectionManager>> {
        let pool = self
            .pool
            .get()
            .ok_or_else(|| Error::Redis(super::lifecycle::closed()))?;
        let token = self.lifecycle.token();
        tokio::select! {
            biased;
            _ = token.cancelled() => Err(Error::Redis(super::lifecycle::closed())),
            result = pool.get_owned() => result.map_err(|e| match e {
                RunError::User(err) => Error::Redis(err),
                RunError::TimedOut => Error::PoolTimeout,
            }),
        }
    }
}

/// What a handle to a database may do, which decides the connections its
/// commands run on: see [`Client::with_access`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Read and write, on the primary: a write handle.
    ReadWrite,
    /// Read only, from a read replica if the database has a read-only pool
    /// on one.
    Read,
    /// Read only, from the primary.
    ReadPrimary,
}

impl Access {
    /// Whether what has this access connects through the database's
    /// read-only pool, when its runtime config has one: `on_primary` is
    /// whether that pool connects to the primary.
    fn uses_read_only_pool(self, on_primary: bool) -> bool {
        match self {
            Access::ReadWrite => false,
            Access::Read => true,
            Access::ReadPrimary => on_primary,
        }
    }
}

/// A database's read-only pool, as its runtime config describes it: a
/// connection pool marked `is_readonly`, which connects as its own role to
/// the cluster's first read replica, or else its first hot standby, or to its
/// primary without either.
#[derive(Clone)]
pub(crate) struct ReadOnlyPoolConfig {
    pub(crate) client: redis::Client,
    pub(crate) min_conns: u32,
    pub(crate) max_conns: u32,
    /// Whether it connects to the primary, the cluster having no read replica
    /// or hot standby: then handles that read from the primary use it too.
    pub(crate) on_primary: bool,
}

/// A database's read-only pool, built the first time a handle reads through
/// it.
struct ReadOnlyPool {
    config: ReadOnlyPoolConfig,
    database: String,
    lifecycle: Lifecycle,
    backend: std::sync::Mutex<Option<Arc<RedisBackend>>>,
}

impl ReadOnlyPool {
    fn backend(&self) -> anyhow::Result<Arc<RedisBackend>> {
        let mut backend = self.backend.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(backend) = &*backend {
            return Ok(backend.clone());
        }
        let built = Arc::new(RedisBackend::new(
            self.config.client.clone(),
            self.database.clone(),
            self.config.min_conns,
            self.config.max_conns,
            self.lifecycle.clone(),
        )?);
        *backend = Some(built.clone());
        Ok(built)
    }
}

/// A cache client for a Redis-compatible cluster.
/// Handles key prefixing, tracing, and dispatching to the Redis backend.
/// Clones share the connection pool.
#[derive(Clone)]
pub struct Client {
    pub(super) backend: Arc<RedisBackend>,
    pub(super) tracer: Tracer,
    pub(super) key_prefix: Option<String>,
    /// The database's declared name, which spans are named after and record
    /// (`encore.cache.database`).
    pub(super) database: Arc<str>,
    /// Whether spans record the keys operated on (`encore.cache.key`): keys
    /// often hold user data, so only where the runtime config says to.
    pub(super) capture_keys: bool,
    /// What the pool connects with, for the connections it does not hold: a
    /// subscription has one of its own.
    pub(super) client: redis::Client,
    /// In a service of a test session: where each test's keys are, which
    /// what is done for a test is done on ([`Client::key_prefix_now`]).
    pub(super) test_keys: Option<Arc<TestKeys>>,
    /// Whether the client only reads, as a read handle's does: every command
    /// that writes is refused before it is sent. See [`Client::with_access`].
    pub(super) read_only: bool,
    /// The database's read-only pool, when its runtime config has one.
    read_only_pool: Option<Arc<ReadOnlyPool>>,
}

/// Where the keys of the tests' own instances of a Redis database are, in a
/// service of a test session (see [`crate::test_data`]): each test's under a
/// prefix of its own, on the server and through the connections the
/// service has, which the session says when the service first does
/// something on the database for the test.
pub(crate) struct TestKeys {
    resolver: Arc<dyn crate::resolver::ResourceResolver>,
    database: crate::names::EncoreName,
    prefixes: crate::test_data::PerTest<String>,
}

impl TestKeys {
    pub(crate) fn new(
        resolver: Arc<dyn crate::resolver::ResourceResolver>,
        database: crate::names::EncoreName,
    ) -> Self {
        Self {
            resolver,
            database,
            prefixes: Default::default(),
        }
    }

    /// The prefix of `test`'s keys. Asks the session on first use, and
    /// blocks until it answers. A test whose prefix cannot be had gets one
    /// nothing else reads, rather than the session's own data: what it
    /// stores is then lost, and why is logged.
    fn prefix(&self, test: &str) -> String {
        let made = self
            .prefixes
            .get_or_make(test, || Ok::<_, std::convert::Infallible>(self.ask(test)));
        match made {
            Ok(prefix) => prefix,
            Err(never) => match never {},
        }
    }

    fn ask(&self, test: &str) -> String {
        let asked = self
            .resolver
            .create_instance(
                crate::resolver::ResourceKind::CacheCluster,
                &self.database,
                None,
                test,
            )
            .and_then(|delta| {
                delta
                    .infra
                    .and_then(|infra| infra.resources)
                    .and_then(|resources| resources.redis_clusters.into_iter().next())
                    .and_then(|cluster| cluster.databases.into_iter().next())
                    .and_then(|database| database.key_prefix)
                    .filter(|prefix| !prefix.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("the session answered with no key prefix"))
            });
        asked.unwrap_or_else(|err| {
            tracing::error!(
                "Redis database {}: the data of the test {test} is not available, and what is                  stored for it is lost: {err:#}",
                self.database
            );
            format!("encore-test-unavailable/{test}/")
        })
    }
}

/// Runs `f` in an `encore.cache.operation` span, a child of the current
/// context: what a [`Client`] traces its operations with, and a connection
/// taken out of its pool too.
pub(super) async fn traced<T, Fut>(
    tracer: &Tracer,
    capture_keys: bool,
    database: &str,
    operation: &'static str,
    keys: &[&str],
    f: impl FnOnce() -> Fut,
) -> OpResult<T>
where
    Fut: Future<Output = Result<T>>,
{
    let mut attrs = vec![
        KeyValue::new(attr::ENCORE_CACHE_DATABASE, database.to_string()),
        KeyValue::new(attr::ENCORE_CACHE_OPERATION, operation),
        KeyValue::new(attr::ENCORE_CACHE_PROVIDER, encore_cache_provider::REDIS),
    ];
    // The keys, so that a trace says which entries a call read or wrote.
    if capture_keys && !keys.is_empty() {
        let keys: Vec<StringValue> = keys.iter().map(|k| k.to_string().into()).collect();
        attrs.push(KeyValue::new(
            attr::ENCORE_CACHE_KEY,
            Value::Array(Array::String(keys)),
        ));
    }
    let mut span = tracer
        .span_builder(format!("{operation} {database}"))
        .with_kind(SpanKind::Client)
        .with_attributes(attrs)
        .start_with_context(tracer, &crate::test_data::current_context());

    let result = f()
        .await
        .map_err(|err| OpError::new(operation, keys.first().copied().unwrap_or(""), err));

    let (cache_result, status) = match &result {
        Ok(_) => (encore_cache_result::OK, Status::Unset),
        Err(err) => (encore_cache_result::ERROR, Status::error(err.to_string())),
    };
    span.set_attribute(KeyValue::new(attr::ENCORE_CACHE_RESULT, cache_result));
    span.set_status(status);
    span.end();

    result
}

impl Client {
    pub(crate) fn new(
        client: redis::Client,
        database: &str,
        key_prefix: Option<String>,
        telemetry: telemetry::Pipeline,
        capture_keys: bool,
        min_conns: u32,
        max_conns: u32,
    ) -> anyhow::Result<Self> {
        Self::new_managed(
            client,
            database,
            key_prefix,
            telemetry,
            capture_keys,
            min_conns,
            max_conns,
            Lifecycle::new(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_managed(
        client: redis::Client,
        database: &str,
        key_prefix: Option<String>,
        telemetry: telemetry::Pipeline,
        capture_keys: bool,
        min_conns: u32,
        max_conns: u32,
        lifecycle: Lifecycle,
    ) -> anyhow::Result<Self> {
        let backend = RedisBackend::new(
            client.clone(),
            database.to_string(),
            min_conns,
            max_conns,
            lifecycle,
        )?;
        Ok(Self {
            backend: Arc::new(backend),
            tracer: telemetry.tracer(),
            key_prefix,
            database: database.into(),
            capture_keys,
            client,
            test_keys: None,
            read_only: false,
            read_only_pool: None,
        })
    }

    /// The client, with `pool` as the database's read-only pool: what
    /// [`Client::with_access`] reads through.
    pub(crate) fn with_read_only_pool(mut self, pool: Option<ReadOnlyPoolConfig>) -> Self {
        self.read_only_pool = pool.map(|config| {
            Arc::new(ReadOnlyPool {
                config,
                database: self.database.to_string(),
                lifecycle: self.backend.lifecycle.clone(),
                backend: Default::default(),
            })
        });
        self
    }

    /// The client a handle with `access` runs its commands through:
    ///
    /// - [`Access::ReadWrite`]: this client.
    /// - [`Access::Read`]: one on the database's read-only pool, if its
    ///   runtime config has one, and otherwise one on this client's pool on
    ///   the primary.
    /// - [`Access::ReadPrimary`]: the same, but on the read-only pool only if
    ///   it connects to the primary, the cluster having no read replica or
    ///   hot standby.
    ///
    /// Either way a reading client refuses every command that writes before
    /// sending it: one whose SDK says it writes, and a raw one unless Redis's
    /// command table says it doesn't. Redis has no read-only mode for a
    /// connection, so on the primary that is all that stops a write; on the
    /// read-only pool its role's ACL, where it has one, stops it too.
    /// [`Client::acquire`] and [`Client::subscribe`] on a reading client
    /// connect where its commands do.
    ///
    /// The read-only pool is built the first time it is used. Called on the
    /// client the database made ([`super::Cluster::client`]).
    pub fn with_access(&self, access: Access) -> anyhow::Result<Client> {
        if access == Access::ReadWrite {
            return Ok(self.clone());
        }
        let pool = self
            .read_only_pool
            .as_deref()
            .filter(|pool| access.uses_read_only_pool(pool.config.on_primary));
        let mut client = Client {
            read_only: true,
            read_only_pool: None,
            ..self.clone()
        };
        if let Some(pool) = pool {
            client.backend = pool.backend()?;
            client.client = pool.config.client.clone();
        }
        Ok(client)
    }

    /// Whether the client only reads: see [`Client::with_access`].
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// The client, doing what is done for a test on the test's own keys,
    /// which `keys` says where are.
    pub(crate) fn with_test_keys(mut self, keys: Option<Arc<TestKeys>>) -> Self {
        self.test_keys = keys;
        self
    }

    /// The prefix the keys of what is begun now are stored under: the
    /// database's, or in a service of a test session, for work the current
    /// context says is a test's
    /// ([`current_test`](crate::test_data::current_test)), that of the
    /// test's own.
    pub(super) fn key_prefix_now(&self) -> Option<std::borrow::Cow<'_, str>> {
        let of_test = self
            .test_keys
            .as_ref()
            .zip(crate::test_data::current_test())
            .map(|(keys, test)| keys.prefix(&test));
        match of_test {
            Some(prefix) => Some(prefix.into()),
            None => self.key_prefix.as_deref().map(Into::into),
        }
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;
