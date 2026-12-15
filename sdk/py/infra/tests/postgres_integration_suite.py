"""Real-runtime Postgres tests, collected explicitly in a dedicated process."""

import asyncio
import gc
from contextlib import AsyncExitStack, ExitStack
from collections.abc import AsyncGenerator, Awaitable
from datetime import date, datetime, time, timedelta, timezone
from decimal import Decimal
from typing import TypeVar
from zoneinfo import ZoneInfo

import pytest
from hypothesis import given, settings, strategies as st
from hypothesis.stateful import RuleBasedStateMachine, invariant, precondition, rule

from encore import EncoreError
from encore.storage.postgres import (
    DatabaseError,
    ErrorCode,
    Interval,
    NoRowsError,
    Row,
    TooManyRowsError,
    Transaction,
)

from postgres_test_support import database, LockBarrier, cancel_task, rollback_if_open


T = TypeVar("T")


@pytest.fixture
async def db_state():
    async with database() as state:
        yield state


async def expect_error(operation, message):
    with pytest.raises(EncoreError, match=message):
        await operation


# Restrict text to values supported by Postgres UTF-8 text, excluding NUL.
values = st.text(
    st.characters(exclude_categories=("Cs",), exclude_characters="\0"), max_size=80
)


@settings(max_examples=30, deadline=None, derandomize=True)
@given(st.lists(st.one_of(st.none(), values), max_size=15))
async def test_parameter_round_trip_and_counts(items):
    async with database() as (db, schema):
        for index, value in enumerate(items):
            result = await db.exec(
                f"INSERT INTO {schema}.items VALUES ($1, $2)", index, value
            )
            assert result.rows_affected == 1
        rows = await db.query(f"SELECT value FROM {schema}.items ORDER BY id").all()
        assert [row["value"] for row in rows] == items
        result = await db.exec(f"DELETE FROM {schema}.items")
        assert result.rows_affected == len(items)


async def test_query_one_rejects_no_rows(db_state):
    db, schema = db_state
    with pytest.raises(NoRowsError, match="no rows") as caught:
        await db.query(f"SELECT * FROM {schema}.items").one()
    assert isinstance(caught.value, EncoreError)
    assert isinstance(caught.value, LookupError)


async def test_query_first_returns_none_for_no_rows(db_state):
    db, schema = db_state
    assert await db.query(f"SELECT * FROM {schema}.items").first() is None


async def test_query_first_returns_the_first_row(db_state):
    db, schema = db_state
    await db.exec(f"INSERT INTO {schema}.items VALUES (1, 'one'), (2, 'two')")
    assert await db.query(f"SELECT value FROM {schema}.items ORDER BY id").first() == {
        "value": "one"
    }


@settings(max_examples=30, deadline=None, derandomize=True)
@given(st.one_of(st.none(), values))
async def test_query_one_returns_one_row(value):
    async with database() as (db, schema):
        await db.exec(f"INSERT INTO {schema}.items VALUES (1, $1)", value)
        assert await db.query(f"SELECT value FROM {schema}.items").one() == {
            "value": value
        }


async def test_query_one_rejects_multiple_rows(db_state):
    db, schema = db_state
    await db.exec(f"INSERT INTO {schema}.items VALUES (1, 'one'), (2, 'two')")
    with pytest.raises(TooManyRowsError, match="more than one row") as caught:
        await db.query(f"SELECT * FROM {schema}.items").one()
    assert isinstance(caught.value, EncoreError)


async def test_unique_violation_is_a_database_error(db_state):
    db, schema = db_state
    await db.exec(f"INSERT INTO {schema}.items VALUES (1, 'one')")
    with pytest.raises(DatabaseError) as caught:
        await db.exec(f"INSERT INTO {schema}.items VALUES (1, 'again')")
    err = caught.value
    assert isinstance(err, EncoreError)
    assert err.code is ErrorCode.UNIQUE_VIOLATION
    assert err.sql_state == "23505"
    assert err.severity == "ERROR"
    assert err.message == 'duplicate key value violates unique constraint "items_pkey"'
    assert err.detail == "Key (id)=(1) already exists."
    assert err.hint is None
    assert err.schema_name == schema
    assert err.table_name == "items"
    assert err.constraint_name == "items_pkey"
    assert str(err) == (
        'ERROR: duplicate key value violates unique constraint "items_pkey" '
        "(Code unique_violation: SQLSTATE 23505)"
    )


