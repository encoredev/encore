"""Real-runtime ClickHouse tests, collected explicitly in a dedicated process.

test_clickhouse_runner.py sets the server up and runs this with a runtime
config naming its databases: "ch-py" with a user for each access level,
"ch-py-read-only" with only a read user, and "ch-py-admin-only" with only
an admin user.
"""

import asyncio
import ipaddress
import time
import uuid
from datetime import date, datetime, timedelta, timezone
from decimal import Decimal
from zoneinfo import ZoneInfo

import pytest

from encore import EncoreError
from encore.storage import clickhouse
from encore.storage.clickhouse import (
    Database,
    DatabaseError,
    ErrorKind,
    ExecResult,
    NoRowsError,
    TooManyRowsError,
    Typed,
)

from clickhouse_test_support import DATABASE, USERS

db = Database("ch-py")
read_only = Database("ch-py-read-only")
admin_only = Database("ch-py-admin-only")
UTC = timezone.utc


@pytest.fixture
async def table():
    """A fresh table of many column types, dropped after the test."""
    name = "t_" + uuid.uuid4().hex[:12]
    admin = db.admin()
    await admin.exec(
        f"""
        CREATE TABLE {name} (
            id UInt64,
            name String,
            score Float64 DEFAULT 1.5,
            amount Decimal(18, 4),
            uid UUID,
            day Date32,
            at DateTime64(6, 'UTC'),
            at_s DateTime,
            dur Time,
            dur64 Time64(3),
            ip4 IPv4,
            ip6 IPv6,
            tags Array(String),
            attrs Map(String, Int64),
            pair Tuple(a Int32, b String),
            maybe Nullable(Int32),
            big Int128,
            ubig UInt64,
            flag Bool,
            kind Enum8('a' = 1, 'b' = 2),
            doc JSON,
            label LowCardinality(String) DEFAULT 'none'
        ) ENGINE = MergeTree ORDER BY id
        """
    )
    try:
        yield name
    finally:
        await admin.exec(f"DROP TABLE IF EXISTS {name} SYNC")


async def test_parameters_of_many_types_round_trip():
    u = uuid.uuid4()
    at = datetime(2024, 5, 6, 7, 8, 9, 123456, tzinfo=UTC)
    params = {
        "i": -42,
        "u": 2**63 + 5,
        "big": -(2**100),
        "ubig": 2**127 + 1,
        "huge": 2**200,
        "f": 0.25,
        "d": Decimal("-12.3400"),
        "s": "tab\there\nnewline 'quote' \\back ünïcode",
        "b": b"\xff\x01raw",
        # Bytes that are UTF-8 are read as a str.
        "utf8": b"\x00\x01raw",
        "uid": u,
        "day": date(1960, 2, 29),
        "at": at,
        "at_whole": datetime(2024, 5, 6, 7, 8, 9, tzinfo=UTC),
        "naive": datetime(2024, 5, 6, 7, 8, 9),
        "offset": datetime(2024, 5, 6, 9, 8, 9, tzinfo=timezone(timedelta(hours=2))),
        "zoned": datetime(2024, 5, 6, 9, 8, 9, tzinfo=ZoneInfo("Europe/Berlin")),
        "dur": timedelta(hours=1, minutes=2, seconds=3),
        "neg": timedelta(seconds=-5, microseconds=-250000),
        "ip4": ipaddress.IPv4Address("10.1.2.3"),
        "ip6": ipaddress.IPv6Address("2001:db8::1"),
        "arr": ["a'b", "c\\d", "e\tf"],
        "nested": [[1, 2], [], [3]],
        "nullable": [1, None, 3],
        "tup": (1, "x", None),
        "map": {"k": 1, "l'": 2},
        "yes": True,
        "none": None,
    }
    row = await db.query(
        """
        SELECT
            {i:Int64} AS i, {u:UInt64} AS u, {big:Int128} AS big,
            {ubig:UInt128} AS ubig, {huge:UInt256} AS huge, {f:Float64} AS f,
            {d:Decimal(18, 4)} AS d, {s:String} AS s, {b:String} AS b, {utf8:String} AS utf8,
            {uid:UUID} AS uid, {day:Date32} AS day,
            {at:DateTime64(6, 'UTC')} AS at, {at_whole:DateTime('UTC')} AS at_whole,
            {naive:DateTime64(6, 'UTC')} AS naive,
            {offset:DateTime64(6, 'UTC')} AS offset,
            {zoned:DateTime('UTC')} AS zoned,
            {dur:Time} AS dur, {neg:Time64(6)} AS neg,
            {ip4:IPv4} AS ip4, {ip6:IPv6} AS ip6,
            {arr:Array(String)} AS arr, {nested:Array(Array(Int64))} AS nested,
            {nullable:Array(Nullable(Int64))} AS nullable,
            {tup:Tuple(Int64, String, Nullable(String))} AS tup,
            {map:Map(String, Int64)} AS map, {yes:Bool} AS yes,
            {none:Nullable(String)} AS none
        """,
        params,
    ).one()
    assert row == {
        **params,
        "utf8": "\x00\x01raw",
        "naive": datetime(2024, 5, 6, 7, 8, 9, tzinfo=UTC),
        "offset": datetime(2024, 5, 6, 7, 8, 9, tzinfo=UTC),
        "zoned": datetime(2024, 5, 6, 7, 8, 9, tzinfo=UTC),
        "neg": timedelta(seconds=-5, microseconds=-250000),
    }
    assert isinstance(row["b"], bytes)
    assert row["at"].tzinfo == UTC


