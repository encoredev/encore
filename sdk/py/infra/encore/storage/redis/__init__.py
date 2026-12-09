"""Redis databases, handles, batches, and pooled connections.

Declare ``Database(name)`` at module scope, then call commands directly on its
command families or pass ``read()``/``write()`` handles to other functions::

    cache = redis.Database("cache")

    await cache.string.set("name:1", "ada")
    name = await cache.string.get[str]("name:1")

A pipeline sends multiple commands in one round trip; a transaction runs them
atomically. Queue commands through the same families and read their results
once the batch finishes::

    pipe = cache.pipeline()
    name = pipe.string.get[str]("name:1")
    hits = pipe.string.incr("hits")
    await pipe.execute()
    print(name.value, hits.value)

Blocking commands (``list.blpop``, ``sorted_set.bzpopmin``,
``stream.xread(..., block_ms=...)``) run on a dedicated connection so they do
not block other commands; they cannot be queued in a batch or run on an
acquired connection. Use ``command(name)`` to invoke Redis commands not exposed
by the typed families (validated against Redis's command table before sending).
"""

from __future__ import annotations

import builtins
from collections.abc import Awaitable, Callable, Mapping, Sequence
from typing import Any, TypeVar

from ...internal.testscope import Handle
from ...internal.runtime import EncoreError, _native, runtime
from . import generic as _generic
from . import string as _string
from . import bitmap as _bitmap
from . import hash as _hash
from . import json as _json
from . import list as _list
from . import set as _set
from . import sorted_set as _sorted_set
from . import geo as _geo
from . import stream as _stream
from . import hyperloglog as _hyperloglog
from . import pubsub as _pubsub

from ._batch import BatchError, Queue, Queued, _Batch
from ._errors import CommandRefused, ServerError
from ._values import RedisValue, Value
from .command import CommandInvocation
from .script import Invocation, Script
from .bitmap import Bitfield, BitfieldRo

__all__ = [
    "BatchError",
    "Bitfield",
    "BitfieldRo",
    "CommandInvocation",
    "CommandRefused",
    "Connection",
    "Database",
    "DatabaseRef",
    "Invocation",
    "Pipeline",
    "Queue",
    "Queued",
    "ReadOnlyDatabaseRef",
    "RedisValue",
    "Script",
    "ServerError",
    "Transaction",
    "Value",
    "WatchedTransaction",
]

T = TypeVar("T")

# A key changing this many times in a row under watch() is not contention
# another attempt will get past.
_WATCH_ATTEMPTS = 64


