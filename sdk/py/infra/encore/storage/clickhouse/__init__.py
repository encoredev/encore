"""ClickHouse database declarations, access levels, and streaming queries.

Declare databases at module scope and run parameterized queries using
ClickHouse's server-side named parameters (``{name:Type}`` in SQL, with values
passed in a ``params`` mapping). Parameter values are never interpolated into
SQL strings.

Example::

    from encore.storage import clickhouse

    events = clickhouse.Database("events", migrations="./migrations")

    async def recent(user_id: int) -> list[clickhouse.Row]:
        return await events.query(
            "SELECT * FROM events WHERE user_id = {id:UInt64} LIMIT 10",
            {"id": user_id},
        ).all()

ClickHouse calls are independent HTTP requests without multi-statement
transactions, so temporary tables and ``SET`` statements do not persist across
calls. Pass per-query ``settings`` on each call instead.

Decoded row values map ClickHouse types to Python types:

- Integers -> ``int``, floats -> ``float``, decimals -> ``decimal.Decimal``
- Strings -> ``str`` (or ``bytes`` if not valid UTF-8)
- ``UUID`` -> ``uuid.UUID``
- ``Date`` / ``Date32`` -> ``datetime.date``
- ``DateTime`` / ``DateTime64`` -> timezone-aware ``datetime.datetime`` in the
  column's time zone (UTC if unspecified, microsecond precision)
- ``Time`` / ``Time64`` -> ``datetime.timedelta``
- ``IPv4`` / ``IPv6`` -> ``ipaddress.IPv4Address`` / ``IPv6Address``
- ``Enum`` -> ``str`` (variant name), ``Array`` -> ``list``, ``Tuple`` ->
  ``tuple``, ``Map`` -> ``dict``, ``JSON`` -> decoded JSON value, ``NULL`` ->
  ``None``

Query parameters and inserted rows accept the same types plus ``bool``,
``bytes``, and ``None``. Integers default to ``Int64`` (or the narrowest of
``UInt64``, ``Int128``, ``UInt128`` that fits), and naive ``datetime`` values
are treated as UTC. Wrap a value in :class:`Typed` when Python's type alone is
ambiguous—for example, ``Typed(payload, "JSON")`` sends a ``dict`` as JSON
rather than as a ``Map``.
"""

from __future__ import annotations

from collections.abc import AsyncGenerator, Callable, Iterable, Mapping
from dataclasses import dataclass
from enum import Enum
from types import TracebackType
from typing import Any, Literal

from ...internal.runtime import EncoreError, _native, runtime
from ...internal.testscope import Handle
from ...tracing._context import active_ctx_bytes

__all__ = [
    "Database",
    "DatabaseRef",
    "Cursor",
    "ExecResult",
    "Row",
    "Typed",
    "DatabaseError",
    "ErrorKind",
    "NoRowsError",
    "TooManyRowsError",
]

Row = dict[str, Any]
_Access = Literal["reader", "writer", "admin"]

#: Initial batch size fetched per query; doubles on each batch up to _MAX_BATCH
#: so first()/one() fetch few rows while large scans cross into Python rarely.
_FIRST_BATCH = 16
_MAX_BATCH = 1024


class ErrorKind(str, Enum):
    """Category of a ClickHouse operation failure."""

    SERVER = "server"
    """The ClickHouse server rejected or failed the request; see ``code`` and ``name``."""
    UNAVAILABLE = "unavailable"
    """The server could not be reached or the database is not configured."""
    CANCELED = "canceled"
    """The operation was canceled."""
    DECODE = "decode"
    """The server's response could not be decoded."""
    INVALID_ARGUMENT = "invalid_argument"
    """An invalid argument was supplied (for example, an unsupported parameter type)."""
    NO_ROWS = "no_rows"
    """``Cursor.one()`` matched no rows."""
    TOO_MANY_ROWS = "too_many_rows"
    """``Cursor.one()`` matched more than one row."""