async def test_failed_query_in_a_stream_is_a_database_error(db_state):
    db, _ = db_state
    with pytest.raises(DatabaseError) as caught:
        await db.query("SELECT 1 / 0 AS n").all()
    assert caught.value.code is ErrorCode.OTHER
    assert caught.value.sql_state == "22012"


async def test_stream_yields_ready_rows_before_a_later_error(db_state):
    db, _ = db_state
    async with db.write().acquire() as conn:
        seen = []
        with pytest.raises(DatabaseError) as caught:
            async for row in conn.query(
                "SELECT i, 1 / (i - 514) FROM generate_series(1, 600) AS i"
            ):
                seen.append(row["i"])
        assert caught.value.sql_state == "22012"
        assert seen == list(range(1, 514))
        rows = await conn.query("SELECT i FROM generate_series(1, 1000) AS i").all()
        assert [row["i"] for row in rows] == list(range(1, 1001))


# Row 3000 fails to decode (an infinite timestamp) or to become a Python object
# (an interval beyond timedelta). Callers see all 2,999 rows before it first,
# even when they share a batch with it.
@pytest.mark.parametrize(
    ("bad", "good", "error", "message"),
    [
        (
            "'infinity'::timestamp",
            "'2026-01-02'::timestamp",
            EncoreError,
            "parse column v",
        ),
        (
            "'170000000 years'::interval",
            "'1 day'::interval",
            OverflowError,
            "cast it to text",
        ),
    ],
)
async def test_stream_yields_rows_before_a_conversion_error(
    db_state, bad, good, error, message
):
    db, _ = db_state
    async with db.write().acquire() as conn:
        got = []
        with pytest.raises(error, match=message):
            async for row in conn.query(
                f"SELECT x, CASE WHEN x = 3000 THEN {bad} ELSE {good} END AS v"
                " FROM generate_series(1, 5000) AS x"
            ):
                got.append(row["x"])
        assert got == list(range(1, 3000))
        # The same connection is free again.
        assert await conn.query("SELECT 1 AS id").one() == {"id": 1}


async def test_a_callers_mistake_is_not_a_database_error(db_state):
    db, _ = db_state
    with pytest.raises(EncoreError, match="parameters") as caught:
        await db.query("SELECT $1::int AS n").one()
    assert not isinstance(caught.value, DatabaseError)


async def test_rows_use_native_types(db_state):
    db, _ = db_state
    row = await db.query(
        """SELECT
            7.00::numeric(10,2) AS price,
            0.10::numeric AS small,
            -12345678901234567890.123456789::numeric AS large,
            'NaN'::numeric AS nan,
            'Infinity'::numeric AS inf,
            '-Infinity'::numeric AS neg_inf,
            '2026-10-25 18:30:01.00025+02'::timestamptz AS at,
            '2026-10-25 18:30:01.00025'::timestamp AS wall,
            '2026-10-25'::date AS day,
            '18:30:01.00025'::time AS clock,
            ARRAY[1.50, 2.25]::numeric[] AS prices,
            ARRAY['2026-10-25'::date, NULL] AS days,
            ARRAY['2026-10-25 18:30:00'::timestamp] AS walls"""
    ).one()

    assert type(row["price"]) is Decimal
    assert str(row["price"]) == "7.00"
    assert str(row["small"]) == "0.10"
    assert row["large"] == Decimal("-12345678901234567890.123456789")
    assert row["nan"].is_nan()
    assert row["inf"] == Decimal("Infinity")
    assert row["neg_inf"] == Decimal("-Infinity")

    at = row["at"]
    assert at == datetime(2026, 10, 25, 16, 30, 1, 250, tzinfo=timezone.utc)
    assert at.utcoffset() == timedelta(0)
    assert row["wall"] == datetime(2026, 10, 25, 18, 30, 1, 250)
    assert row["wall"].tzinfo is None
    assert type(row["day"]) is date
    assert row["day"] == date(2026, 10, 25)
    assert row["clock"] == time(18, 30, 1, 250)

    assert [str(p) for p in row["prices"]] == ["1.50", "2.25"]
    assert row["days"] == [date(2026, 10, 25), None]
    assert row["walls"] == [datetime(2026, 10, 25, 18, 30)]