class ReadOnlyDatabaseRef:
    """A handle exposing read-only command interfaces."""

    def __init__(self, get_handle: Callable[[], _native.RedisDatabase]) -> None:
        """Initialize a handle that resolves its connection on first use.

        Args:
            get_handle: A factory returning the native database handle. Use
                Database.read() to obtain a read-only handle in application
                code.
        """
        self._handle = Handle(get_handle)

    @property
    def generic(self) -> _generic.ReadOnlyInterface:
        """Read-only generic key commands for this handle."""
        return _generic.ReadOnlyInterface(self._handle.get)

    @property
    def string(self) -> _string.ReadOnlyInterface:
        """Read-only string commands for this handle."""
        return _string.ReadOnlyInterface(self._handle.get)

    @property
    def bitmap(self) -> _bitmap.ReadOnlyInterface:
        """Read-only bitmap commands for this handle."""
        return _bitmap.ReadOnlyInterface(self._handle.get)

    @property
    def hash(self) -> _hash.ReadOnlyInterface:
        """Read-only hash commands for this handle."""
        return _hash.ReadOnlyInterface(self._handle.get)

    @property
    def json(self) -> _json.ReadOnlyInterface:
        """Read-only RedisJSON commands for this handle."""
        return _json.ReadOnlyInterface(self._handle.get)

    @property
    def list(self) -> _list.ReadOnlyInterface:
        """Read-only list commands for this handle."""
        return _list.ReadOnlyInterface(self._handle.get)

    @property
    def set(self) -> _set.ReadOnlyInterface:
        """Read-only set commands for this handle."""
        return _set.ReadOnlyInterface(self._handle.get)

    @property
    def sorted_set(self) -> _sorted_set.ReadOnlyInterface:
        """Read-only sorted-set commands for this handle."""
        return _sorted_set.ReadOnlyInterface(self._handle.get)

    @property
    def geo(self) -> _geo.ReadOnlyInterface:
        """Read-only geospatial commands for this handle."""
        return _geo.ReadOnlyInterface(self._handle.get)

    @property
    def stream(self) -> _stream.ReadOnlyInterface:
        """Read-only stream commands for this handle."""
        return _stream.ReadOnlyInterface(self._handle.get)

    @property
    def hyperloglog(self) -> _hyperloglog.ReadOnlyInterface:
        """Read-only HyperLogLog commands for this handle."""
        return _hyperloglog.ReadOnlyInterface(self._handle.get)

    @property
    def pubsub(self) -> _pubsub.ReadOnlyInterface:
        """Read-only Redis channel commands for this handle."""
        return _pubsub.ReadOnlyInterface(self._handle.get)

    def script(self, script: Script, /) -> Invocation:
        """Build an invocation of a read-only Lua script (``read_only=True``)."""
        return Invocation(self._handle.get, script, read_only_handle=True)

    def command(self, name: str, /) -> CommandInvocation:
        """Build a raw Redis command by name (must be a string literal).

        Only read-only commands are permitted on a read-only handle; see
        :meth:`DatabaseRef.command`.
        """
        return CommandInvocation(self._handle.get, name)


