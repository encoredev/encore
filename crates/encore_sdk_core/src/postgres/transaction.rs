use tokio_postgres::types::BorrowToSql;

use opentelemetry::Context;
use opentelemetry::trace::{Span as _, TraceContextExt as _};

use super::{
    Cursor,
    client::{
        Completion, Conn, Error, Instruments, PooledConn, QuerySpan, end_transaction, start_query,
    },
};
use crate::telemetry::Span;

// Heavily inspired by rust-postgres, but where the transaction doesnt have a lifetime, so it can
// be shared via napi-rs.
//
// https://github.com/sfackler/rust-postgres/blob/720ffe83216714bf9716a03122c547a2e8e9bfd9/tokio-postgres/src/transaction.rs

/// The connection a transaction runs on: one it took from the pool and returns
/// when it ends, or one a [`Connection`](super::Connection) lends it.
pub(crate) enum TxConn {
    Owned(PooledConn),
    /// Holds the connection's lock for reading, so it cannot be closed under
    /// the transaction. Always `Some`: `Connection::begin` checks before lending.
    Lent(tokio::sync::OwnedRwLockReadGuard<Option<PooledConn>>),
}

impl std::ops::Deref for TxConn {
    type Target = Conn;

    fn deref(&self) -> &Self::Target {
        match self {
            TxConn::Owned(conn) => conn,
            TxConn::Lent(guard) => guard.as_ref().expect("a lent connection is open"),
        }
    }
}

pub struct Transaction {
    conn: TxConn,
    instruments: Instruments,
    /// The database name (`db.namespace`).
    namespace: String,
    /// The transaction's own span, started by `Pool::begin`. It parents every
    /// query run inside the transaction, and is ended by whichever of commit,
    /// rollback, or `Drop` completes it.
    span: Span,
    done: bool,
}

/// The isolation level of a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationLevel {
    /// Postgres runs it as `ReadCommitted`.
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl IsolationLevel {
    fn sql(self) -> &'static str {
        match self {
            IsolationLevel::ReadUncommitted => "READ UNCOMMITTED",
            IsolationLevel::ReadCommitted => "READ COMMITTED",
            IsolationLevel::RepeatableRead => "REPEATABLE READ",
            IsolationLevel::Serializable => "SERIALIZABLE",
        }
    }
}

/// How a transaction runs; what isn't set is the database's default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TransactionOptions {
    pub isolation: Option<IsolationLevel>,
    /// `READ ONLY` if true, `READ WRITE` if false. A transaction a read
    /// handle begins is read-only whatever this says.
    pub read_only: Option<bool>,
    /// `DEFERRABLE` if true, `NOT DEFERRABLE` if false. It matters only to a
    /// serializable, read-only transaction, which then waits until it can run
    /// without serialization failures.
    pub deferrable: Option<bool>,
}

impl TransactionOptions {
    /// The statement that begins a transaction with the options:
    /// `BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE`, or `BEGIN`.
    pub fn begin_statement(&self) -> String {
        let mut statement = String::from("BEGIN");
        if let Some(isolation) = self.isolation {
            statement.push_str(" ISOLATION LEVEL ");
            statement.push_str(isolation.sql());
        }
        match self.read_only {
            Some(true) => statement.push_str(" READ ONLY"),
            Some(false) => statement.push_str(" READ WRITE"),
            None => {}
        }
        match self.deferrable {
            Some(true) => statement.push_str(" DEFERRABLE"),
            Some(false) => statement.push_str(" NOT DEFERRABLE"),
            None => {}
        }
        statement
    }
}

impl Transaction {
    /// Issues `statement` (`BEGIN`, with any options) on `conn`, taking ownership of an already-started
    /// transaction span (see `Pool::begin`, which starts it before acquiring the
    /// connection). On failure this ends that span, since no `Transaction` is
    /// returned to do it later.
    ///
    /// `BEGIN` deliberately gets no query span of its own: the transaction span
    /// already covers the interval, and its completion type records how it
    /// ended.
    pub(crate) async fn begin(
        conn: TxConn,
        instruments: Instruments,
        namespace: String,
        mut span: Span,
        statement: &str,
    ) -> Result<Self, Error> {
        struct RollbackIfNotDone<'me> {
            client: &'me tokio_postgres::Client,
            done: bool,
        }

