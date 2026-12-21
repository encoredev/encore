"""Postgres declarations, explicit access handles, and streaming queries.

Declare databases at module scope and use their query methods to execute SQL.
Use begin() for transactions and acquire() for dedicated pooled connections.

Typical usage example:

    from encore.storage import postgres

    db = postgres.Database("orders", migrations="./migrations")

    async def get_user(user_id: int):
        return await db.query("SELECT * FROM users WHERE id = $1", user_id).one()

Rows map column names to the Python types asyncpg and psycopg use: numeric is
decimal.Decimal with the column's scale (Decimal("7.00"), Decimal("NaN"),
Decimal("Infinity")), timestamptz an aware datetime in UTC, timestamp a naive
datetime, date and time datetime.date and datetime.time, interval
datetime.timedelta (a month counted as 30 days), bytea bytes, arrays lists,
and JSON its decoded value; uuid, inet and cidr are strings. A type the SDK
doesn't decode (money, timetz, ranges, bit, xml, an extension's) is a str in
the server's text form, and an array of one a list of such strings.

Parameters accept the same types, and a naive datetime bound to a timestamptz
is UTC. An interval also takes an exact Interval, and a str in any form
Postgres parses. A type the SDK doesn't encode takes a str, which the server
parses.
"""

from __future__ import annotations

from collections.abc import AsyncGenerator, Callable, Generator, Mapping
from dataclasses import dataclass
from enum import Enum
from types import TracebackType
from typing import Any, Literal

from ...internal._instrumentation import sdk_logger
from ...internal.testscope import Handle
from ...internal.runtime import EncoreError, _native, runtime
from ...tracing._context import active_ctx_bytes

__all__ = [
    "Database",
    "DatabaseRef",
    "Queryable",
    "Cursor",
    "Connection",
    "Transaction",
    "ExecResult",
    "Interval",
    "IsolationLevel",
    "Row",
    "DatabaseError",
    "ErrorCode",
    "NoRowsError",
    "TooManyRowsError",
]

logger = sdk_logger(__name__)
Row = dict[str, Any]
_Access = Literal["reader", "writer", "admin"]

IsolationLevel = Literal["read_committed", "repeatable_read", "serializable"]
"""A transaction's isolation level, as Postgres's ISOLATION LEVEL names it.

"read_committed" is Postgres's default: each statement sees what committed
before it began. "repeatable_read" sees what committed before the transaction's
first statement. "serializable" also fails one of two transactions that could
not have run one after the other, with SERIALIZATION_FAILURE; retry it.
"""


@dataclass(frozen=True)
class ExecResult:
    """An immutable result of a completed SQL statement.

    Attributes:
        rows_affected: The number of rows affected, as reported by Postgres.
    """

    rows_affected: int


@dataclass(frozen=True)
class Interval:
    """An exact Postgres interval, for query parameters.

    Postgres keeps an interval's months, days and microseconds apart, since a
    month has no fixed number of days, nor a day (across a change of daylight
    saving time) of microseconds. A datetime.timedelta parameter has no months,
    and an interval column reads as one with a month counted as 30 days, so
    bind an Interval where that matters.

    Typical usage example:

        await db.exec(
            "UPDATE plans SET period = $1 WHERE id = $2", Interval(months=1), plan_id
        )

    Attributes:
        months: Whole months, within a 32-bit integer.
        days: Whole days, within a 32-bit integer.
        microseconds: Whole microseconds, within a 64-bit integer.
    """

    months: int = 0
    days: int = 0
    microseconds: int = 0