class DatabaseRef(ReadOnlyDatabaseRef):
    """A handle exposing read and write command interfaces."""

    @property
    def connection_string(self) -> str:
        """The direct Redis server URL, including connection credentials.

        External clients using this URL do not apply Encore key prefixes.

        Raises:
            EncoreError: If the database connection cannot be initialized.
        """
        return self._handle.get().connection_string()

    @property
    def generic(self) -> _generic.Interface:
        """Read-write generic key commands for this handle."""
        return _generic.Interface(self._handle.get)

    @property
    def string(self) -> _string.Interface:
        """Read-write string commands for this handle."""
        return _string.Interface(self._handle.get)

    @property
    def bitmap(self) -> _bitmap.Interface:
        """Read-write bitmap commands for this handle."""
        return _bitmap.Interface(self._handle.get)

    @property
    def hash(self) -> _hash.Interface:
        """Read-write hash commands for this handle."""
        return _hash.Interface(self._handle.get)

    @property
    def json(self) -> _json.Interface:
        """Read-write RedisJSON commands for this handle."""
        return _json.Interface(self._handle.get)

    @property
    def list(self) -> _list.Interface:
        """Read-write list commands for this handle."""
        return _list.Interface(self._handle.get)

    @property
    def set(self) -> _set.Interface:
        """Read-write set commands for this handle."""
        return _set.Interface(self._handle.get)

    @property
    def sorted_set(self) -> _sorted_set.Interface:
        """Read-write sorted-set commands for this handle."""
        return _sorted_set.Interface(self._handle.get)

    @property
    def geo(self) -> _geo.Interface:
        """Read-write geospatial commands for this handle."""
        return _geo.Interface(self._handle.get)

    @property
    def stream(self) -> _stream.Interface:
        """Read-write stream commands for this handle."""
        return _stream.Interface(self._handle.get)

    @property
    def hyperloglog(self) -> _hyperloglog.Interface:
        """Read-write HyperLogLog commands for this handle."""
        return _hyperloglog.Interface(self._handle.get)

    @property
    def pubsub(self) -> _pubsub.Interface:
        """Read-write Redis channel commands for this handle."""
        return _pubsub.Interface(self._handle.get)

    def pipeline(self) -> Pipeline:
        """Return a pipeline that sends queued commands in a single round trip.

        Pipelines are not atomic: commands from other clients may interleave,
        and one failing command does not stop the rest. Nothing is sent until
        :meth:`Pipeline.execute` is called.
        """
        return Pipeline(self._handle.get().batch())

    def transaction(self) -> Transaction:
        """Return a ``MULTI``/``EXEC`` transaction that runs queued commands atomically.

        Nothing is sent until :meth:`Transaction.execute` is called, so a
        transaction is never held open across an ``await``.
        """
        return Transaction(self._handle.get().batch())

    def acquire(self) -> _AcquireConnection:
        """Acquire a dedicated connection from the pool.

        Use this for operations that must share a single connection, such as
        ``WATCH`` followed by a conditional transaction. Either ``await`` the
        returned object and call ``close()``, or use it as an async context
        manager::

            async with cache.acquire() as conn:
                await conn.watch("balance")
                ...
        """
        return _AcquireConnection(self._handle.get)

    async def watch(
        self,
        keys: Sequence[str],
        body: Callable[[Connection, WatchedTransaction], Awaitable[T]],
    ) -> T:
        """Run ``body`` as an optimistic transaction watching ``keys``.

        Calls ``body(conn, tx)`` to read current state via ``conn`` and queue
        writes on ``tx``. If any watched key changes before ``tx`` executes,
        ``body`` is retried automatically.

        Raises:
            EncoreError: If watched keys keep changing after 64 attempts.
        """
        async with self.acquire() as conn:
            for _ in range(_WATCH_ATTEMPTS):
                await conn.watch(*keys)
                tx = conn.transaction()
                out = await body(conn, tx)
                if await tx.execute() is not None:
                    return out
        raise EncoreError(
            f"watched keys kept changing: gave up after {_WATCH_ATTEMPTS} attempts"
        )

    def script(self, script: Script, /) -> Invocation:
        """Build an invocation of ``script``; pass keys/args, then call ``invoke()``."""
        return Invocation(self._handle.get, script)

    def command(self, name: str, /) -> CommandInvocation:
        """Build a raw Redis command by name (must be a string literal).

        Supply arguments in order, marking keys with ``key()``, then call
        ``invoke()``::

            freq = await cache.command("OBJECT").arg("FREQ").key("hot").invoke()

        Encore inspects the command name statically to grant required access.
        Before sending, the runtime validates the command against Redis's
        command table and raises :class:`CommandRefused` if a key argument was
        not passed via ``key()`` (which applies Encore's key prefix) or if the
        command breaks database isolation, mutates shared connection state, or
        has a dedicated SDK API (such as ``MULTI``, ``SUBSCRIBE``, ``EVAL``,
        ``SCAN``, or ``FLUSHALL``). Unknown commands (such as Redis modules)
        are sent with keys prefixed as marked.
        """
        return CommandInvocation(self._handle.get, name)


class _AcquireConnection:
    """Awaitable and async context manager returned by :meth:`DatabaseRef.acquire`."""

    def __init__(self, get_handle: Callable[[], _native.RedisDatabase]) -> None:
        self._get_handle = get_handle
        self._conn: Connection | None = None

    async def _acquire(self) -> Connection:
        from ...tracing._context import active_ctx_bytes

        native = await self._get_handle().acquire(source=active_ctx_bytes())
        return Connection(native)

    def __await__(self) -> Any:
        return self._acquire().__await__()

    async def __aenter__(self) -> Connection:
        self._conn = await self._acquire()
        return self._conn

    async def __aexit__(self, *exc: object) -> None:
        if self._conn is not None:
            await self._conn.close()


