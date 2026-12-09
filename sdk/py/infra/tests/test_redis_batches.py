"""Pipelines, transactions, connections, scripts, raw commands and the blocking pops, against a live Redis database named public-redis (see test_redis_values.py)."""

from __future__ import annotations

import asyncio
from uuid import uuid4

import pytest

from encore.storage.redis import (
    BatchError,
    CommandRefused,
    Database,
    Script,
    ServerError,
)

DB = Database("public-redis")


@pytest.fixture
def key() -> str:
    return f"batch:{uuid4().hex}"


async def test_a_pipeline_queues_through_the_families_and_decodes_each_reply(key):
    await DB.string.set(f"{key}:name", "ada")
    pipe = DB.pipeline()
    name = pipe.string.get[str](f"{key}:name")
    hits = pipe.string.incr(f"{key}:hits")
    missing = pipe.string.get(f"{key}:missing")
    assert len(pipe) == 3
    with pytest.raises(RuntimeError, match="has not run"):
        _ = name.value
    assert await pipe.execute() == ["ada", 1, None]
    assert (name.value, hits.value, missing.value) == ("ada", 1, None)
    assert len(pipe) == 0


async def test_a_command_the_server_rejects_fails_alone(key):
    await DB.list.rpush(f"{key}:list", "x")
    tx = DB.transaction()
    ok = tx.string.set(f"{key}:ok", "v")
    wrong = tx.string.get(f"{key}:list")
    with pytest.raises(BatchError) as raised:
        await tx.execute()
    assert raised.value.results[0] is None
    assert isinstance(raised.value.results[1], ServerError)
    assert ok.value is None
    with pytest.raises(ServerError) as err:
        _ = wrong.value
    assert err.value.code == "WRONGTYPE"
    assert await DB.string.get[str](f"{key}:ok") == "v"


async def test_queuing_checks_its_arguments_at_once(key):
    pipe = DB.pipeline()
    with pytest.raises(ValueError):
        pipe.bitmap.bitop("INVALID", key, key)
    with pytest.raises(ValueError, match="can't be queued"):
        pipe.list.blpop(key, timeout=1)
    with pytest.raises(TypeError, match="can't be queued"):
        pipe.generic.scan_iter()
    assert len(pipe) == 0


async def test_watch_retries_until_the_transaction_applies(key):
    await DB.string.set(key, "10")
    attempts = 0

    async def debit(conn, tx):
        nonlocal attempts
        attempts += 1
        balance = await conn.string.get[int](key)
        if attempts == 1:
            # Another client changes the key before the transaction runs.
            await DB.string.set(key, "20")
        tx.string.set(key, str(balance - 5))
        return balance - 5

    assert await DB.watch([key], debit) == 15
    assert attempts == 2
    assert await DB.string.get[int](key) == 15


async def test_an_acquired_connection_runs_its_commands_and_returns(key):
    async with DB.acquire() as conn:
        await conn.string.set(key, "x")
        await conn.watch(key)
        tx = conn.transaction()
        tx.string.set(key, "y")
        assert await tx.execute() == [None]
        with pytest.raises(CommandRefused):
            await conn.command("BLPOP").key(key).arg(1).invoke()
    assert await DB.string.get[str](key) == "y"


async def test_a_script_runs_by_hash_then_from_its_cache(key):
    release = Script(
        'if redis.call("get", KEYS[1]) == ARGV[1] then '
        'return redis.call("del", KEYS[1]) end return 0'
    )
    await DB.string.set(key, "token")
    assert await DB.script(release).key(key).arg("other").invoke() == 0
    assert await DB.script(release).key(key).arg("token").invoke() == 1

    read = Script('return redis.call("get", KEYS[1])', read_only=True)
    await DB.string.set(key, "v")
    assert await DB.read().script(read).key(key).invoke() == b"v"
    with pytest.raises(Exception, match="read_only"):
        await DB.read().script(release).key(key).arg("v").invoke()

    pipe = DB.pipeline()
    queued = pipe.script(read).key(key).queue()
    await pipe.execute()
    assert queued.value == b"v"