class DatabaseError(EncoreError):
    """Error raised by ClickHouse queries, statements, and inserts.

    Example::

        try:
            await events.exec("INSERT INTO nope VALUES (1)")
        except clickhouse.DatabaseError as e:
            if e.name == "UNKNOWN_TABLE":
                ...
            raise

    Attributes:
        kind: The :class:`ErrorKind` classifying the failure.
        code: ClickHouse server exception code (for example, ``60``) for
            ``ErrorKind.SERVER``, or ``None`` otherwise.
        name: ClickHouse exception name (for example, ``"UNKNOWN_TABLE"``) when
            present in a ``SERVER`` error, or ``None`` otherwise.
    """

    kind: ErrorKind
    code: int | None
    name: str | None

    def __init__(
        self,
        message: str,
        *,
        kind: ErrorKind | str,
        code: int | None = None,
        name: str | None = None,
    ) -> None:
        """Initialize a ``DatabaseError`` (normally constructed by the runtime).

        Args:
            message: Error description returned by ``str()`` (for ``SERVER``
                errors, the server message such as
                ``"Code: 60. DB::Exception: Unknown table ..."``).
            kind: The failure category.
            code: Optional ClickHouse server exception code.
            name: Optional ClickHouse server exception name.
        """
        super().__init__(message)
        self.kind = ErrorKind(kind)
        self.code = code
        self.name = name


class NoRowsError(DatabaseError, LookupError):
    """Raised by ``Cursor.one()`` when a query returns no rows.

    Use ``first()`` when zero rows is expected. Subclasses both
    :class:`DatabaseError` (with ``kind=ErrorKind.NO_ROWS``) and
    ``LookupError``.
    """

    def __init__(self, message: str = "the query returned no rows") -> None:
        """Initialize a ``NoRowsError``.

        Args:
            message: Human-readable error message.
        """
        super().__init__(message, kind=ErrorKind.NO_ROWS)


class TooManyRowsError(DatabaseError):
    """Raised by ``Cursor.one()`` when a query returns more than one row."""

    def __init__(self, message: str = "the query returned more than one row") -> None:
        """Initialize a ``TooManyRowsError``.

        Args:
            message: Human-readable error message.
        """
        super().__init__(message, kind=ErrorKind.TOO_MANY_ROWS)


@dataclass(frozen=True)
class Typed:
    """Pairs a parameter or inserted value with an explicit ClickHouse type.

    Use ``Typed`` when the Python type alone does not determine how to encode a
    value:

    - ``"JSON"``: Serializes dicts, lists, and other JSON values with
      ``json.dumps`` (or sends ``str`` as-is), rather than encoding a dict as a
      ``Map``.
    - ``"DateTime"`` / ``"DateTime64(p)"``: Formats a ``datetime`` to whole
      seconds or ``p`` fractional digits (plain ``datetime`` includes 6
      fractional digits when non-zero, which ``DateTime`` rejects).
    - ``"Time"`` / ``"Time64(p)"``: Same precision formatting for
      ``timedelta``.
    - ``"Tuple(...)"``, ``"Array(T)"``, ``"Map(K, V)"``, ``"Nullable(T)"``:
      Converts nested elements according to their declared ClickHouse types
      (for example, sending a ``list`` as a ``Tuple``).
    - ``"UUID"``, ``"IPv4"``, ``"IPv6"``: Also accepts and parses ``str``.
    - ``"Decimal(P, S)"``: Also accepts ``int`` or ``str``.
    - ``"Float32"``: Rounds ``float`` to single precision.

    All other ClickHouse types encode the value using the default conversion.

    Example::

        await db.exec(
            "INSERT INTO docs VALUES ({id:UInt64}, {doc:JSON})",
            {"id": 1, "doc": Typed({"a": [1, 2]}, "JSON")},
        )

    Attributes:
        value: The Python value to encode.
        type: Target ClickHouse type name (for example, ``"JSON"`` or
            ``"DateTime64(3, 'UTC')"``).
    """

    value: Any
    type: str


@dataclass(frozen=True)
class ExecResult:
    """Execution statistics returned by ClickHouse for a statement or insert.

    Attributes:
        rows_written: Number of rows written.
        bytes_written: Uncompressed bytes written.
        rows_read: Number of rows read.
        query_id: Server query ID (as recorded in ``system.query_log``), or
            empty for an empty insert that sent no request.
    """

    rows_written: int
    bytes_written: int
    rows_read: int
    query_id: str