async def test_a_datetime_is_read_in_the_server_s_zone_as_the_same_instant():
    """A DateTime parameter without a zone is the server's, which is fine."""
    at = datetime(2024, 1, 2, 3, 4, 5, tzinfo=UTC)
    row = await db.query(
        "SELECT {at:DateTime} AS at, toUnixTimestamp({at:DateTime}) AS ts",
        {"at": at},
    ).one()
    assert row["ts"] == int(at.timestamp())
    assert row["at"] == at


async def test_every_result_type():
    row = await db.query(
        """
        SELECT
            toInt8(-8) AS i8, toUInt8(200) AS u8, toInt64(-9000000000) AS i64,
            toUInt64(18446744073709551615) AS u64,
            toInt128('-170141183460469231731687303715884105728') AS i128,
            toUInt128('340282366920938463463374607431768211455') AS u128,
            toInt256('-12345678901234567890123456789012345678901234567890') AS i256,
            toUInt256('99999999999999999999999999999999999999999999999999') AS u256,
            toFloat32(0.5) AS f32, toFloat64(-1.25) AS f64,
            toBFloat16(2) AS bf16,
            toDecimal64('12.30', 2) AS dec, toDecimal256('-1.5', 40) AS dec256,
            'héllo' AS s, toFixedString('ab', 4) AS fs, unhex('ff00') AS raw,
            toUUID('61f0c404-5cb3-11e7-907b-a6006ad3dba0') AS uid,
            toDate('2024-02-29') AS d, toDate32('1900-01-01') AS d32,
            toDateTime('2024-01-02 03:04:05', 'UTC') AS dt,
            toDateTime('2024-01-02 03:04:05', 'Asia/Tokyo') AS dt_tokyo,
            toDateTime64('2024-01-02 03:04:05.123456789', 9, 'UTC') AS dt64,
            toDateTime64('1960-01-02 03:04:05.5', 3, 'UTC') AS dt64_old,
            toTime('-01:02:03') AS t, CAST('01:02:03.25' AS Time64(3)) AS t64,
            CAST('b' AS Enum8('a' = 1, 'b' = 2)) AS e,
            toIPv4('1.2.3.4') AS ip4, toIPv6('::ffff:1.2.3.4') AS ip6,
            [1, 2, 3] AS arr, [[1], []] AS arr2, (1, 'x') AS tup,
            CAST((1, 'x'), 'Tuple(a Int32, b String)') AS named,
            map('a', 1, 'b', 2) AS m, map(1, [toDate('2024-01-01')]) AS m2,
            NULL AS n, CAST(NULL AS Nullable(Int32)) AS ni,
            CAST(5 AS Nullable(Int32)) AS nv,
            toLowCardinality('lc') AS lc,
            '{"a": 1, "b": ["x", null], "c": {"d": true}}'::JSON AS j,
            1::Variant(UInt64, String) AS var, toIntervalDay(3) AS iv,
            (1.5, 2.5)::Point AS pt, true AS yes
        """
    ).one()
    assert row == {
        "i8": -8,
        "u8": 200,
        "i64": -9000000000,
        "u64": 2**64 - 1,
        "i128": -(2**127),
        "u128": 2**128 - 1,
        "i256": -12345678901234567890123456789012345678901234567890,
        "u256": 99999999999999999999999999999999999999999999999999,
        "f32": 0.5,
        "f64": -1.25,
        "bf16": 2.0,
        "dec": Decimal("12.30"),
        "dec256": Decimal("-1.5" + "0" * 39),
        "s": "héllo",
        "fs": "ab\x00\x00",
        "raw": b"\xff\x00",
        "uid": uuid.UUID("61f0c404-5cb3-11e7-907b-a6006ad3dba0"),
        "d": date(2024, 2, 29),
        "d32": date(1900, 1, 1),
        "dt": datetime(2024, 1, 2, 3, 4, 5, tzinfo=UTC),
        "dt_tokyo": datetime(2024, 1, 2, 3, 4, 5, tzinfo=ZoneInfo("Asia/Tokyo")),
        "dt64": datetime(2024, 1, 2, 3, 4, 5, 123456, tzinfo=UTC),
        "dt64_old": datetime(1960, 1, 2, 3, 4, 5, 500000, tzinfo=UTC),
        "t": -timedelta(hours=1, minutes=2, seconds=3),
        "t64": timedelta(hours=1, minutes=2, seconds=3, milliseconds=250),
        "e": "b",
        "ip4": ipaddress.IPv4Address("1.2.3.4"),
        "ip6": ipaddress.IPv6Address("::ffff:1.2.3.4"),
        "arr": [1, 2, 3],
        "arr2": [[1], []],
        "tup": (1, "x"),
        "named": (1, "x"),
        "m": {"a": 1, "b": 2},
        "m2": {1: [date(2024, 1, 1)]},
        "n": None,
        "ni": None,
        "nv": 5,
        "lc": "lc",
        "j": {"a": 1, "b": ["x", None], "c": {"d": True}},
        "var": 1,
        "iv": 3,
        "pt": (1.5, 2.5),
        "yes": True,
    }
    assert row["dt_tokyo"].tzinfo == ZoneInfo("Asia/Tokyo")
    assert row["dt_tokyo"].hour == 3