async def test_a_raw_command_is_sent_by_name_and_checked(key):
    await DB.string.set(key, "v")
    assert await DB.command("STRLEN").key(key).invoke() == 1
    assert await DB.read().command("GET").key(key).invoke() == b"v"
    for refused in [
        DB.command("FLUSHALL"),
        DB.command("PFMERGE").key(key).key(key).arg("b"),
        DB.read().command("SET").key(key).arg("v"),
    ]:
        with pytest.raises(CommandRefused):
            await refused.invoke()
    pipe = DB.pipeline()
    n = pipe.command("INCRBY").key(f"{key}:n").arg(2).queue()
    await pipe.execute()
    assert n.value == 2


async def test_a_blocking_pop_waits_and_names_its_key(key):
    assert await DB.list.blpop(key, timeout=0.05) is None

    async def push_later():
        await asyncio.sleep(0.05)
        await DB.list.rpush(key, "job")

    pushing = asyncio.create_task(push_later())
    assert await DB.list.blpop[str](f"{key}:none", key, timeout=5) == (key, "job")
    await pushing

    await DB.list.rpush(key, "a", "b", "c")
    assert await DB.list.blmpop[str](key, direction="right", count=2, timeout=1) == (
        key,
        ["c", "b"],
    )
    assert (
        await DB.list.blmove[str](key, f"{key}:to", "LEFT", "RIGHT", timeout=1) == "a"
    )

    zkey = f"{key}:z"
    await DB.sorted_set.zadd(zkey, (1, "a"), (2, "b"), (3, "c"))
    assert await DB.sorted_set.bzpopmax[str](zkey, timeout=1) == (zkey, "c", 3.0)
    assert await DB.sorted_set.bzmpop[str](zkey, which="min", count=5, timeout=1) == (
        zkey,
        [("a", 1.0), ("b", 2.0)],
    )
    assert await DB.sorted_set.bzpopmin(zkey, timeout=0.05) is None


async def test_cancelling_a_blocking_pop_ends_its_wait(key):
    waiting = asyncio.create_task(DB.list.blpop(key, timeout=0))
    await asyncio.sleep(0.05)
    waiting.cancel()
    with pytest.raises(asyncio.CancelledError):
        await waiting
    # The pool's connections are not held up.
    assert await DB.string.get(key) is None


async def test_hyperloglogs_estimate_distinct_elements(key):
    assert await DB.hyperloglog.pfadd(f"{key}:mon", "a", "b", "c")
    assert not await DB.hyperloglog.pfadd(f"{key}:mon", "a")
    await DB.hyperloglog.pfadd(f"{key}:tue", "c", "d")
    assert await DB.read().hyperloglog.pfcount(f"{key}:mon", f"{key}:tue") == 4
    await DB.hyperloglog.pfmerge(f"{key}:week", f"{key}:mon", f"{key}:tue")
    assert await DB.hyperloglog.pfcount(f"{key}:week") == 4


async def test_a_bitfield_reads_and_writes_integers(key):
    replies = await (
        DB.bitmap.bitfield(key)
        .set("u8", 0, 200)
        .get("u8", "#0")
        .overflow("fail")
        .incrby("u8", 0, 100)
        .invoke()
    )
    assert replies == [0, 200, None]
    assert await DB.read().bitmap.bitfield_ro(key).get("i8", 0).invoke() == [-56]
    tx = DB.transaction()
    queued = tx.bitmap.bitfield(key).incrby("u8", 8, 1).queue()
    await tx.execute()
    assert queued.value == [1]


async def test_scans_iterate_to_the_end(key):
    for i in range(30):
        await DB.string.set(f"{key}:{i}", "v")
    keys = {k async for k in DB.generic.scan_iter(pattern=f"{key}:*", count=7)}
    assert keys == {f"{key}:{i}" for i in range(30)}

    await DB.hash.hset(f"{key}:h", ("a", "1"), ("b", "2"))
    fields = {f: v async for f, v in DB.hash.hscan_iter[str](f"{key}:h")}
    assert fields == {b"a": "1", b"b": "2"}
    await DB.set.sadd(f"{key}:s", "x", "y")
    assert {m async for m in DB.read().set.sscan_iter[str](f"{key}:s")} == {"x", "y"}
    await DB.sorted_set.zadd(f"{key}:z", (1.5, "m"))
    assert [p async for p in DB.sorted_set.zscan_iter[str](f"{key}:z")] == [("m", 1.5)]


async def test_a_named_database_is_the_declared_one(key):
    await DB.string.set(key, "v")
    assert await Database.named("public-redis").string.get[str](key) == "v"
