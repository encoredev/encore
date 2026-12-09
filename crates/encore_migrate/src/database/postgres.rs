//! The Postgres migration backend.

use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::{Config, NoTls, Socket};

use crate::NIL_VERSION;
use crate::database::Database;
use crate::error::DatabaseError;

/// golang-migrate's advisory-lock salt; reused so lock ids match.
const ADVISORY_LOCK_SALT: u32 = 1_486_364_155;

/// Configuration for a [`PostgresDriver`].
#[derive(Debug, Clone)]
pub struct PostgresOptions {
    /// The schema holding the version-tracking table. Defaults to `public`.
    pub schema: String,
    /// The version-tracking table name. Defaults to `schema_migrations`.
    pub table: String,
}

impl Default for PostgresOptions {
    fn default() -> Self {
        Self {
            schema: "public".to_string(),
            table: "schema_migrations".to_string(),
        }
    }
}

/// A Postgres-backed migration [`Database`].
///
/// Holds a single connection so the session-scoped advisory lock spans an entire
/// migration run.
pub struct PostgresDriver {
    client: tokio_postgres::Client,
    schema: String,
    table: String,
    lock_id: i64,
    is_locked: AtomicBool,
}

impl PostgresDriver {
    /// Connects using a libpq-style connection string (e.g.
    /// `host=... user=... dbname=...`), without TLS.
    pub async fn connect_str(conn: &str, options: PostgresOptions) -> Result<Self, DatabaseError> {
        let config: Config = conn.parse().map_err(DatabaseError::Connect)?;
        Self::connect(config, options).await
    }

    /// Connects using a prepared [`tokio_postgres::Config`], without TLS.
    pub async fn connect(config: Config, options: PostgresOptions) -> Result<Self, DatabaseError> {
        Self::connect_tls(config, NoTls, options).await
    }

    /// Connects using a prepared [`tokio_postgres::Config`] and a caller-supplied
    /// TLS connector (e.g. `postgres_native_tls::MakeTlsConnector`), for servers
    /// that require encrypted connections.
    ///
    /// This crate stays agnostic of the TLS implementation: anything satisfying
    /// [`MakeTlsConnect<Socket>`](tokio_postgres::tls::MakeTlsConnect) works,
    /// including [`NoTls`] (which is exactly what [`connect`](Self::connect)
    /// passes).
    pub async fn connect_tls<T>(
        config: Config,
        tls: T,
        options: PostgresOptions,
    ) -> Result<Self, DatabaseError>
    where
        T: MakeTlsConnect<Socket>,
        T::Stream: Send + 'static,
    {
        let dbname = config.get_dbname().unwrap_or_default().to_string();
        let (client, connection) = config.connect(tls).await.map_err(DatabaseError::Connect)?;
        // Drive the connection in the background for the life of the client.
        tokio::spawn(async move {
            let _ = connection.await;
        });

        let lock_id = advisory_lock_id(&dbname, &options.schema, &options.table);
        Ok(Self {
            client,
            schema: options.schema,
            table: options.table,
            lock_id,
            is_locked: AtomicBool::new(false),
        })
    }

    /// The quoted, schema-qualified version-tracking table name.
    fn qualified_name(&self) -> String {
        format!("{}.{}", quote_ident(&self.schema), quote_ident(&self.table))
    }
}

#[async_trait]
impl Database for PostgresDriver {
    async fn lock(&self) -> Result<(), DatabaseError> {
        if self
            .is_locked
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(DatabaseError::Locked);
        }
        match self
            .client
            .query("SELECT pg_advisory_lock($1)", &[&self.lock_id])
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                self.is_locked.store(false, Ordering::SeqCst);
                Err(DatabaseError::Query(e))
            }
        }
    }

    async fn unlock(&self) -> Result<(), DatabaseError> {
        if self
            .is_locked
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(DatabaseError::NotLocked);
        }
        match self
            .client
            .query("SELECT pg_advisory_unlock($1)", &[&self.lock_id])
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => {
                self.is_locked.store(true, Ordering::SeqCst);
                Err(DatabaseError::Query(e))
            }
        }
    }

    async fn ensure_version_table(&self) -> Result<(), DatabaseError> {
        let q = self.qualified_name();
        // Create the table, then seed exactly one NIL_VERSION row if empty. The
        // seeded row makes atomic mode's `UPDATE` always affect a row and reads
        // back identically to an empty table.
        let sql = format!(
            "CREATE TABLE IF NOT EXISTS {q} (\
                 version bigint NOT NULL PRIMARY KEY, \
                 dirty boolean NOT NULL DEFAULT false);\n\
             INSERT INTO {q} (version, dirty) \
                 SELECT {NIL_VERSION}, false WHERE NOT EXISTS (SELECT 1 FROM {q});"
        );
        self.client
            .batch_execute(&sql)
            .await
            .map_err(DatabaseError::Query)
    }

    async fn run(&self, sql: &str) -> Result<(), DatabaseError> {
        self.client
            .batch_execute(sql)
            .await
            .map_err(DatabaseError::Query)
    }

    async fn set_version(&self, version: i64, dirty: bool) -> Result<(), DatabaseError> {
        let q = self.qualified_name();
        // DELETE + INSERT as one implicit transaction keeps the table single-row
        // regardless of prior state. `version`/`dirty` are numeric/boolean, so
        // formatting them directly is injection-safe.
        let sql = format!(
            "DELETE FROM {q};\nINSERT INTO {q} (version, dirty) VALUES ({version}, {dirty});"
        );
        self.client
            .batch_execute(&sql)
            .await
            .map_err(DatabaseError::Query)
    }

    async fn version(&self) -> Result<(i64, bool), DatabaseError> {
        let row = self
            .client
            .query_opt(
                &format!(
                    "SELECT version, dirty FROM {} LIMIT 1",
                    self.qualified_name()
                ),
                &[],
            )
            .await
            .map_err(DatabaseError::Query)?;
        Ok(match row {
            Some(r) => (r.get::<_, i64>(0), r.get::<_, bool>(1)),
            None => (NIL_VERSION, false),
        })
    }

    async fn apply_atomic(&self, sql: &str, target_version: i64) -> Result<(), DatabaseError> {
        let batch = atomic_sql(sql, &self.qualified_name(), target_version);
        self.client
            .batch_execute(&batch)
            .await
            .map_err(DatabaseError::Query)
    }
}