async def test_rows_stream_in_batches_in_order():
    seen = [row["n"] async for row in db.query("SELECT number AS n FROM numbers(5000)")]
    assert seen == list(range(5000))


async def test_insert_and_query_back(table):
    u = uuid.uuid4()
    rows = [
        {
            "id": 1,
            "name": "one",
            "score": 2.5,
            "amount": Decimal("1.2345"),
            "uid": u,
            "day": date(1950, 1, 1),
            "at": datetime(2024, 5, 6, 7, 8, 9, 123456, tzinfo=UTC),
            "at_s": datetime(2001, 12, 31, 23, 59, 59, tzinfo=UTC),
            "dur": timedelta(hours=30),
            "dur64": timedelta(seconds=1, milliseconds=500),
            "ip4": ipaddress.IPv4Address("192.168.0.1"),
            "ip6": ipaddress.IPv6Address("fe80::1"),
            "tags": ["x", 'quote"d', "back\\slash"],
            "attrs": {"a": 1, "b": -2},
            "pair": (7, "seven"),
            "maybe": None,
            "big": -(2**100),
            "ubig": 2**64 - 1,
            "flag": True,
            "kind": "b",
            "doc": Typed({"k": [1, 2], "s": "v"}, "JSON"),
            "label": "first",
        },
        # Columns it has no key for get their defaults, an Enum's too.
        {"id": 2, "name": "two", "uid": u, "doc": Typed("{}", "JSON")},
    ]
    result = await db.insert(table, rows)
    assert result.rows_written == 2
    assert result.query_id

    got = await db.query(f"SELECT * FROM {table} ORDER BY id").all()
    first = dict(rows[0], doc={"k": [1, 2], "s": "v"})
    assert got[0] == first
    assert got[1]["score"] == 1.5
    assert got[1]["label"] == "none"
    assert got[1]["kind"] == "a"  # the Enum's first value
    assert got[1]["maybe"] is None
    assert got[1]["tags"] == []
    assert got[1]["doc"] == {}
    assert list(got[0]) == [
        "id",
        "name",
        "score",
        "amount",
        "uid",
        "day",
        "at",
        "at_s",
        "dur",
        "dur64",
        "ip4",
        "ip6",
        "tags",
        "attrs",
        "pair",
        "maybe",
        "big",
        "ubig",
        "flag",
        "kind",
        "doc",
        "label",
    ]