async def test_native_types_round_trip_as_parameters(db_state):
    db, schema = db_state
    await db.exec(
        f"""CREATE TABLE {schema}.typed (
            price numeric(10,2), amount numeric, at timestamptz, wall timestamp,
            day date, clock time, prices numeric[], days date[], ats timestamptz[]
        )"""
    )
    stockholm = datetime(2026, 7, 1, 12, 0, tzinfo=ZoneInfo("Europe/Stockholm"))
    values = {
        "price": Decimal("7.00"),
        "amount": Decimal("-0.000123"),
        "at": stockholm,
        "wall": datetime(2026, 10, 25, 18, 30, 1, 250),
        "day": date(2026, 10, 25),
        "clock": time(18, 30, 1, 250),
        "prices": [Decimal("1.50"), None, Decimal("NaN")],
        "days": [date(2026, 1, 1), date(2026, 12, 31)],
        "ats": [datetime(2026, 1, 1, tzinfo=timezone(timedelta(hours=-5)))],
    }
    await db.exec(
        f"INSERT INTO {schema}.typed VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        *values.values(),
    )
    row = await db.query(f"SELECT * FROM {schema}.typed").one()

    assert str(row["price"]) == "7.00"
    assert str(row["amount"]) == "-0.000123"
    assert row["at"] == stockholm
    assert row["at"].utcoffset() == timedelta(0)
    assert row["wall"] == values["wall"]
    assert row["day"] == values["day"]
    assert row["clock"] == values["clock"]
    assert [str(p) for p in row["prices"]] == ["1.50", "None", "NaN"]
    assert row["days"] == values["days"]
    assert row["ats"] == values["ats"]

    # A naive datetime in a timestamptz column is taken as UTC.
    await db.exec(f"UPDATE {schema}.typed SET at = $1", datetime(2026, 10, 25, 12))
    row = await db.query(f"SELECT at FROM {schema}.typed").one()
    assert row["at"] == datetime(2026, 10, 25, 12, tzinfo=timezone.utc)


@pytest.mark.parametrize(
    "text",
    ["7.00", "0.10", "0", "-1.5", "123456789012345678901234567890.0001", "NaN"]
    + ["Infinity", "-Infinity", "1E+3", "1.50E-7"],
)
async def test_decimal_parameters_keep_value_and_scale(db_state, text):
    db, _ = db_state
    sent = Decimal(text)
    got = (await db.query("SELECT $1::numeric AS n", sent).one())["n"]
    assert type(got) is Decimal
    if sent.is_nan():
        assert got.is_nan()
        return
    assert got == sent
    if sent.is_finite():
        # Postgres has no negative scale, so 1E+3 comes back as 1000.
        assert got.as_tuple().exponent == min(sent.as_tuple().exponent, 0)


async def test_time_with_tzinfo_is_rejected(db_state):
    db, _ = db_state
    with pytest.raises(EncoreError, match="tzinfo"):
        await db.query("SELECT $1::time", time(12, tzinfo=timezone.utc)).one()


async def test_int8_keeps_its_edge_values(db_state):
    db, _ = db_state
    big, small = 2**63 - 1, -(2**63)
    row = await db.query(
        "SELECT $1::int8 AS big, $2::int8 AS small, $3::int8[] AS both",
        big,
        small,
        [big, small],
    ).one()
    assert row == {"big": big, "small": small, "both": [big, small]}