class ErrorCode(str, Enum):
    """What kind of error a database reported, by its SQLSTATE.

    The cases an app most often handles; OTHER is any other, whose SQLSTATE
    says what. The values are the codes as every Encore SDK spells them.
    """

    OTHER = "other"
    """None of the others; the SQLSTATE says what."""
    NOT_NULL_VIOLATION = "not_null_violation"
    """A NOT NULL constraint would be violated (23502)."""
    FOREIGN_KEY_VIOLATION = "foreign_key_violation"
    """A foreign key constraint would be violated (23503)."""
    UNIQUE_VIOLATION = "unique_violation"
    """A unique constraint would be violated (23505)."""
    CHECK_VIOLATION = "check_violation"
    """A check constraint would be violated (23514)."""
    EXCLUDE_VIOLATION = "exclude_violation"
    """An exclusion constraint would be violated (23P01)."""
    TRANSACTION_FAILED = "transaction_failed"
    """A statement ran in a transaction an earlier statement failed (25P02)."""
    DEADLOCK_DETECTED = "deadlock_detected"
    """A deadlock was detected (40P01)."""
    TOO_MANY_CONNECTIONS = "too_many_connections"
    """The server refused a connection: it has as many as it allows (53300)."""
    SERIALIZATION_FAILURE = "serialization_failure"
    """A transaction could not be serialized with a concurrent one (40001).

    Retrying it may succeed.
    """
    READ_ONLY_TRANSACTION = "read_only_transaction"
    """A write in a read-only transaction (25006), such as one through read()."""
    LOCK_NOT_AVAILABLE = "lock_not_available"
    """A lock could not be taken without waiting (55P03)."""
    QUERY_CANCELED = "query_canceled"
    """The statement was canceled (57014): by a timeout, or on request."""
    CONNECTION_FAILURE = "connection_failure"
    """The database could not be reached, or the connection was lost (class 08)."""


class DatabaseError(EncoreError):
    """An error a database reported, or a failure to reach it.

    Raised by queries, statements and transactions for what the server
    reports, such as a constraint violation, and for a database that can't
    be reached: that one has SQLSTATE 08001, CONNECTION_FAILURE, the client's
    message and none of the optional fields. The caller's mistakes, such as a
    parameter of a type Postgres can't take, and a handle used while busy or
    closed, raise EncoreError instead. A DatabaseError is an EncoreError too.

    The optional fields are sent only for some errors (see
    https://www.postgresql.org/docs/current/protocol-error-fields.html); one
    being there says nothing about the others.

    Typical usage example:

        try:
            await db.exec("INSERT INTO users (email) VALUES ($1)", email)
        except postgres.DatabaseError as e:
            if e.code is postgres.ErrorCode.UNIQUE_VIOLATION:
                raise APIError(ErrCode.ALREADY_EXISTS, "email taken") from e
            raise

    Attributes:
        code: What kind of error it is, by its SQLSTATE.
        sql_state: The SQLSTATE, such as "23505".
        severity: "ERROR", "FATAL" or "PANIC".
        message: The primary message: accurate, terse, one line.
        detail: A secondary message with more detail, such as the key a unique
            violation conflicted on.
        hint: A suggestion what to do about it.
        schema_name: The schema of the object the error is about.
        table_name: The table the error is about.
        column_name: The column the error is about.
        data_type_name: The data type the error is about.
        constraint_name: The constraint the error is about; an index counts
            as one.
    """

    code: ErrorCode
    sql_state: str
    severity: str
    message: str
    detail: str | None
    hint: str | None
    schema_name: str | None
    table_name: str | None
    column_name: str | None
    data_type_name: str | None
    constraint_name: str | None

    def __init__(
        self,
        display: str,
        *,
        code: ErrorCode | str,
        sql_state: str,
        severity: str,
        message: str,
        detail: str | None = None,
        hint: str | None = None,
        schema_name: str | None = None,
        table_name: str | None = None,
        column_name: str | None = None,
        data_type_name: str | None = None,
        constraint_name: str | None = None,
    ) -> None:
        """Make an error; the runtime makes them for what a database reports.

        Args:
            display: What str() of the error reads, such as 'ERROR: duplicate
                key value violates unique constraint "users_pkey" (Code
                unique_violation: SQLSTATE 23505)'.
            code: What kind of error it is.
            sql_state: The SQLSTATE.
            severity: "ERROR", "FATAL" or "PANIC".
            message: The primary message.
            detail: The secondary message, if any.
            hint: The suggestion, if any.
            schema_name: The schema the error is about, if any.
            table_name: The table the error is about, if any.
            column_name: The column the error is about, if any.
            data_type_name: The data type the error is about, if any.
            constraint_name: The constraint the error is about, if any.
        """
        super().__init__(display)
        self.code = ErrorCode(code)
        self.sql_state = sql_state
        self.severity = severity
        self.message = message
        self.detail = detail
        self.hint = hint
        self.schema_name = schema_name
        self.table_name = table_name
        self.column_name = column_name
        self.data_type_name = data_type_name
        self.constraint_name = constraint_name


class NoRowsError(EncoreError, LookupError):
    """Cursor.one() found no row.

    Use first() for a query that may match none. A NoRowsError is an
    EncoreError, and a LookupError as a missing key is.
    """