async def test_insert_takes_any_iterable_of_mappings(table):
    def rows():
        for i in range(1000):
            yield {"id": i, "name": f"n{i}", "uid": uuid.UUID(int=i)}

    assert (await db.insert(table, rows())).rows_written == 1000
    count = await db.query(f"SELECT count() AS c FROM {table}").one()
    assert count == {"c": 1000}


async def test_insert_of_no_rows_sends_nothing():
    assert await db.insert("no_such_table", []) == ExecResult(0, 0, 0, "")


async def test_exec_reports_its_summary(table):
    result = await db.exec(
        f"INSERT INTO {table} (id, name, uid) VALUES "
        "({id:UInt64}, {name:String}, {uid:UUID})",
        {"id": 9, "name": "nine", "uid": uuid.uuid4()},
        query_id="ch_py_exec_" + uuid.uuid4().hex,
    )
    assert result.rows_written == 1
    assert result.bytes_written > 0
    assert result.query_id.startswith("ch_py_exec_")


async def test_settings_and_query_id_apply_to_the_one_query():
    qid = "ch_py_q_" + uuid.uuid4().hex
    row = await db.query(
        "SELECT getSetting('max_threads') AS t, getSetting('use_uncompressed_cache') AS c,"
        " queryID() AS q",
        settings={"max_threads": 3, "use_uncompressed_cache": True},
        query_id=qid,
    ).one()
    assert row == {"t": 3, "c": True, "q": qid}
    # The next query has the server's defaults again.
    row = await db.query("SELECT getSetting('use_uncompressed_cache') AS c").one()
    assert row == {"c": False}


async def test_typed_values():
    row = await db.query(
        """
        SELECT {j:JSON} AS j, {dt:DateTime('UTC')} AS dt,
            {dt3:DateTime64(3, 'UTC')} AS dt3, {t:Time64(3)} AS t,
            {tup:Tuple(Int64, String)} AS tup, {uid:UUID} AS uid,
            {ip:IPv6} AS ip, {d:Decimal(10, 2)} AS d, {f:Float32} AS f,
            {arr:Array(JSON)} AS arr
        """,
        {
            "j": Typed({"a": [1, {"b": "c"}]}, "JSON"),
            "dt": Typed(datetime(2024, 1, 1, 0, 0, 0, 999999, tzinfo=UTC), "DateTime"),
            "dt3": Typed(datetime(2024, 1, 1, 0, 0, 0, 123456), "DateTime64(3)"),
            "t": Typed(timedelta(seconds=1, microseconds=2500), "Time64(3)"),
            "tup": Typed([1, "x"], "Tuple(Int64, String)"),
            "uid": Typed("61f0c404-5cb3-11e7-907b-a6006ad3dba0", "UUID"),
            "ip": Typed(ipaddress.IPv4Address("1.2.3.4"), "IPv6"),
            "d": Typed("3.14", "Decimal(10, 2)"),
            "f": Typed(0.1, "Float32"),
            "arr": Typed([{"x": 1}, {"y": 2}], "Array(JSON)"),
        },
    ).one()
    assert row == {
        "j": {"a": [1, {"b": "c"}]},
        "dt": datetime(2024, 1, 1, tzinfo=UTC),
        "dt3": datetime(2024, 1, 1, 0, 0, 0, 123000, tzinfo=UTC),
        "t": timedelta(seconds=1, milliseconds=2),
        "tup": (1, "x"),
        "uid": uuid.UUID("61f0c404-5cb3-11e7-907b-a6006ad3dba0"),
        "ip": ipaddress.IPv6Address("::ffff:1.2.3.4"),
        "d": Decimal("3.14"),
        "f": pytest.approx(0.1),
        "arr": [{"x": 1}, {"y": 2}],
    }


