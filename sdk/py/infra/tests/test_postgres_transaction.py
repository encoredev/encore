"""Tests for the transaction wrapper's state machine.

These drive `Transaction` and `_BeginTransaction` against a stub implementation
rather than a live database. The SDK runtime uses the configuration provided
by conftest.py. What they pin down is the part most likely to break: which of
commit/rollback runs, and when.
"""

from __future__ import annotations

import asyncio
from typing import cast

import pytest

from encore.internal.runtime import _native

from encore.storage.postgres import Transaction, _BeginTransaction


def handle(stub: object) -> _native.PostgresHandle:
    """Adapt a deliberately minimal native test double."""
    return cast(_native.PostgresHandle, stub)


class StubCursor:
    """Stands in for the native cursor.

    `batch` is the most rows one next_batch returns, as when rows arrive in
    pieces; None: all that are left.
    """

    def __init__(self, rows, batch=None):
        self.rows = list(rows)
        self.batch = batch
        self.closed = False
        self.reads = 0

    async def next_batch(self, max=None):
        self.reads += 1
        if not self.rows:
            return None
        n = min(x for x in (self.batch, max, len(self.rows)) if x is not None)
        out, self.rows = self.rows[:n], self.rows[n:]
        return out

    async def close(self):
        self.closed = True


class StubTx:
    """Stands in for the native `Transaction` pyclass, recording calls."""

    def __init__(
        self,
        *,
        commit_error: Exception | None = None,
        rollback_error: Exception | None = None,
    ) -> None:
        self.calls: list[str] = []
        self.closed = False
        self._commit_error = commit_error
        self._rollback_error = rollback_error

    async def commit(self) -> None:
        self.closed = True
        self.calls.append("commit")
        if self._commit_error is not None:
            raise self._commit_error

    async def rollback(self) -> None:
        self.closed = True
        self.calls.append("rollback")
        if self._rollback_error is not None:
            raise self._rollback_error

    def is_closed(self):
        return self.closed

    async def exec(self, sql, params, source=None):
        self.calls.append(f"exec:{sql}")
        return 1


class StubDatabase:
    """Stands in for the native `PostgresHandle` pyclass."""

    def __init__(self, tx: StubTx) -> None:
        self._tx = tx

    async def begin(self, source: bytes | None = None, **options) -> StubTx:
        self._tx.calls.append("begin")
        self.options = options
        return self._tx


@pytest.mark.asyncio
async def test_explicit_commit_inside_the_block_is_not_repeated():
    stub = StubTx()
    async with _BeginTransaction(handle(StubDatabase(stub))) as tx:
        await tx.commit()

    assert stub.calls.count("commit") == 1
    assert "rollback" not in stub.calls


@pytest.mark.asyncio
async def test_explicit_rollback_inside_the_block_suppresses_the_commit():
    stub = StubTx()
    async with _BeginTransaction(handle(StubDatabase(stub))) as tx:
        await tx.exec("INSERT INTO users (name) VALUES ($1)", "a")
        await tx.rollback()

    assert stub.calls.count("rollback") == 1
    assert "commit" not in stub.calls


@pytest.mark.asyncio
async def test_failing_commit_propagates_and_does_not_trigger_a_rollback():
    # The native handle is consumed even when COMMIT fails, so `__aexit__` must
    # not follow up with a rollback that would raise "transaction is closed" and
    # mask this error.
    stub = StubTx(commit_error=RuntimeError("deferred constraint violated"))
    with pytest.raises(RuntimeError, match="deferred constraint"):
        async with _BeginTransaction(handle(StubDatabase(stub))) as tx:
            await tx.exec("INSERT INTO users (name) VALUES ($1)", "a")

    assert "rollback" not in stub.calls


@pytest.mark.asyncio
async def test_failing_rollback_does_not_mask_the_original_error():
    stub = StubTx(rollback_error=RuntimeError("connection is broken"))
    with pytest.raises(ValueError, match="boom"):
        async with _BeginTransaction(handle(StubDatabase(stub))) as tx:
            await tx.exec("INSERT INTO users (name) VALUES ($1)", "a")
            raise ValueError("boom")

    assert stub.calls[-1] == "rollback"


async def test_begin_passes_only_the_options_that_are_set(monkeypatch):
    from encore.storage import postgres

    class Native(StubDatabase):
        def sql_database(self, name):
            return self

    native = Native(StubTx())
    monkeypatch.setattr(postgres, "runtime", lambda: native)
    db = postgres.Database("orders")
    async with db.begin():
        pass
    assert native.options == {}
    async with db.begin(isolation="serializable", read_only=True, deferrable=False):
        pass
    assert native.options == {
        "isolation": "serializable",
        "read_only": True,
        "deferrable": False,
    }