class TooManyRowsError(EncoreError):
    """Cursor.one() found more than one row."""


class Cursor:
    """A SQL cursor consumed once by iteration, one(), first(), or all().

    Execution starts when iteration advances or a helper is awaited. Starting
    one consumption mode prevents any other consumption of this query, including
    after an error or partial iteration. Obtain cursors from query() on a
    database, reference, connection, or transaction.

    Exhaust a stream or call aclose() to release its connection. For early exits,
    use the query as an async context manager. Entering the context does not
    execute or consume the query. Leaving it closes the stream. The one(),
    first(), and all() helpers close their cursors automatically.
    """

    def __init__(self, rows: AsyncGenerator[Row, None]) -> None:
        """Initialize a cursor with a deferred row stream.

        Args:
            rows: The row stream that executes the query when advanced.
        """
        self._rows = rows
        self._consumed = False

    def _consume(self) -> AsyncGenerator[Row, None]:
        if self._consumed:
            raise EncoreError("query has already been consumed")
        self._consumed = True
        return self._rows

    def __aiter__(self) -> AsyncGenerator[Row, None]:
        """Return the row iterator and reserve this query for streaming.

        Returns:
            An async iterator yielding dictionaries of column names to values.
        """
        return self._consume()

    async def one(self) -> Row:
        """Return the query's only row and close the cursor.

        Use first() when the query may match no rows.

        Returns:
            A dictionary of column names to values.

        Raises:
            NoRowsError: The query returns no rows.
            TooManyRowsError: The query returns more than one row.
            DatabaseError: The database fails the query.
            EncoreError: The query can't run, such as for a parameter of a type
                Postgres can't take.
        """
        rows = self._consume()
        try:
            found = None
            async for row in rows:
                if found is not None:
                    raise TooManyRowsError("query returned more than one row")
                found = row
            if found is None:
                raise NoRowsError("query returned no rows")
            return found
        finally:
            await rows.aclose()

    async def first(self) -> Row | None:
        """Return the query's first row, if any, and close the cursor.

        Rows after the first are not read.

        Returns:
            A dictionary of column names to values, or None if no rows match.

        Raises:
            DatabaseError: The database fails the query.
            EncoreError: The query can't run, such as for a parameter of a type
                Postgres can't take.
        """
        rows = self._consume()
        try:
            async for row in rows:
                return row
            return None
        finally:
            await rows.aclose()

    async def all(self) -> list[Row]:
        """Collect all rows in memory and close the cursor.

        Returns:
            The result rows as dictionaries of column names to values.
            An empty list if no rows match.

        Raises:
            DatabaseError: The database fails the query.
            EncoreError: The query can't run, such as for a parameter of a type
                Postgres can't take.
        """
        rows = self._consume()
        try:
            return [row async for row in rows]
        finally:
            await rows.aclose()

    async def aclose(self) -> None:
        """Close the row stream and prevent further consumption of this query.

        Closing an unstarted query does not execute SQL. Repeated closes have
        no effect. Wait for any active read or helper to finish before closing.
        """
        self._consumed = True
        await self._rows.aclose()

    async def __aenter__(self) -> Cursor:
        """Return this cursor without executing or consuming it."""
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        """Close the query without suppressing an exception from the block.

        Args:
            exc_type: The exception type, or None on a clean exit.
            exc: The exception instance, or None on a clean exit.
            tb: The traceback, or None on a clean exit.
        """
        await self.aclose()