class Cursor:
    """Streaming query cursor consumed once via iteration, ``one()``, ``first()``, or ``all()``.

    Execution begins lazily when iteration advances or a helper method is
    awaited. Rows stream in as the server produces them. Each cursor can only
    be consumed once, even after an error or partial iteration.

    Closing a cursor early cancels a read-only query on the server: exhaust the
    cursor, call ``aclose()``, or use it as an async context manager (entering
    the context does not start the query). ``one()``, ``first()``, and
    ``all()`` close the cursor automatically.
    """

    def __init__(self, rows: AsyncGenerator[Row, None]) -> None:
        """Initialize a cursor wrapping a deferred row stream.

        Args:
            rows: Async generator that executes the query when advanced.
        """
        self._rows = rows
        self._consumed = False

    def _consume(self) -> AsyncGenerator[Row, None]:
        if self._consumed:
            raise EncoreError("query has already been consumed")
        self._consumed = True
        return self._rows

    def __aiter__(self) -> AsyncGenerator[Row, None]:
        """Return the row iterator and mark this cursor as consumed.

        Returns:
            An async iterator yielding dictionaries mapping column names to values.
        """
        return self._consume()

    async def one(self) -> Row:
        """Return the single row produced by the query and close the cursor.

        Use ``first()`` if zero rows is valid.

        Returns:
            A dictionary mapping column names to values.

        Raises:
            NoRowsError: If the query returns no rows.
            TooManyRowsError: If the query returns more than one row.
            DatabaseError: If the query fails.
        """
        rows = self._consume()
        try:
            found = None
            async for row in rows:
                if found is not None:
                    raise TooManyRowsError()
                found = row
            if found is None:
                raise NoRowsError()
            return found
        finally:
            await rows.aclose()

    async def first(self) -> Row | None:
        """Return the first row produced by the query, or ``None``, and close the cursor.

        Returns:
            A dictionary mapping column names to values, or ``None`` if no rows match.

        Raises:
            DatabaseError: If the query fails.
        """
        rows = self._consume()
        try:
            async for row in rows:
                return row
            return None
        finally:
            await rows.aclose()

    async def all(self) -> list[Row]:
        """Collect all remaining rows into a list and close the cursor.

        Returns:
            List of row dictionaries (empty if no rows match).

        Raises:
            DatabaseError: If the query fails.
        """
        rows = self._consume()
        try:
            return [row async for row in rows]
        finally:
            await rows.aclose()

    async def aclose(self) -> None:
        """Close the row stream and prevent further consumption.

        Closing an unstarted cursor executes nothing. Repeated calls are
        no-ops.
        """
        self._consumed = True
        await self._rows.aclose()

    async def __aenter__(self) -> Cursor:
        """Return this cursor without starting or consuming the query."""
        return self

    async def __aexit__(
        self,
        exc_type: type[BaseException] | None,
        exc: BaseException | None,
        tb: TracebackType | None,
    ) -> None:
        """Close the cursor without suppressing exceptions from the block.

        Args:
            exc_type: The exception type, or ``None`` on a clean exit.
            exc: The exception instance, or ``None`` on a clean exit.
            tb: The traceback, or ``None`` on a clean exit.
        """
        await self.aclose()


def _settings(settings: Mapping[str, Any] | None) -> list[tuple[str, str]] | None:
    """Format per-query ClickHouse settings as string pairs (encoding ``bool`` as ``1``/``0``)."""
    if not settings:
        return None
    out = []
    for name, value in settings.items():
        if isinstance(value, bool):
            value = 1 if value else 0
        out.append((name, str(value)))
    return out


async def _rows(
    get_handle: Callable[[], _native.ClickHouseDatabase],
    sql: str,
    params: Mapping[str, Any] | None,
    settings: Mapping[str, Any] | None,
    query_id: str | None,
) -> AsyncGenerator[Row, None]:
    """Stream rows from ClickHouse and close the native cursor when iteration ends.

    Raises:
        DatabaseError: If the query fails.
    """
    cursor = await get_handle().query(
        sql,
        params,
        _settings(settings),
        query_id,
        source=active_ctx_bytes(),
    )
    try:
        size = _FIRST_BATCH
        while (batch := await cursor.next_batch(size)) is not None:
            for row in batch:
                yield row
            size = min(size * 2, _MAX_BATCH)
    finally:
        await cursor.close()