class Connection(DatabaseRef):
    """A dedicated Redis connection acquired from the pool via :meth:`DatabaseRef.acquire`.

    Commands run sequentially on this connection. Release it with
    :meth:`close` or by exiting the ``async with`` block; any watched keys are
    unwatched automatically before returning to the pool.
    """

    def __init__(self, native: _native.RedisDatabase) -> None:
        """Wrap a native handle holding an acquired pooled connection."""
        super().__init__(lambda: native)
        self._native = native

    async def watch(self, *keys: str) -> None:  # ty: ignore[invalid-method-override]
        """Watch ``keys`` so the next transaction on this connection aborts if any key changes."""
        from ...tracing._context import active_ctx_bytes

        await self._native.watch([*keys], source=active_ctx_bytes())

    async def unwatch(self) -> None:
        """Clear all watched keys on this connection."""
        from ...tracing._context import active_ctx_bytes

        await self._native.unwatch(source=active_ctx_bytes())

    def transaction(self) -> WatchedTransaction:  # ty: ignore[invalid-method-override]
        """Return a transaction on this connection guarded by any watched keys."""
        return WatchedTransaction(self._native.batch())

    def pipeline(self) -> Pipeline:
        """Return a pipeline that sends queued commands in one round trip on this connection."""
        return Pipeline(self._native.batch())

    def acquire(self) -> _AcquireConnection:
        """Raise ``TypeError``; connections must be acquired from a database handle."""
        raise TypeError(
            "cannot acquire a connection from another connection; call acquire() on the database instead"
        )

    async def close(self) -> None:
        """Return the connection to its pool."""
        await self._native.release()

    async def __aenter__(self) -> Connection:
        """Return the connection for use in an ``async with`` block."""
        return self

    async def __aexit__(self, *exc: object) -> None:
        """Return the connection to its pool."""
        await self.close()


class Pipeline(_Batch):
    """A batch of commands sent in one round trip, created by :meth:`DatabaseRef.pipeline`.

    Pipelines are not atomic. Queue commands through the command families just
    as on a database; each returns a :class:`Queued` placeholder populated once
    :meth:`execute` completes.
    """

    @property
    def generic(self) -> Queue[_generic.Interface]:
        """Queued generic key commands."""
        return Queue(_generic.Interface(self._get_handle), self)

    @property
    def string(self) -> Queue[_string.Interface]:
        """Queued string commands."""
        return Queue(_string.Interface(self._get_handle), self)

    @property
    def bitmap(self) -> Queue[_bitmap.Interface]:
        """Queued bitmap commands."""
        return Queue(_bitmap.Interface(self._get_handle), self)

    @property
    def hash(self) -> Queue[_hash.Interface]:
        """Queued hash commands."""
        return Queue(_hash.Interface(self._get_handle), self)

    @property
    def json(self) -> Queue[_json.Interface]:
        """Queued RedisJSON commands."""
        return Queue(_json.Interface(self._get_handle), self)

    @property
    def list(self) -> Queue[_list.Interface]:
        """Queued list commands."""
        return Queue(_list.Interface(self._get_handle), self)

    @property
    def set(self) -> Queue[_set.Interface]:
        """Queued set commands."""
        return Queue(_set.Interface(self._get_handle), self)

    @property
    def sorted_set(self) -> Queue[_sorted_set.Interface]:
        """Queued sorted-set commands."""
        return Queue(_sorted_set.Interface(self._get_handle), self)

    @property
    def geo(self) -> Queue[_geo.Interface]:
        """Queued geospatial commands."""
        return Queue(_geo.Interface(self._get_handle), self)

    @property
    def stream(self) -> Queue[_stream.Interface]:
        """Queued stream commands."""
        return Queue(_stream.Interface(self._get_handle), self)

    @property
    def hyperloglog(self) -> Queue[_hyperloglog.Interface]:
        """Queued HyperLogLog commands."""
        return Queue(_hyperloglog.Interface(self._get_handle), self)

    @property
    def pubsub(self) -> Queue[_pubsub.Interface]:
        """Queued Redis channel commands (``publish``)."""
        return Queue(_pubsub.Interface(self._get_handle), self)

    def script(self, script: Script, /) -> Invocation:
        """Build a queued invocation of ``script``; add keys/args, then call ``queue()``."""
        return Invocation(self._get_handle, script, queued=self._queue)

    def command(self, name: str, /) -> CommandInvocation:
        """Build a queued raw Redis command; add arguments, then call ``queue()``.

        See :meth:`DatabaseRef.command` for validation rules.
        """
        return CommandInvocation(self._get_handle, name, queued=self._queue)

    # builtins.list: in the class body, list is the list family.
    async def execute(self) -> builtins.list[Any]:
        """Send all queued commands, clear the batch, and return their results in order.

        Raises:
            BatchError: If one or more commands failed. ``BatchError.results``
                contains all results (with exceptions in place of failed
                commands), and reading a failed :class:`Queued` raises its
                exception.
        """
        results = await self._run(False)
        return results or []