class _Queries:
    """A query executor shared by the public Postgres wrappers.

    Attributes:
        get_handle: A callable that resolves the native execution handle on
            demand.
    """

    def __init__(self, get_handle: Callable[[], _native.PostgresHandle]) -> None:
        """Initialize the executor without resolving its native handle.

        Args:
            get_handle: A callable that returns the native execution handle.
        """
        self.get_handle = get_handle

    async def query(self, sql: str, *params: Any) -> AsyncGenerator[Row, None]:
        """Yield rows and close the native cursor when iteration ends.

        Args:
            sql: A SQL statement with positional placeholders such as $1 and $2.
            *params: Values bound to the placeholders in order.

        Yields:
            Dictionaries mapping column names to decoded Python values.

        Raises:
            DatabaseError: The database cannot be reached or fails the query.
            EncoreError: The query can't run, such as for a parameter of a type
                Postgres can't take, or its handle is busy or closed.
        """
        cursor = await self.get_handle().query(
            sql, list(params), source=active_ctx_bytes()
        )
        try:
            while (row := await cursor.next()) is not None:
                yield row
        finally:
            await cursor.close()

    async def exec(self, sql: str, *params: Any) -> ExecResult:
        """Execute a statement and wait for its affected-row count.

        Args:
            sql: A SQL statement with positional placeholders such as $1 and $2.
            *params: Values bound to the placeholders in order.

        Returns:
            An ExecResult containing the affected-row count reported by
            Postgres. Any rows returned by the statement are discarded.

        Raises:
            DatabaseError: The database cannot be reached or fails the
                statement.
            EncoreError: The statement can't run, such as for a parameter of a
                type Postgres can't take, or its handle is busy or closed.
        """
        count = await self.get_handle().exec(
            sql, list(params), source=active_ctx_bytes()
        )
        return ExecResult(rows_affected=count)


class Queryable:
    """A query interface for database references, connections, and transactions.

    SQL parameters use $1, $2, and subsequent positional placeholders.
    Connections and transactions must be open and have no other active operation
    or row stream when starting a query.
    """

    def __init__(self, queries: _Queries) -> None:
        """Initialize the interface with its query executor.

        Args:
            queries: The executor used by this handle's query methods.
        """
        self._queries = queries

    def query(self, sql: str, *params: Any) -> Cursor:
        """Create a query for streaming or fetching rows.

        Consume the query once with async iteration, one(), first(), or all().
        No SQL runs until iteration advances or a helper is awaited. Exhaust the
        stream or close it before reusing its connection or transaction. Use
        the query as an async context manager when leaving iteration early.

        Args:
            sql: A SQL statement with positional placeholders such as $1 and $2.
            *params: Values bound to the placeholders in order.

        Returns:
            A Cursor whose rows map column names to decoded Python values.

        Raises:
            DatabaseError: During iteration, the database cannot be reached or
                fails the query.
            EncoreError: During iteration, the query can't run, such as for a
                parameter of a type Postgres can't take, or its handle is busy
                or closed.
        """
        return Cursor(self._queries.query(sql, *params))

    async def exec(self, sql: str, *params: Any) -> ExecResult:
        """Execute a statement and discard any returned rows.

        Args:
            sql: A SQL statement with positional placeholders such as $1 and $2.
            *params: Values bound to the placeholders in order.

        Returns:
            An ExecResult containing the affected-row count reported by
            Postgres.

        Raises:
            DatabaseError: The database cannot be reached or fails the
                statement.
            EncoreError: The statement can't run, such as for a parameter of a
                type Postgres can't take, or its handle is busy or closed.
        """
        return await self._queries.exec(sql, *params)