class DatabaseRef:
    """Scoped ClickHouse database reference that can be passed to helper functions.

    Obtain a reference via ``Database.read()``, ``Database.write()``, or
    ``Database.admin()`` so Encore can infer the service's required
    permissions. Each access level authenticates as a distinct ClickHouse user:

    - ``read``: ``SELECT`` and ``SHOW`` only (writes are rejected).
    - ``write``: ``read`` plus ``INSERT``, ``ALTER UPDATE``, ``ALTER DELETE``,
      and lightweight ``DELETE``.
    - ``admin``: Full access including DDL, ``TRUNCATE``, ``OPTIMIZE``, and
      views.
    """

    def __init__(
        self,
        get_handle: Callable[[], _native.ClickHouseDatabase],
        *,
        access: _Access,
    ) -> None:
        """Initialize a reference without resolving its native handle.

        Application code should call ``Database.read()``, ``Database.write()``,
        or ``Database.admin()`` so Encore can discover required permissions.

        Args:
            get_handle: Factory returning the native handle for this access level.
            access: Access level (``"reader"``, ``"writer"``, or ``"admin"``).
        """
        self._get_handle = get_handle
        self._access = access

    @property
    def connection_string(self) -> str:
        """HTTP connection URL for connecting with an external ClickHouse client.

        Formatted as ``http[s]://user:password@host:port/database`` using the
        credentials for this reference's access level (compatible with
        ``clickhouse-connect`` and other HTTP clients).

        Raises:
            DatabaseError: If the database is not configured or has no user for
                this access level.
        """
        return self._get_handle().conn_string()

    def query(
        self,
        sql: str,
        params: Mapping[str, Any] | None = None,
        *,
        settings: Mapping[str, Any] | None = None,
        query_id: str | None = None,
    ) -> Cursor:
        """Create a lazy query cursor for streaming or fetching rows.

        Consume the cursor once with async iteration, ``one()``, ``first()``,
        or ``all()``. Nothing is sent until iteration begins or a helper is
        awaited.

        Example::

            rows = await db.read().query(
                "SELECT name, count() AS n FROM events"
                " WHERE ts >= {since:DateTime64(6)} GROUP BY name",
                {"since": since},
            ).all()

        Args:
            sql: SQL query using ``{name:Type}`` parameter placeholders.
            params: Mapping of parameter names to values.
            settings: Optional ClickHouse settings for this query only (for
                example, ``{"max_execution_time": 5}``). Booleans are sent as
                ``1`` or ``0``.
            query_id: Optional server query ID for ``system.query_log``. When
                ``None``, ClickHouse generates one automatically.

        Returns:
            A :class:`Cursor` yielding row dictionaries.

        Raises:
            DatabaseError: Raised during consumption if a parameter cannot be
                encoded, the server is unreachable, or the query fails.
        """
        return Cursor(_rows(self._get_handle, sql, params, settings, query_id))

    async def exec(
        self,
        sql: str,
        params: Mapping[str, Any] | None = None,
        *,
        settings: Mapping[str, Any] | None = None,
        query_id: str | None = None,
    ) -> ExecResult:
        """Execute a statement and discard any returned rows.

        Args:
            sql: SQL statement using ``{name:Type}`` parameter placeholders.
            params: Mapping of parameter names to values.
            settings: Optional ClickHouse settings for this statement only (for
                example, ``{"mutations_sync": 1}``). Booleans are sent as ``1``
                or ``0``.
            query_id: Optional server query ID. When ``None``, ClickHouse
                generates one automatically.

        Returns:
            An :class:`ExecResult` with server execution statistics.

        Raises:
            DatabaseError: If a parameter cannot be encoded, the server is
                unreachable, or the statement fails.
        """
        written, written_bytes, read, qid = await self._get_handle().exec(
            sql,
            params,
            _settings(settings),
            query_id,
            source=active_ctx_bytes(),
        )
        return ExecResult(written, written_bytes, read, qid)

    async def insert(
        self,
        table: str,
        rows: Iterable[Mapping[str, Any]],
        *,
        settings: Mapping[str, Any] | None = None,
    ) -> ExecResult:
        """Insert rows into ``table`` in a single request.

        Columns are inferred from the union of keys across ``rows`` in order of
        first appearance. Omitted keys receive their column ``DEFAULT`` (or
        type default); ``None`` sends ``NULL`` (which non-Nullable columns also
        treat as their default). Rows are serialized as ``JSONEachRow``, so
        arbitrary non-UTF-8 ``bytes`` are lossy—use ``exec()`` with a
        parameterized ``INSERT ... VALUES`` statement for raw binary data.

        Example::

            await db.insert(
                "events",
                [{"user_id": 1, "name": "signup", "ts": datetime.now(UTC)}],
            )

        Args:
            table: Target table name (``"table"`` or ``"database.table"``).
            rows: Iterable of row mappings from column names to values.
            settings: Optional ClickHouse settings for this insert only (for
                example, ``{"async_insert": 1}``). Booleans are sent as ``1``
                or ``0``.

        Returns:
            An :class:`ExecResult` with server statistics (empty ``rows`` sends
            no request and returns zero counts).

        Raises:
            DatabaseError: If a value cannot be encoded, the table name is
                invalid, the server is unreachable, or the insert fails.
        """
        written, written_bytes, read, qid = await self._get_handle().insert(
            table,
            rows,
            _settings(settings),
            source=active_ctx_bytes(),
        )
        return ExecResult(written, written_bytes, read, qid)