class Transaction(Pipeline):
    """A ``MULTI``/``EXEC`` transaction created by :meth:`DatabaseRef.transaction`.

    Queued commands execute atomically without interleaving other clients.
    A runtime error in one command does not roll back earlier or later commands
    (Redis does not support rollback).
    """

    async def execute(self) -> list[Any]:
        """Execute all queued commands as a single transaction and return their results."""
        results = await self._run(True)
        return results or []

    def discard(self) -> None:
        """Abandon all queued commands without sending anything to Redis."""
        for queued in self._queued:
            queued._abandon()
        self._queued = []


class WatchedTransaction(Pipeline):
    """A transaction on a :class:`Connection`, created by :meth:`Connection.transaction`.

    Aborts without running any commands if any watched key on the connection
    changed before execution.
    """

    async def execute(self) -> list[Any] | None:  # ty: ignore[invalid-method-override]
        """Execute queued commands as a transaction, or return ``None`` if a watched key changed.

        In both cases, all watches on the connection are cleared afterwards.
        """
        return await self._run(True)


class Database(DatabaseRef):
    """A named Redis database with read and write command interfaces.

    Declare the database at module scope so Encore can discover it. Connections
    are resolved lazily when a command is executed.
    """

    def __init__(
        self,
        name: str,
        /,
        *,
        persistent: bool = False,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare a Redis database resource.

        ``name`` and all configuration arguments must be literals so Encore's
        static analyzer can read them.

        Args:
            name: The database's logical name in the Encore application.
            persistent: Whether data must survive restarts and never be evicted.
                When ``False`` (the default), the database acts as a cache:
                data may be lost on restart and least-recently-used keys are
                evicted when memory is full.
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).
        """
        self._name = name
        self._persistent = persistent
        super().__init__(lambda: runtime().redis_database(name))
        # Under test, each test's instance of it.
        self._handle = Handle(
            lambda: runtime().redis_database(name),
            lambda test: test._core().redis_database(name),
            what=f"Redis database {name!r}",
        )

    @classmethod
    def named(cls, name: str, /) -> Database:
        """Reference an existing database by name.

        To declare a new database, use ``Database(name)`` instead.

        ``name`` must be a string literal so Encore can resolve it statically.
        Configuration (such as ``persistent`` or ``tags``) is set where the
        database is declared.
        """
        return cls(name)

    def write(self) -> DatabaseRef:
        """Return a handle granting read-write access to this database."""
        return DatabaseRef(lambda: self._handle.get().write())

    def read(self, primary: bool = False) -> ReadOnlyDatabaseRef:
        """Return a read-only handle to this database.

        Reads from a read replica when the database has a read-only connection
        pool configured, and from the primary server otherwise. Write commands
        are always rejected before being sent.

        Args:
            primary: Whether to read from the primary server even when read
                replicas are available.

        Returns:
            A lazy handle exposing only read-only command interfaces.
        """
        return ReadOnlyDatabaseRef(lambda: self._handle.get().read(primary=primary))