async def test_intervals_round_trip(db_state):
    db, _ = db_state
    row = await db.query(
        """SELECT
            '1 year 2 mons 3 days 04:05:06.5'::interval AS literal,
            $1::interval AS delta, $1::interval::text AS delta_text,
            $2::interval AS negative, $2::interval::text AS negative_text,
            $3::interval::text AS exact, $4::interval AS iso, $5::interval AS pg,
            $6::interval[] AS deltas, $7::interval[] AS texts, NULL::interval AS nothing""",
        timedelta(days=1, hours=2),
        timedelta(microseconds=-1),
        Interval(months=-1, days=40, microseconds=-3_600_000_000),
        "P1DT2H",
        "-1 days +02:00:00",
        [timedelta(hours=1), None],
        ["2 hours", None],
    ).one()
    # A month counts as 30 days.
    assert row["literal"] == timedelta(
        days=14 * 30 + 3, hours=4, minutes=5, seconds=6.5
    )
    assert row["delta"] == timedelta(days=1, hours=2)
    assert row["delta_text"] == "1 day 02:00:00"
    # As asyncpg binds it: timedelta's own days, and the rest of the day.
    assert row["negative"] == timedelta(microseconds=-1)
    assert row["negative_text"] == "-1 days +23:59:59.999999"
    assert row["exact"] == "-1 mons +40 days -01:00:00"
    assert row["iso"] == timedelta(days=1, hours=2)
    assert row["pg"] == timedelta(days=-1, hours=2)
    assert row["deltas"] == [timedelta(hours=1), None]
    assert row["texts"] == [timedelta(hours=2), None]
    assert row["nothing"] is None


async def test_an_interval_beyond_timedelta_says_so(db_state):
    db, _ = db_state
    with pytest.raises(OverflowError, match="cast it to text"):
        await db.query("SELECT '170000000 years'::interval AS v").one()
    row = await db.query("SELECT '170000000 years'::interval::text AS v").one()
    assert row == {"v": "170000000 years"}
    with pytest.raises(OverflowError, match="months"):
        await db.query("SELECT $1::interval AS v", Interval(months=2**31)).one()


async def test_types_without_a_decoding_travel_as_text(db_state):
    db, schema = db_state
    # citext is made in a transaction that is rolled back.
    async with db.begin() as tx:
        await tx.exec("CREATE EXTENSION IF NOT EXISTS citext")
        await tx.exec(f"CREATE DOMAIN {schema}.amount AS money")
        await tx.exec("SET LOCAL lc_monetary = 'C'")
        await tx.exec(
            f"""CREATE TABLE {schema}.untyped (
                m money, t timetz, r int4range, b bit(3), x xml, c citext,
                p char(4), d {schema}.amount, rs int4range[], cs citext[], ps char(2)[]
            )"""
        )
        await tx.exec(
            f"INSERT INTO {schema}.untyped VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
            "1.50",
            "04:05:06+02",
            "[1,5)",
            "101",
            "<a>b</a>",
            "MiXeD",
            "ab",
            "2.25",
            ["[1,2)", None, "empty"],
            ["A", "b"],
            ["x", None],
        )
        row = await tx.query(
            f"SELECT *, c = 'mixed' AS c_eq, 'a fat cat'::tsvector AS v FROM {schema}.untyped"
        ).one()
        assert row == {
            "m": "$1.50",
            "t": "04:05:06+02",
            "r": "[1,5)",
            "b": "101",
            "x": "<a>b</a>",
            "c": "MiXeD",
            "p": "ab  ",
            "d": "$2.25",
            "rs": ["[1,2)", None, "empty"],
            "cs": ["A", "b"],
            "ps": ["x ", None],
            "c_eq": True,
            "v": "'a' 'cat' 'fat'",
        }
        with pytest.raises(EncoreError, match="as a string"):
            await tx.exec(f"INSERT INTO {schema}.untyped (m) VALUES ($1)", 5)
        await tx.rollback()