async def test_an_unknown_isolation_level_is_refused_before_beginning(monkeypatch):
    from encore.storage import postgres

    native = StubDatabase(StubTx())
    monkeypatch.setattr(postgres, "runtime", lambda: native)
    with pytest.raises(ValueError, match="'snapshot'"):
        postgres.Database("orders").begin(isolation="snapshot")  # ty: ignore[invalid-argument-type]
    assert native._tx.calls == []


async def test_query_streams_lazily_and_closes_on_early_exit():
    cursor = StubCursor([{"n": 1}, {"n": 2}], batch=1)

    class Native(StubTx):
        async def query(self, sql, params, source=None):
            assert sql == "SELECT $1"
            assert params == [7]
            self.calls.append("query")
            return cursor

    native = Native()
    rows = Transaction(handle(native)).query("SELECT $1", 7)
    assert native.calls == []
    assert await rows.__aiter__().__anext__() == {"n": 1}
    assert cursor.reads == 1
    await rows.aclose()
    assert cursor.closed
    assert cursor.reads == 1


async def test_query_one_rejects_multiple_rows_and_closes_cursor():
    from encore import EncoreError

    cursor = StubCursor([{"n": 1}, {"n": 2}, {"n": 3}], batch=1)

    class Native(StubTx):
        async def query(self, sql, params, source=None):
            return cursor

    with pytest.raises(EncoreError, match="more than one row"):
        await Transaction(handle(Native())).query("SELECT n").one()
    assert cursor.reads == 2
    assert cursor.closed


async def test_query_one_rejects_no_rows_and_closes_cursor():
    from encore import EncoreError

    cursor = StubCursor([])

    class Native(StubTx):
        async def query(self, sql, params, source=None):
            return cursor

    with pytest.raises(EncoreError, match="no rows"):
        await Transaction(handle(Native())).query("SELECT n").one()
    assert cursor.closed


async def test_query_first_reads_only_the_first_row_and_closes_cursor():
    cursor = StubCursor([{"n": 1}, {"n": 2}, {"n": 3}], batch=1)

    class Native(StubTx):
        async def query(self, sql, params, source=None):
            return cursor

    assert await Transaction(handle(Native())).query("SELECT n").first() == {"n": 1}
    assert cursor.reads == 1
    assert cursor.closed


async def test_query_rows_in_several_batches_come_out_whole_and_in_order():
    rows = [{"n": n} for n in range(5)]
    cursor = StubCursor(rows, batch=2)

    class Native(StubTx):
        async def query(self, sql, params, source=None):
            return cursor

    assert await Transaction(handle(Native())).query("SELECT n").all() == rows
    # 3 batches (2 + 2 + 1 rows), then the end.
    assert cursor.reads == 4
    assert cursor.closed


async def test_query_early_exit_in_the_middle_of_a_batch_closes_the_cursor():
    cursor = StubCursor([{"n": n} for n in range(5)])

    class Native(StubTx):
        async def query(self, sql, params, source=None):
            return cursor

    seen = []
    async with Transaction(handle(Native())).query("SELECT n") as rows:
        async for row in rows:
            seen.append(row)
            if len(seen) == 3:
                break
    assert seen == [{"n": 0}, {"n": 1}, {"n": 2}]
    assert cursor.closed


async def test_query_first_returns_none_for_no_rows_and_closes_cursor():
    cursor = StubCursor([])

    class Native(StubTx):
        async def query(self, sql, params, source=None):
            return cursor

    assert await Transaction(handle(Native())).query("SELECT n").first() is None
    assert cursor.closed


async def test_acquired_connection_context_returns_it_to_the_pool(monkeypatch):
    from encore.storage import postgres

    class Native(StubDatabase):
        def __init__(self):
            super().__init__(StubTx())
            self.closed = False

        async def acquire(self, source=None):
            return self

        async def close(self):
            self.closed = True

        def is_closed(self):
            return self.closed

        def sql_database(self, name):
            return self

        def with_access(self, access):
            return self

    native = Native()
    monkeypatch.setattr(postgres, "runtime", lambda: native)
    async with postgres.Database("orders").read().acquire() as conn:
        async with conn.begin() as tx:
            await tx.exec("INSERT INTO orders DEFAULT VALUES")
        assert not native.closed
    assert native.closed
    assert native._tx.calls[-1] == "commit"