        impl Drop for RollbackIfNotDone<'_> {
            fn drop(&mut self) {
                if self.done {
                    return;
                }

                self.client.__private_api_rollback(None);
            }
        }

        // This is done, as `Future` created by this method can be dropped after
        // `RequestMessages` is synchronously send to the `Connection` by
        // `batch_execute()`, but before `Responses` is asynchronously polled to
        // completion. In that case `Transaction` won't be created and thus
        // won't be rolled back.
        {
            let mut cleaner = RollbackIfNotDone {
                client: &conn,
                done: false,
            };

            if let Err(err) = conn.batch_execute(statement).await.map_err(Error::from) {
                end_transaction(&mut span, Some(&err), Completion::Rollback);
                return Err(err);
            }

            cleaner.done = true;
        }

        Ok(Transaction {
            conn,
            instruments,
            namespace,
            span,
            done: false,
        })
    }

    pub async fn commit(mut self) -> Result<(), Error> {
        self.done = true;
        self.finish("COMMIT", Completion::Commit).await
    }

    pub async fn rollback(mut self) -> Result<(), Error> {
        self.done = true;
        self.finish("ROLLBACK", Completion::Rollback).await
    }

    /// Runs the statement that completes the transaction and ends its span.
    /// `completion` records what was *attempted*: a failed `COMMIT` still ends
    /// as a commit, with the failure carried in the span's error.
    async fn finish(&mut self, stmt: &str, completion: Completion) -> Result<(), Error> {
        let result = self.conn.batch_execute(stmt).await.map_err(Error::from);

        end_transaction(&mut self.span, result.as_ref().err(), completion);

        result
    }

    /// The client the transaction runs on, for a caller that runs its own
    /// statements in it. Pair with [`Self::query_span`] to trace them.
    pub fn client(&self) -> &tokio_postgres::Client {
        &self.conn
    }

    /// Tells the connection the caller is about to run `statement` in the
    /// transaction. See [`PooledClient::will_run`](super::PooledClient::will_run):
    /// a `SET` in a transaction outlasts it once it commits.
    pub fn will_run(&self, statement: &str) {
        self.conn.will_run(statement);
    }

    /// `query` prepared on the transaction's connection, as
    /// [`Conn::prepare_cached`] describes.
    pub async fn prepare_cached(
        &self,
        query: &str,
    ) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
        self.conn.prepare_cached(query).await
    }

    /// See [`Conn::statement_failed`].
    pub fn statement_failed(&self, err: &tokio_postgres::Error) -> bool {
        self.conn.statement_failed(err)
    }

    /// Runs `query`'s statement with `run`, prepared as
    /// [`Self::prepare_cached`] describes. One that proves stale fails, and
    /// is prepared again by the next run: its failure has aborted the
    /// transaction.
    pub async fn run_cached<T, F, Fut>(
        &self,
        query: &str,
        run: F,
    ) -> Result<T, tokio_postgres::Error>
    where
        F: Fn(tokio_postgres::Statement) -> Fut,
        Fut: std::future::Future<Output = Result<T, tokio_postgres::Error>>,
    {
        self.conn.run_cached(query, false, run).await
    }

    /// Starts the trace span of a query the caller runs itself, as a child of
    /// the transaction's span.
    pub fn query_span(&self, query: &str) -> QuerySpan {
        QuerySpan::new(start_query(
            &self.instruments,
            &self.namespace,
            &self.context(),
            query,
        ))
    }

    /// The context of the transaction's span: what parents its queries.
    fn context(&self) -> Context {
        Context::new().with_remote_span_context(self.span.span_context().clone())
    }

    pub async fn query_raw<P, I>(&self, query: &str, params: I) -> Result<Cursor, Error>
    where
        P: BorrowToSql,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
    {
        let op = start_query(&self.instruments, &self.namespace, &self.context(), query);
        self.conn.will_run(query);
        let result = self
            .conn
            .query_rows(query, params, false)
            .await
            .map_err(Error::from);
        op.end(&result);

        Ok(Cursor::new(result?))
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if self.done {
            return;
        }

        tracing::warn!("transaction not completed, forcing rollback");
        self.conn.__private_api_rollback(None);

        // Not an error end: rolling back on drop is the documented way to use
        // this type from Rust ("an early return cannot leave one open"), so
        // an errored span would flag ordinary control flow. The attribute
        // distinguishes it from an explicit rollback.
        end_transaction(&mut self.span, None, Completion::Implicit);
    }
}