class PostgresLifecycle(RuleBasedStateMachine):
    """Compare native resource lifetimes and writes with an independent model."""

    def __init__(self):
        super().__init__()
        self.loop = asyncio.new_event_loop()
        self.cleanup = ExitStack()
        self.cleanup.callback(self.loop.close)
        self.resources = AsyncExitStack()
        self.cleanup.callback(lambda: self.run(self.resources.aclose()))
        self.db, self.schema = self.run(self.resources.enter_async_context(database()))
        self.conn = self.run(self.resources.enter_async_context(self.db.acquire()))
        self.open = True
        self.tx: Transaction | None = None
        self.stream: AsyncGenerator[Row, None] | None = None
        self.committed: dict[int, str] = {}
        self.pending: dict[int, str] | None = None
        self.next_row = 0
        self.stream_size = 0

    def run(self, operation: Awaitable[T]) -> T:
        return self.loop.run_until_complete(operation)

    @property
    def target(self):
        return self.tx if self.tx is not None else self.conn

    @precondition(lambda self: self.open and self.tx is None and self.stream is None)
    @rule()
    def begin(self):
        self.tx = self.run(self.resources.enter_async_context(self.conn.begin()))
        self.pending = dict(self.committed)

    @precondition(lambda self: self.open and self.stream is None)
    @rule(key=st.integers(0, 8), value=values)
    def write(self, key, value):
        result = self.run(
            self.target.exec(
                f"INSERT INTO {self.schema}.items VALUES ($1, $2) "
                "ON CONFLICT (id) DO UPDATE SET value = EXCLUDED.value",
                key,
                value,
            )
        )
        assert result.rows_affected == 1
        model = self.pending if self.tx is not None else self.committed
        assert model is not None
        model[key] = value

    @precondition(lambda self: self.open and self.stream is None)
    @rule(size=st.integers(1, 8))
    def start_stream(self, size):
        self.stream = self.target.query(
            "SELECT generate_series(1, $1::int) AS n", size
        ).__aiter__()
        self.resources.push_async_callback(self.stream.aclose)
        assert self.run(self.stream.__anext__()) == {"n": 1}
        self.next_row = 2
        self.stream_size = size

    @precondition(
        lambda self: self.stream is not None and self.next_row <= self.stream_size
    )
    @rule()
    def next(self):
        assert self.stream is not None
        assert self.run(self.stream.__anext__()) == {"n": self.next_row}
        self.next_row += 1

    @precondition(
        lambda self: self.stream is not None and self.next_row > self.stream_size
    )
    @rule()
    def exhaust_stream(self):
        assert self.stream is not None
        with pytest.raises(StopAsyncIteration):
            self.run(self.stream.__anext__())
        self.stream = None

    @precondition(lambda self: self.stream is not None)
    @rule()
    def close_stream(self):
        assert self.stream is not None
        self.run(self.stream.aclose())
        self.stream = None

    @precondition(lambda self: self.tx is not None and self.stream is None)
    @rule()
    def commit(self):
        assert self.tx is not None
        assert self.pending is not None
        self.run(self.tx.commit())
        self.committed = self.pending
        self.check_finished_transaction()

    @precondition(lambda self: self.tx is not None and self.stream is None)
    @rule()
    def rollback(self):
        assert self.tx is not None
        self.run(self.tx.rollback())
        self.check_finished_transaction()

    def check_finished_transaction(self):
        assert self.tx is not None
        self.run(expect_error(self.tx.exec("SELECT 1"), "closed"))
        self.run(expect_error(self.tx.commit(), "closed"))
        self.run(expect_error(self.tx.rollback(), "closed"))
        self.tx = self.pending = None

    @precondition(lambda self: self.open and self.tx is None and self.stream is None)
    @rule()
    def close_connection(self):
        self.run(self.conn.close())
        self.run(self.conn.close())
        self.open = False

    @precondition(lambda self: not self.open)
    @rule()
    def acquire(self):
        self.conn = self.run(self.resources.enter_async_context(self.db.acquire()))
        self.open = True

    @precondition(lambda self: not self.open)
    @invariant()
    def closed_connection_rejects_operations(self):
        self.run(expect_error(self.conn.exec("SELECT 1"), "closed"))
        self.run(expect_error(self.conn.begin(), "closed"))

    @precondition(lambda self: self.stream is not None)
    @invariant()
    def stream_blocks_queries(self):
        self.run(expect_error(self.target.exec("SELECT 1"), "busy"))

    @precondition(lambda self: self.stream is not None and self.tx is not None)
    @invariant()
    def stream_blocks_transaction_completion(self):
        assert self.tx is not None
        self.run(expect_error(self.tx.commit(), "busy"))
        self.run(expect_error(self.tx.rollback(), "busy"))

    @precondition(
        lambda self: self.open and (self.tx is not None or self.stream is not None)
    )
    @invariant()
    def borrowed_connection_rejects_operations(self):
        self.run(expect_error(self.conn.close(), "busy"))
        self.run(expect_error(self.conn.begin(), "busy"))
        self.run(expect_error(self.conn.exec("SELECT 1"), "busy"))

    @precondition(lambda self: self.open and self.stream is None)
    @invariant()
    def contents_match_model(self):
        async def contents():
            return {
                row["id"]: row["value"]
                async for row in self.target.query(f"SELECT * FROM {self.schema}.items")
            }

        assert self.run(contents()) == self.expected_contents

    @property
    def expected_contents(self):
        return self.pending if self.tx is not None else self.committed

    def teardown(self):
        self.cleanup.close()