async def test_read_handles_run_with_read_access(monkeypatch):
    from encore.storage import postgres

    class Native:
        def __init__(self, access=None):
            self.access = access
            self.handles = []

        def sql_database(self, name):
            return self

        def with_access(self, access):
            handle = Native(access)
            self.handles.append(handle)
            return handle

        def conn_string(self):
            return f"postgres://{self.access}"

    native = Native()
    monkeypatch.setattr(postgres, "runtime", lambda: native)
    db = postgres.Database("orders")
    for ref in (db.write(), db.admin()):
        assert ref.connection_string == "postgres://None"
    assert native.handles == []
    for _ in range(2):
        assert (
            db.read().connection_string == f"postgres://{_native.PostgresAccess.Read}"
        )
        assert (
            db.read(primary=True).connection_string
            == f"postgres://{_native.PostgresAccess.ReadPrimary}"
        )
    # Made once each.
    assert len(native.handles) == 2


@pytest.fixture
def query_result():
    cursor = StubCursor([{"n": 1}])

    class Native(StubTx):
        async def query(self, sql, params, source=None):
            self.calls.append("query")
            return cursor

    native = Native()
    return Transaction(handle(native)).query("SELECT n"), cursor, native


@pytest.mark.parametrize("first", ["one", "first", "all"])
@pytest.mark.parametrize("second", ["one", "first", "all"])
async def test_query_helpers_cannot_consume_twice(query_result, first, second):
    from encore import EncoreError

    query, cursor, native = query_result
    await getattr(query, first)()
    with pytest.raises(EncoreError, match="already been consumed"):
        await getattr(query, second)()
    with pytest.raises(EncoreError, match="already been consumed"):
        query.__aiter__()
    assert cursor.closed
    assert native.calls == ["query"]


@pytest.mark.parametrize("helper", ["one", "all"])
async def test_partial_iteration_prevents_helpers(query_result, helper):
    from encore import EncoreError

    query, cursor, native = query_result
    rows = query.__aiter__()
    assert await rows.__anext__() == {"n": 1}
    with pytest.raises(EncoreError, match="already been consumed"):
        await getattr(query, helper)()
    assert not cursor.closed
    await query.aclose()
    assert cursor.closed
    assert native.calls == ["query"]


async def test_query_cannot_start_a_second_iteration(query_result):
    from encore import EncoreError

    query, _, native = query_result
    rows = query.__aiter__()
    with pytest.raises(EncoreError, match="already been consumed"):
        query.__aiter__()
    assert [row async for row in rows] == [{"n": 1}]
    with pytest.raises(EncoreError, match="already been consumed"):
        await query.all()
    assert native.calls == ["query"]


async def test_closing_unstarted_query_prevents_execution(query_result):
    from encore import EncoreError

    query, _, native = query_result
    await query.aclose()
    with pytest.raises(EncoreError, match="already been consumed"):
        await query.all()
    assert native.calls == []


@pytest.mark.parametrize("helper", ["one", "all"])
@pytest.mark.parametrize("error", [RuntimeError, asyncio.CancelledError])
async def test_helper_failure_closes_cursor_and_prevents_reuse(
    query_result, helper, error
):
    from unittest.mock import AsyncMock
    from encore import EncoreError

    query, cursor, native = query_result
    cursor.next_batch = AsyncMock(side_effect=error("read failed"))
    with pytest.raises(error, match="read failed"):
        await getattr(query, helper)()
    assert cursor.closed
    with pytest.raises(EncoreError, match="already been consumed"):
        await query.all()
    assert native.calls == ["query"]


async def test_active_helper_prevents_another_consumer(query_result):
    from contextlib import AsyncExitStack
    from unittest.mock import AsyncMock

    from encore import EncoreError
    from postgres_test_support import cancel_task

    query, cursor, native = query_result
    reading = asyncio.Event()
    release = asyncio.Event()
    next_row = cursor.next_batch

    async def blocked_read():
        reading.set()
        await release.wait()
        return await next_row()

    cursor.next_batch = AsyncMock(side_effect=blocked_read)
    async with AsyncExitStack() as cleanup:
        pending = asyncio.create_task(query.all())
        cleanup.push_async_callback(cancel_task, pending)
        await asyncio.wait_for(reading.wait(), timeout=5)
        with pytest.raises(EncoreError, match="already been consumed"):
            await query.one()
        with pytest.raises(EncoreError, match="already been consumed"):
            query.__aiter__()
        release.set()
        assert await asyncio.wait_for(pending, timeout=5) == [{"n": 1}]
    assert cursor.closed
    assert native.calls == ["query"]


async def test_unused_query_context_closes_without_execution(query_result):
    from encore import EncoreError

    query, _, native = query_result
    async with query:
        assert native.calls == []
    assert native.calls == []
    with pytest.raises(EncoreError, match="already been consumed"):
        await query.all()


@pytest.mark.parametrize("helper", ["one", "all"])
async def test_query_context_allows_helpers(query_result, helper):
    query, cursor, native = query_result
    async with query:
        assert native.calls == []
        await getattr(query, helper)()
    assert cursor.closed
    assert native.calls == ["query"]