/// Builds the atomic-mode batch: the migration body followed by the version
/// bump, run as one simple-query (one implicit transaction).
///
/// The leading `;` safely terminates the body whether or not it already ends in
/// one (a doubled `;` is an empty statement, which Postgres accepts).
fn atomic_sql(body: &str, qualified_table: &str, version: i64) -> String {
    format!("{body}\n; UPDATE {qualified_table} SET version = {version}")
}

/// Computes the session advisory-lock id, matching golang-migrate's
/// `GenerateAdvisoryLockId(database, schema, table)`: a CRC32 (IEEE) of the names
/// joined by NUL, multiplied by a fixed salt.
fn advisory_lock_id(database: &str, schema: &str, table: &str) -> i64 {
    let joined = format!("{schema}\u{0}{table}\u{0}{database}");
    let sum = crc32_ieee(joined.as_bytes());
    i64::from(sum.wrapping_mul(ADVISORY_LOCK_SALT))
}

/// CRC32 (IEEE 802.3, reflected, polynomial `0xEDB88320`).
fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Quotes a SQL identifier, escaping embedded double quotes.
fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_reference_vector() {
        // The canonical CRC32/IEEE check value for "123456789".
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn advisory_lock_id_is_deterministic() {
        let a = advisory_lock_id("app", "public", "schema_migrations");
        let b = advisory_lock_id("app", "public", "schema_migrations");
        assert_eq!(a, b);
        // Different inputs yield a different id.
        assert_ne!(a, advisory_lock_id("other", "public", "schema_migrations"));
    }

    #[test]
    fn atomic_sql_appends_update_for_both_body_shapes() {
        // Body without a trailing semicolon.
        assert_eq!(
            atomic_sql("CREATE TABLE t ()", "\"public\".\"sm\"", 3),
            "CREATE TABLE t ()\n; UPDATE \"public\".\"sm\" SET version = 3"
        );
        // Body that already ends in a semicolon: the leading `;` yields a
        // harmless empty statement between the two.
        assert_eq!(
            atomic_sql("CREATE TABLE t ();", "\"public\".\"sm\"", -1),
            "CREATE TABLE t ();\n; UPDATE \"public\".\"sm\" SET version = -1"
        );
    }

    #[test]
    fn quote_ident_escapes_quotes() {
        assert_eq!(quote_ident("schema_migrations"), "\"schema_migrations\"");
        assert_eq!(quote_ident("we\"ird"), "\"we\"\"ird\"");
    }

    /// Compile-time coverage for the [`PostgresDriver::connect_tls`] bounds:
    /// any [`MakeTlsConnect<Socket>`] with a `Send + 'static` stream must be
    /// accepted, which is what lets callers pass e.g.
    /// `postgres_native_tls::MakeTlsConnector` without this crate depending on
    /// a TLS implementation. Never called; it exists to fail the build if the
    /// bounds tighten.
    #[allow(dead_code)]
    fn connect_tls_is_generic_over_the_connector<T>(
        config: Config,
        tls: T,
    ) -> impl std::future::Future<Output = Result<PostgresDriver, DatabaseError>>
    where
        T: MakeTlsConnect<Socket>,
        T::Stream: Send + 'static,
    {
        PostgresDriver::connect_tls(config, tls, PostgresOptions::default())
    }

    /// Exercises the `connect_tls` plumbing end-to-end without a real Postgres:
    /// a throwaway listener accepts the TCP connection and hangs up, so the
    /// handshake fails and must surface as [`DatabaseError::Connect`].
    #[tokio::test]
    async fn connect_tls_maps_handshake_failure_to_connect_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            // Accept and immediately drop the connection.
            let _ = listener.accept().await;
        });

        let mut config = Config::new();
        config
            .host("127.0.0.1")
            .port(addr.port())
            .user("u")
            .dbname("d");
        match PostgresDriver::connect_tls(config, NoTls, PostgresOptions::default()).await {
            Err(DatabaseError::Connect(_)) => {}
            Err(other) => panic!("expected DatabaseError::Connect, got: {other:?}"),
            Ok(_) => panic!("handshake against a hung-up socket must fail"),
        }
    }
}