TestPostgresLifecycle = PostgresLifecycle.TestCase
TestPostgresLifecycle.settings = settings(
    max_examples=40, stateful_step_count=35, deadline=None, derandomize=True
)


# The message of read_only_sql_transaction, SQLSTATE 25006.
READ_ONLY = "cannot execute INSERT in a read-only transaction"


@pytest.mark.parametrize("primary", [False, True])
async def test_read_handles_refuse_writes_and_write_handles_still_write(
    db_state, primary
):
    db, schema = db_state
    insert = f"INSERT INTO {schema}.items VALUES ($1, pg_backend_pid()::text)"
    reader = db.read(primary=primary)
    # Holding one of the pool's two connections, every handle runs on the other.
    async with db.write().acquire():
        row = await reader.query("SELECT pg_backend_pid()::text AS pid").one()
        await expect_error(reader.exec(insert, 0), READ_ONLY)
        tx = await reader.begin()
        await expect_error(tx.exec(insert, 0), READ_ONLY)
        await tx.rollback()
        async with reader.acquire() as conn:
            await expect_error(conn.exec(insert, 0), READ_ONLY)
            tx = await conn.begin()
            await expect_error(tx.exec(insert, 0), READ_ONLY)
            await tx.rollback()

        for id, writer in enumerate((db.write(), db.admin(), db)):
            assert (await writer.exec(insert, 2 * id)).rows_affected == 1
            async with writer.begin() as tx:
                await tx.exec(insert, 2 * id + 1)
        # Every write ran on the connection the read handle used.
        pids = await db.query(f"SELECT DISTINCT value FROM {schema}.items").all()
        assert pids == [{"value": row["pid"]}]
        assert (await db.query(f"SELECT count(*) AS n FROM {schema}.items").one()) == {
            "n": 6
        }


async def test_a_write_through_a_read_handle_is_a_read_only_transaction(db_state):
    db, schema = db_state
    with pytest.raises(DatabaseError) as caught:
        await db.read().exec(f"INSERT INTO {schema}.items VALUES (1, 'one')")
    assert caught.value.code is ErrorCode.READ_ONLY_TRANSACTION
    assert caught.value.sql_state == "25006"


async def test_clean_exit_commits(db_state):
    db, schema = db_state
    async with db.begin() as tx:
        await tx.exec(f"INSERT INTO {schema}.items VALUES (1, 'value')")
    assert await db.query(f"SELECT count(*) AS n FROM {schema}.items").one() == {"n": 1}


@pytest.mark.parametrize("error", [ValueError, asyncio.CancelledError])
async def test_exceptional_exit_rolls_back(db_state, error):
    db, schema = db_state
    with pytest.raises(error):
        async with db.begin() as tx:
            await tx.exec(f"INSERT INTO {schema}.items VALUES (1, 'value')")
            raise error
    assert await db.query(f"SELECT count(*) AS n FROM {schema}.items").one() == {"n": 0}


async def test_abandoned_transaction_rolls_back(db_state):
    db, schema = db_state
    async with db.acquire() as conn:
        tx = await conn.begin()
        await tx.exec(f"INSERT INTO {schema}.items VALUES (1, 'value')")
        del tx
        gc.collect()
        assert await conn.query(f"SELECT count(*) AS n FROM {schema}.items").one() == {
            "n": 0
        }


async def test_failed_query_allows_rollback(db_state):
    db, _ = db_state
    async with db.acquire() as conn:
        tx = await conn.begin()
        with pytest.raises(EncoreError, match="division by zero"):
            await tx.query("SELECT 1 / 0").one()
        await tx.rollback()
        assert await conn.query("SELECT 1 AS n").one() == {"n": 1}


async def test_failed_commit_releases_connection(db_state):
    db, schema = db_state
    await db.exec(
        f"CREATE TABLE {schema}.deferred (id int UNIQUE DEFERRABLE INITIALLY DEFERRED)"
    )
    async with db.acquire() as conn:
        tx = await conn.begin()
        await tx.exec(f"INSERT INTO {schema}.deferred VALUES (1), (1)")
        with pytest.raises(EncoreError, match="duplicate key"):
            await tx.commit()
        with pytest.raises(EncoreError, match="closed"):
            await tx.rollback()
        assert await conn.query("SELECT 1 AS n").one() == {"n": 1}