class Database(DatabaseRef):
    """Module-level ClickHouse database declaration.

    Direct ``query()``, ``exec()``, and ``insert()`` calls run with write
    access (inferred automatically by Encore). Use ``read()``, ``write()``, or
    ``admin()`` to obtain a scoped :class:`DatabaseRef` that can be passed to
    helper functions.
    """

    def __init__(
        self,
        name: str,
        /,
        *,
        migrations: str | None = None,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare a ClickHouse database at module scope.

        Encore discovers this declaration statically and provisions the
        database. Declaring it makes no network request.

        Args:
            name: Logical database name as a positional string literal so
                Encore's static analyzer can resolve it.
            migrations: Optional slash-separated path relative to the declaring
                file (for example, ``"./migrations"``) containing
                ``{n}_{description}.up.sql`` files. Must be a string literal or
                ``None``.
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).
        """
        self._name = name
        self._migrations = migrations
        # Under test, each test gets its own isolated instance.
        self._handle = Handle(
            lambda: runtime().clickhouse_database(name),
            lambda test: test._core().clickhouse_database(name),
            what=f"ClickHouse database {name!r}",
        )
        super().__init__(self._handle.get, access="writer")
        # Scoped native handles created lazily on first use.
        self._reader = Handle(lambda: self._at(_native.ClickHouseAccess.Read))
        self._admin = Handle(lambda: self._at(_native.ClickHouseAccess.Admin))

    def _at(self, access: _native.ClickHouseAccess) -> _native.ClickHouseDatabase:
        return self._handle.get().with_access(access)

    @classmethod
    def named(cls, name: str, /) -> Database:
        """Reference a ClickHouse database declared elsewhere without re-declaring it.

        Call at module scope. Configuration is owned by the original
        declaration.

        Args:
            name: Declared database name as a positional string literal.

        Returns:
            A :class:`Database` referencing the existing resource.
        """
        return cls(name)

    @property
    def name(self) -> str:
        """The declared name of the database."""
        return self._name

    def read(self) -> DatabaseRef:
        """Return a read-only reference for this service.

        Returns:
            A :class:`DatabaseRef` using the database's read-only user (writes
            are rejected).
        """
        return DatabaseRef(self._reader.get, access="reader")

    def write(self) -> DatabaseRef:
        """Return a read-write reference for this service.

        Returns:
            A :class:`DatabaseRef` using the database's write user.
        """
        return DatabaseRef(self._handle.get, access="writer")

    def admin(self) -> DatabaseRef:
        """Return an admin reference for this service.

        Returns:
            A :class:`DatabaseRef` using the database's admin user (permitted
            to run DDL and schema changes).
        """
        return DatabaseRef(self._admin.get, access="admin")