async def test_access_levels(table):
    name = "ch_py_" + uuid.uuid4().hex[:8]
    # read: SELECT, not INSERT.
    assert await db.read().query(f"SELECT count() AS c FROM {table}").one() == {"c": 0}
    with pytest.raises(DatabaseError) as caught:
        await db.read().exec(f"INSERT INTO {table} (id, name) VALUES (1, 'x')")
    assert caught.value.kind is ErrorKind.SERVER
    assert caught.value.name == "ACCESS_DENIED"
    # write: INSERT, not DDL.
    await db.write().exec(f"INSERT INTO {table} (id, name) VALUES (1, 'x')")
    with pytest.raises(DatabaseError) as caught:
        await db.write().exec(f"CREATE TABLE {name} (x UInt8) ENGINE = Memory")
    assert caught.value.name == "ACCESS_DENIED"
    # admin: DDL.
    await db.admin().exec(f"CREATE TABLE {name} (x UInt8) ENGINE = Memory")
    await db.admin().exec(f"DROP TABLE {name}")


async def test_a_level_without_a_user_falls_back_up_and_reads_stay_read_only(table):
    # Reads made as the admin user are kept read-only by setting.
    ro = admin_only.read()
    assert await ro.query(f"SELECT count() AS c FROM {table}").one() == {"c": 0}
    with pytest.raises(DatabaseError) as caught:
        await ro.exec(f"INSERT INTO {table} (id, name) VALUES (1, 'x')")
    assert caught.value.name == "READONLY"
    assert caught.value.code == 164
    # Its write access uses the admin user too.
    await admin_only.exec(f"INSERT INTO {table} (id, name) VALUES (1, 'x')")
    # Nothing to fall back on above write.
    with pytest.raises(DatabaseError) as caught:
        await read_only.exec("SELECT 1")
    assert caught.value.kind is ErrorKind.UNAVAILABLE
    assert "no user for write access" in str(caught.value)
    assert await read_only.read().query("SELECT 1 AS x").one() == {"x": 1}


async def test_connection_strings_name_the_level_s_user():
    url = db.connection_string
    user, password = USERS["writer"]
    assert url.endswith(f"/{DATABASE}")
    assert f"//{user}:{password}@" in url
    assert f"//{USERS['reader'][0]}:" in db.read().connection_string
    assert f"//{USERS['admin'][0]}:" in db.admin().connection_string
    assert f"//{USERS['admin'][0]}:" in admin_only.read().connection_string
    with pytest.raises(DatabaseError) as caught:
        _ = read_only.connection_string
    assert caught.value.kind is ErrorKind.UNAVAILABLE


async def test_server_errors_carry_code_and_name():
    with pytest.raises(DatabaseError) as caught:
        await db.query("SELECT * FROM ch_py_no_such_table").all()
    err = caught.value
    assert isinstance(err, EncoreError)
    assert err.kind is ErrorKind.SERVER
    assert err.code == 60
    assert err.name == "UNKNOWN_TABLE"
    assert "Code: 60" in str(err)

    with pytest.raises(DatabaseError) as caught:
        await db.exec("SELEC 1")
    assert caught.value.code == 62
    assert caught.value.name == "SYNTAX_ERROR"

    with pytest.raises(DatabaseError) as caught:
        await db.query("SELECT 1", settings={"no_such_setting_ch_py": 1}).all()
    assert caught.value.kind is ErrorKind.SERVER