class DatabaseRef(Queryable):
    """A database handle that can be passed to other functions.

    Obtain a reference from Database.read(), Database.write(), or
    Database.admin() so Encore can infer the service's required permissions.
    When Encore configures separate PostgreSQL roles, each role uses its own
    client pool. References with the same role and target share a pool.
    A read reference runs on read-only
    connections: a statement that writes fails with read_only_sql_transaction
    (SQLSTATE 25006), and the transactions it begins, and those of the
    connections it acquires, are read-only. A write or admin reference runs
    read-write.

    On the database's own pool, which a read reference shares when there is
    no read-only pool for it, that refuses mistaken writes, not deliberate
    ones: SQL that changes the session's default_transaction_read_only on the
    same connection (SET default_transaction_read_only = off) lifts it.
    Against untrusted code, the read-only pool's database role is what
    refuses writes.
    """

    def __init__(
        self,
        get_handle: Callable[[], _native.PostgresHandle],
        *,
        access: _Access,
        primary: bool = True,
    ) -> None:
        """Initialize a reference without resolving its native handle.

        Application code should use Database.read(), Database.write(), or
        Database.admin() so Encore can discover the required permissions.

        Args:
            get_handle: A callable that returns the native handle the
                reference runs on, made for its access level.
            access: The selected access level: "reader", "writer", or "admin".
            primary: Whether a reader reads from the primary rather than a
                read replica. Defaults to True.
        """
        super().__init__(_Queries(get_handle))
        self._access = access
        self._primary = primary

    @property
    def connection_string(self) -> str:
        """The proxy connection string for connecting with another client.

        A write or admin reference's connects read-write. A read reference's
        connects as its statements run: through the database's read-only
        pool, as that pool's role, if they would run on it (from a read
        replica, unless primary is set), and otherwise to the primary. Either
        way its session is read-only (default_transaction_read_only is on), so
        a write fails with SQLSTATE 25006 until SQL on it turns that off;
        through the read-only pool, its role refuses writes still.
        """
        return self._queries.get_handle().conn_string()

    def begin(
        self,
        *,
        isolation: IsolationLevel | None = None,
        read_only: bool | None = None,
        deferrable: bool | None = None,
    ) -> _BeginTransaction:
        """Create an awaitable that begins a pooled transaction.

        A read reference's transactions are read-only whatever read_only says;
        read_only=False on one is refused.

        Typical usage example:

            async with db.read().begin(
                isolation="serializable", read_only=True, deferrable=True
            ) as tx:
                report = await tx.query("SELECT * FROM totals").all()

        Args:
            isolation: The transaction's isolation level. Defaults to None,
                the database's default (read_committed unless configured
                otherwise).
            read_only: Whether the transaction is READ ONLY (True) or READ
                WRITE (False). Defaults to None, the database's default.
            deferrable: Whether a serializable, read-only transaction waits
                until it can run without serialization failures. Defaults to
                None, the database's default (not deferrable).

        Returns:
            An awaitable that produces a Transaction, also usable as an async
            context manager. No transaction starts until the result is awaited
            or entered. A clean context exit commits. An exceptional exit rolls
            back. When awaiting directly, commit or roll back the transaction
            explicitly.

        Raises:
            ValueError: The isolation level is not one of IsolationLevel's.
            DatabaseError: When awaited or entered, the database cannot be
                reached or fails to begin the transaction.
            TypeError: When awaited or entered, read_only is False on a read
                reference.
        """
        options = _options(
            isolation=isolation, read_only=read_only, deferrable=deferrable
        )
        return _BeginTransaction(self._queries.get_handle(), options)

    def acquire(self) -> _AcquireConnection:
        """Create an awaitable that acquires a pooled connection.

        Returns:
            An awaitable that produces a Connection, also usable as an async
            context manager. No connection is acquired until the result is
            awaited or entered. Leaving the context closes the connection. When
            awaiting directly, close the connection explicitly after use.

        Raises:
            DatabaseError: When awaited or entered, the database cannot be
                reached.
        """
        return _AcquireConnection(self._queries.get_handle())