@pytest.fixture
async def lock_barrier(db_state):
    db, schema = db_state
    async with db.acquire() as blocker, db.acquire() as conn:
        async with AsyncExitStack() as cleanup:
            barrier = LockBarrier(blocker, conn, schema, cleanup)
            await barrier.acquire()
            yield barrier


async def test_cancelled_query_releases_connection(lock_barrier):
    barrier = lock_barrier
    async with barrier.conn.query(barrier.query) as rows:
        pending = asyncio.create_task(rows.__aiter__().__anext__())
        barrier.cleanup.push_async_callback(cancel_task, pending)
        await barrier.wait_until_blocked()
        pending.cancel()
        with pytest.raises(asyncio.CancelledError):
            await pending
        await barrier.release()
    await barrier.wait_until_reusable()
    assert await barrier.conn.query("SELECT 1 AS n").one() == {"n": 1}


async def test_cancelled_commit_retains_connection_until_completion(lock_barrier):
    barrier = lock_barrier
    await barrier.block_commit()
    tx = await barrier.conn.begin()
    barrier.cleanup.push_async_callback(rollback_if_open, tx)
    await tx.exec(f"INSERT INTO {barrier.schema}.items VALUES (1, 'committed')")
    pending = asyncio.create_task(tx.commit())
    barrier.cleanup.push_async_callback(cancel_task, pending)
    await barrier.wait_until_blocked()
    pending.cancel()
    with pytest.raises(asyncio.CancelledError):
        await pending
    with pytest.raises(EncoreError, match="busy"):
        await barrier.conn.exec("SELECT 1")
    await barrier.release()
    await barrier.wait_until_reusable()
    assert await barrier.conn.query(
        f"SELECT value FROM {barrier.schema}.items"
    ).one() == {"value": "committed"}


async def test_query_context_releases_connection_on_early_exit(db_state):
    db, _ = db_state
    async with db.acquire() as conn:
        async with conn.query("SELECT generate_series(1, 3) AS n") as query:
            async for row in query:
                assert row == {"n": 1}
                break
        assert await conn.query("SELECT 4 AS n").one() == {"n": 4}


@pytest.mark.parametrize("error", [ValueError, asyncio.CancelledError])
async def test_query_context_releases_connection_on_exception(db_state, error):
    db, _ = db_state
    async with db.acquire() as conn:
        with pytest.raises(error, match="stop reading"):
            async with conn.query("SELECT generate_series(1, 3) AS n") as query:
                async for _ in query:
                    raise error("stop reading")
        assert await conn.query("SELECT 4 AS n").one() == {"n": 4}


async def test_a_serializable_read_only_transaction_refuses_writes(db_state):
    db, schema = db_state
    async with db.begin(
        isolation="serializable", read_only=True, deferrable=True
    ) as tx:
        level = await tx.query("SHOW transaction_isolation").one()
        assert level == {"transaction_isolation": "serializable"}
        with pytest.raises(DatabaseError) as caught:
            await tx.exec(f"INSERT INTO {schema}.items VALUES (1, 'one')")
        assert caught.value.code is ErrorCode.READ_ONLY_TRANSACTION
        await tx.rollback()


@pytest.mark.parametrize(
    "isolation", ["read_committed", "repeatable_read", "serializable"]
)
async def test_isolation_levels_reach_the_database(db_state, isolation):
    db, _ = db_state
    async with db.acquire() as conn, conn.begin(isolation=isolation) as tx:
        level = await tx.query("SHOW transaction_isolation").one()
    assert level == {"transaction_isolation": isolation.replace("_", " ")}


async def test_read_only_false_on_a_read_handle_is_a_type_error(db_state):
    db, _ = db_state
    with pytest.raises(TypeError, match="read handle"):
        await db.read().begin(read_only=False)
    async with db.read().acquire() as conn:
        with pytest.raises(TypeError, match="read handle"):
            await conn.begin(read_only=False)
        async with conn.begin(read_only=True) as tx:
            assert await tx.query("SELECT 1 AS n").one() == {"n": 1}