async def test_an_error_mid_stream_is_raised_while_iterating():
    seen = 0
    with pytest.raises(DatabaseError) as caught:
        async for _ in db.query(
            "SELECT throwIf(number = 50000, 'ch_py boom') AS x FROM numbers(100000)",
            settings={"max_block_size": 1000},
        ):
            seen += 1
    assert caught.value.kind is ErrorKind.SERVER
    assert caught.value.code == 395
    assert "ch_py boom" in str(caught.value)


async def test_one_and_first():
    with pytest.raises(NoRowsError) as caught:
        await db.query("SELECT 1 AS x WHERE 0").one()
    assert isinstance(caught.value, DatabaseError)
    assert isinstance(caught.value, LookupError)
    assert caught.value.kind is ErrorKind.NO_ROWS
    with pytest.raises(TooManyRowsError) as caught:
        await db.query("SELECT number FROM numbers(2)").one()
    assert caught.value.kind is ErrorKind.TOO_MANY_ROWS
    assert await db.query("SELECT 1 AS x WHERE 0").first() is None
    assert await db.query("SELECT number AS n FROM numbers(10)").first() == {"n": 0}
    cursor = db.query("SELECT 1")
    await cursor.all()
    with pytest.raises(EncoreError, match="already been consumed"):
        await cursor.all()


async def test_values_that_can_t_be_sent_are_invalid_arguments():
    for params in (
        {"x": object()},
        {"x": Decimal("NaN")},
        {"x": [1, {2, 3}]},
        {"x": Typed(1, "NoSuchType(")},
        {"x": Typed("not a uuid", "UUID")},
        {"x": Typed([1], "Tuple(Int64, String)")},
    ):
        with pytest.raises(DatabaseError) as caught:
            await db.exec("SELECT {x:String}", params)
        assert caught.value.kind is ErrorKind.INVALID_ARGUMENT, params
        assert "query parameter 'x'" in str(caught.value)
    with pytest.raises(DatabaseError, match="mapping") as caught:
        await db.exec("SELECT 1", [1])  # ty: ignore[invalid-argument-type]
    with pytest.raises(DatabaseError, match="row 1") as caught:
        await db.insert("t", [{"a": 1}, {"a": object()}])
    assert caught.value.kind is ErrorKind.INVALID_ARGUMENT
    with pytest.raises(DatabaseError, match="row 0 is a int") as caught:
        await db.insert("t", [1])  # ty: ignore[invalid-argument-type]
    with pytest.raises(DatabaseError) as caught:
        await db.insert("bad`name", [{"a": 1}])
    assert caught.value.kind in (ErrorKind.INVALID_ARGUMENT, ErrorKind.SERVER)


async def test_closing_a_cursor_early_stops_the_query():
    start = time.monotonic()
    async with db.read().query(
        "SELECT number AS n FROM numbers(10000000000)",
    ) as cursor:
        async for row in cursor:
            if row["n"] >= 10:
                break
    assert time.monotonic() - start < 20


async def test_cancelling_a_query_task():
    async def slow():
        return (
            await db.read()
            .query(
                "SELECT sleepEachRow(1) FROM numbers(30)",
                settings={"max_block_size": 1},
            )
            .all()
        )

    task = asyncio.ensure_future(slow())
    await asyncio.sleep(0.2)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task


async def test_concurrent_queries():
    results = await asyncio.gather(
        *(db.query("SELECT {i:Int64} AS i", {"i": i}).one() for i in range(50))
    )
    assert [r["i"] for r in results] == list(range(50))


def test_module_exports():
    assert clickhouse.Database is Database
    assert Database.named("ch-py").name == "ch-py"