class Database:
    """A module-level Postgres database declaration.

    Encore infers read-write permissions from direct database operations.
    Use read(), write(), or admin() to obtain a reference that can be passed to
    other functions.
    """

    def __init__(
        self,
        name: str,
        /,
        *,
        migrations: str | None = None,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare a new Postgres database.

        Encore discovers this declaration at module scope and provisions the
        database. Constructing it does not acquire a connection.

        Args:
            name: The logical database name, supplied as a positional string
                literal so Encore can resolve it statically.
            migrations: A slash-separated path to a subdirectory relative to the
                declaring file, such as "./migrations". Must be a string literal
                or None. Defaults to None, which declares no Encore migration
                directory.
            tags: Key/value classification for policies to read, such as
                ``{"data": "pci"}``. Keys and values are lowercase letters,
                digits, ``_`` and ``-``, at most 63 characters; a key starts
                with a letter, and keys starting with ``encore`` are reserved.
                At most 32. A dict of string literals: Encore reads it from the
                source, and the runtime ignores it.
        """
        self._name = name
        self._migrations = migrations
        # Under test, each test's instance of it.
        self._handle = Handle(
            lambda: runtime().sql_database(name),
            lambda test: test._core().sql_database(name),
            what=f"database {name!r}",
        )
        self._implicit = DatabaseRef(self._handle.get, access="writer")
        # Role-specific native handles, made on first use.
        self._writer = Handle(
            lambda: self._with_access(_native.PostgresAccess.ReadWrite)
        )
        self._admin = Handle(lambda: self._with_access(_native.PostgresAccess.Admin))
        self._reader = Handle(lambda: self._with_access(_native.PostgresAccess.Read))
        self._primary_reader = Handle(
            lambda: self._with_access(_native.PostgresAccess.ReadPrimary)
        )

    def _with_access(self, access: _native.PostgresAccess) -> _native.PostgresHandle:
        return self._handle.get().with_access(access)

    @classmethod
    def named(cls, name: str, /) -> Database:
        """Reference an existing database without declaring it again.

        Use this at module scope. The database is configured where it is
        declared.

        Args:
            name: The existing database's logical name, supplied as a positional
                string literal so Encore can resolve it statically.

        Returns:
            A Database that refers to the existing resource.
        """
        return cls(name)

    @property
    def name(self) -> str:
        """The logical name of the database."""
        return self._name

    def admin(self) -> DatabaseRef:
        """Create a handle that records admin access for this service.

        Returns:
            A reference using the configured admin role when available.
        """
        return DatabaseRef(self._admin.get, access="admin")

    def write(self) -> DatabaseRef:
        """Return a handle that records read-write access for this service.

        Returns:
            A read-write reference using the default service role.
        """
        return DatabaseRef(self._writer.get, access="writer")

    def read(self, primary: bool = False) -> DatabaseRef:
        """Create a handle that records reader access for this service.

        The handle runs on read-only connections, and its writes fail.

        Args:
            primary: Whether to read from the primary rather than a read
                replica. Defaults to False, which reads from the database's
                read-only pool on a replica if its runtime config has one.

        Returns:
            A read-only reference using the configured reader role when available.
        """
        handle = self._primary_reader if primary else self._reader
        return DatabaseRef(handle.get, access="reader", primary=primary)

    def query(self, sql: str, *params: Any) -> Cursor:
        """Create a query for streaming or fetching rows.

        Consume the query once with async iteration, one(), first(), or all().
        No SQL runs until iteration advances or a helper is awaited. See
        Queryable.query for stream cleanup requirements.

        Args:
            sql: A SQL statement with positional placeholders such as $1 and $2.
            *params: Values bound to the placeholders in order.

        Returns:
            A Cursor whose rows map column names to decoded Python values.

        Raises:
            DatabaseError: During iteration, the database cannot be reached or
                fails the query.
            EncoreError: During iteration, the query can't run, such as for a
                parameter of a type Postgres can't take.
        """
        return self._implicit.query(sql, *params)

    async def exec(self, sql: str, *params: Any) -> ExecResult:
        """Execute a statement and discard any returned rows.

        Args:
            sql: A SQL statement with positional placeholders such as $1 and $2.
            *params: Values bound to the placeholders in order.

        Returns:
            An ExecResult containing the affected-row count reported by
            Postgres. Any rows returned by the statement are discarded.

        Raises:
            DatabaseError: The database cannot be reached or fails the
                statement.
            EncoreError: The statement can't run, such as for a parameter of a
                type Postgres can't take.
        """
        return await self._implicit.exec(sql, *params)

    @property
    def connection_string(self) -> str:
        """The proxy connection string for connecting with another client.

        It connects read-write. A read reference's connects read-only: see
        DatabaseRef.connection_string.
        """
        return self._implicit.connection_string

    def begin(
        self,
        *,
        isolation: IsolationLevel | None = None,
        read_only: bool | None = None,
        deferrable: bool | None = None,
    ) -> _BeginTransaction:
        """Create an awaitable that begins a pooled transaction.

        Args:
            isolation: The transaction's isolation level. Defaults to None,
                the database's default (read_committed unless configured
                otherwise).
            read_only: Whether the transaction is READ ONLY (True) or READ
                WRITE (False). Defaults to None, the database's default.
            deferrable: Whether a serializable, read-only transaction waits
                until it can run without serialization failures. Defaults to
                None, the database's default (not deferrable).

        Returns:
            An awaitable that produces a Transaction, also usable as an async
            context manager. No transaction starts until the result is awaited
            or entered. A clean context exit commits. An exceptional exit rolls
            back. When awaiting directly, commit or roll back the transaction
            explicitly.

        Raises:
            ValueError: The isolation level is not one of IsolationLevel's.
            DatabaseError: When awaited or entered, the database cannot be
                reached or fails to begin the transaction.
        """
        return self._implicit.begin(
            isolation=isolation, read_only=read_only, deferrable=deferrable
        )

    def acquire(self) -> _AcquireConnection:
        """Create an awaitable that acquires a pooled connection.

        Returns:
            An awaitable that produces a Connection, also usable as an async
            context manager. No connection is acquired until the result is
            awaited or entered. Leaving the context closes the connection. When
            awaiting directly, close the connection explicitly after use.

        Raises:
            DatabaseError: When awaited or entered, the database cannot be
                reached.
        """
        return self._implicit.acquire()


class Connection(Queryable):
    """An acquired connection returned to its pool when closed or destroyed.

    Obtain a connection with Database.acquire() or DatabaseRef.acquire(). Close
    it explicitly or use it as an async context manager. Operations require an
    open connection with no other active operation, transaction, or row stream.
    Finish the transaction or close the stream before reusing the connection.
    """

    def __init__(self, impl: _native.PostgresHandle) -> None:
        """Wrap an acquired native connection.

        Args:
            impl: An acquired native connection handle. Application code should
                obtain a Connection by awaiting or entering acquire().
        """
        self._impl = impl
        super().__init__(_Queries(lambda: self._impl))

    def begin(
        self,
        *,
        isolation: IsolationLevel | None = None,
        read_only: bool | None = None,
        deferrable: bool | None = None,
    ) -> _BeginTransaction:
        """Create an awaitable that begins a transaction on this connection.

        A connection a read reference acquired begins read-only transactions
        whatever read_only says; read_only=False on one is refused.

        Args:
            isolation: The transaction's isolation level. Defaults to None,
                the database's default (read_committed unless configured
                otherwise).
            read_only: Whether the transaction is READ ONLY (True) or READ
                WRITE (False). Defaults to None, the database's default.
            deferrable: Whether a serializable, read-only transaction waits
                until it can run without serialization failures. Defaults to
                None, the database's default (not deferrable).

        Returns:
            An awaitable that produces a Transaction, also usable as an async
            context manager. The transaction exclusively borrows this connection
            until it finishes. A clean context exit commits. An exceptional exit
            rolls back. The connection stays acquired afterwards.

        Raises:
            ValueError: The isolation level is not one of IsolationLevel's.
            DatabaseError: When awaited or entered, the database fails to
                begin the transaction.
            EncoreError: When awaited or entered, the connection is busy or
                closed.
            TypeError: When awaited or entered, read_only is False on a
                connection a read reference acquired.
        """
        return _BeginTransaction(
            self._impl,
            _options(isolation=isolation, read_only=read_only, deferrable=deferrable),
        )

    async def close(self) -> None:
        """Return this connection to its pool.

        Repeated calls have no effect after the connection is closed. Close any
        active cursor and finish any transaction before closing the connection.

        """
        await self._impl.close()

    async def __aenter__(self) -> Connection:
        """Return this open connection for use in an async context."""
        if self._impl.is_closed():
            raise EncoreError("database handle is closed")
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        """Close the connection without suppressing an exception from the block.

        Args:
            exc_type: The exception type, or None on a clean exit.
            exc: The exception instance, or None on a clean exit.
            tb: The traceback, or None on a clean exit.

        """
        await self.close()


class Transaction(Queryable):
    """An open transaction that commits or rolls back on context exit.

    Obtain a transaction by awaiting or entering begin(). A clean context exit
    commits. An exceptional exit rolls back. Without a context manager, commit
    or roll back explicitly. Abandoned transactions are rolled back when their
    native handles are destroyed.

    Once commit or rollback starts, it consumes the handle even if Postgres
    reports an error. Operations require an open transaction with no other
    active operation or row stream. Close row streams before committing or
    rolling back.
    """

    def __init__(self, impl: _native.PostgresHandle) -> None:
        """Wrap an open native transaction.

        Args:
            impl: An open native transaction handle. Application code should
                obtain a Transaction by awaiting or entering begin().
        """
        self._impl = impl
        super().__init__(_Queries(lambda: self._impl))

    async def commit(self) -> None:
        """Commit the transaction and close its handle.

        Close active row streams before committing. Once completion starts, it
        continues if the awaiting task is cancelled, and a borrowed connection
        remains unavailable until completion finishes. A Postgres error still
        consumes the transaction handle.

        Raises:
            DatabaseError: The database fails to commit the transaction, such
                as for a serialization failure.
            EncoreError: The transaction is busy or already completed.
        """
        await self._impl.commit()

    async def rollback(self) -> None:
        """Roll back the transaction and close its handle.

        Close active row streams before rolling back. Once completion starts, it
        continues if the awaiting task is cancelled, and a borrowed connection
        remains unavailable until completion finishes. A Postgres error still
        consumes the transaction handle.

        Raises:
            DatabaseError: The database fails to roll back the transaction.
            EncoreError: The transaction is busy or already completed.
        """
        await self._impl.rollback()

    async def __aenter__(self) -> Transaction:
        """Return this open transaction for use in an async context."""
        if self._impl.is_closed():
            raise EncoreError("database handle is closed")
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        """Commit on a clean exit or roll back while an exception unwinds.

        An already completed transaction needs no further action. If rollback
        fails while handling an exception, the failure is logged and the
        original exception propagates.

        Args:
            exc_type: The exception type, or None on a clean exit.
            exc: The exception instance, or None on a clean exit.
            tb: The traceback, or None on a clean exit.

        Raises:
            DatabaseError: The database fails to commit on a clean exit.
        """
        if self._impl.is_closed():
            return
        if exc_type is None:
            await self.commit()
            return
        try:
            await self.rollback()
        except Exception:
            logger.warning(
                "rolling back the transaction failed while unwinding an error",
                exc_info=True,
            )


class _BeginTransaction:
    """An awaitable and async context manager that starts a transaction.

    No transaction starts until the result is awaited or entered.
    """

    def __init__(
        self, impl: _native.PostgresHandle, options: dict[str, Any] | None = None
    ) -> None:
        """Initialize the deferred transaction operation.

        Args:
            impl: A native database or acquired connection handle.
            options: The transaction options that are set, as the native
                begin's keyword arguments. Defaults to None, none set.
        """
        self._impl = impl
        self._options = options or {}
        self._tx: Transaction | None = None

    async def _begin(self) -> Transaction:
        """Return a transaction after beginning it on the native handle."""
        return Transaction(
            await self._impl.begin(source=active_ctx_bytes(), **self._options)
        )

    def __await__(self) -> Generator[Any, Any, Transaction]:
        """Return the iterator that drives transaction creation when awaited."""
        return self._begin().__await__()

    async def __aenter__(self) -> Transaction:
        """Return a new transaction for the async context."""
        self._tx = await self._begin()
        return self._tx

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        """Commit on a clean exit or roll back on an exceptional exit.

        Do nothing if the transaction has already finished. A rollback failure
        is logged without suppressing the exception from the block.

        Args:
            exc_type: The exception type, or None on a clean exit.
            exc: The exception instance, or None on a clean exit.
            tb: The traceback, or None on a clean exit.
        """
        if self._tx is not None:
            await self._tx.__aexit__(exc_type, exc, tb)


_ISOLATION_LEVELS = ("read_committed", "repeatable_read", "serializable")


def _options(
    *,
    isolation: str | None,
    read_only: bool | None,
    deferrable: bool | None,
) -> dict[str, Any]:
    """Return the transaction options that are set, checking the isolation level.

    Raises:
        ValueError: The isolation level is not one of IsolationLevel's.
    """
    if isolation is not None and isolation not in _ISOLATION_LEVELS:
        raise ValueError(
            f"unknown isolation level {isolation!r}: expected one of "
            + ", ".join(repr(level) for level in _ISOLATION_LEVELS)
        )
    options = {
        "isolation": isolation,
        "read_only": read_only,
        "deferrable": deferrable,
    }
    return {name: value for name, value in options.items() if value is not None}


class _AcquireConnection:
    """An awaitable and async context manager that acquires a connection.

    No connection is acquired until the result is awaited or entered.
    """

    def __init__(self, impl: _native.PostgresHandle) -> None:
        """Initialize the deferred connection acquisition.

        Args:
            impl: A native database handle whose pool supplies the connection.
        """
        self._impl = impl
        self._conn: Connection | None = None

    async def _acquire(self) -> Connection:
        """Return a connection after acquiring it from the native pool."""
        return Connection(await self._impl.acquire(source=active_ctx_bytes()))

    def __await__(self) -> Generator[Any, Any, Connection]:
        """Return the iterator that acquires the connection when awaited."""
        return self._acquire().__await__()

    async def __aenter__(self) -> Connection:
        """Return a newly acquired connection for the async context."""
        self._conn = await self._acquire()
        return self._conn

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        """Close the connection when the context exits.

        Args:
            exc_type: The exception type, or None on a clean exit.
            exc: The exception instance, or None on a clean exit.
            tb: The traceback, or None on a clean exit.
        """
        if self._conn is not None:
            await self._conn.__aexit__(exc_type, exc, tb)
