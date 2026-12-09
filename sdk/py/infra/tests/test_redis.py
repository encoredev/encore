"""Native Redis commands use the configured shared core client."""

import asyncio
from uuid import uuid4

import pytest

from encore.internal.runtime import runtime


async def test_string_round_trip():
    database = runtime().redis_database("test-redis")
    key = uuid4().hex
    assert await database.string_get(key) is None
    value = b"\x00\xffhello"
    assert await database.string_set(key, value) is None
    result = await database.string_get(key)
    assert isinstance(result, bytes)
    assert result == value

    # A fresh handle resolves the same configured database.
    other = runtime().redis_database("test-redis")
    await other.string_set(key, b"")
    assert await database.string_get(key) == b""


async def test_concurrent_first_use():
    database = runtime().redis_database("test-redis")
    prefix = uuid4().hex

    async def round_trip(index):
        key = f"{prefix}:{index}"
        value = str(index).encode()
        await database.string_set(key, value)
        assert await database.string_get(key) == value

    await asyncio.gather(*(round_trip(i) for i in range(20)))


async def test_set_requires_bytes():
    database = runtime().redis_database("test-redis")
    with pytest.raises(TypeError):
        await database.string_set(uuid4().hex, "text")  # ty: ignore[invalid-argument-type]


@pytest.fixture
def db():
    return runtime().redis_database("test-redis")


@pytest.fixture
def key():
    return uuid4().hex


async def test_generic_commands(db, key):
    await db.string_set(key, b"x")
    assert await db.generic_exists([key, key + "missing"]) == 1
    assert await db.generic_type(key) == "string"
    assert await db.generic_ttl(key) == -1
    assert await db.generic_copy(key, key + "copy")
    assert await db.generic_renamenx(key + "copy", key + "renamed")
    assert await db.generic_rename(key + "renamed", key + "moved") is None
    assert await db.generic_touch([key, key + "moved"]) == 2
    cursor, found = await db.generic_scan(0, pattern=key + "*", count=1000)
    assert cursor == 0
    assert set(found) == {key.encode(), (key + "moved").encode()}
    assert await db.generic_delete([key]) == 1
    assert await db.generic_unlink([key + "moved"]) == 1


async def test_strings_and_options(db, key):
    assert await db.string_mset([(key, b"abc"), (key + "2", b"def")]) is None
    assert await db.string_mget([key, key + "2", key + "missing"]) == [
        b"abc",
        b"def",
        None,
    ]
    assert not await db.string_msetnx([(key, b"other")])
    assert not await db.string_setnx(key, b"other")
    assert await db.string_strlen(key) == 3
    assert await db.string_getrange(key, 1, -1) == b"bc"
    assert await db.string_append(key, b"\xff") == 4
    assert await db.string_setrange(key, 0, b"z") == 4
    assert await db.string_getdel(key) == b"zbc\xff"
    assert await db.string_set(key, b"new", nx=True) == b"OK"
    assert await db.string_set(key, b"ignored", nx=True) is None
    assert await db.string_set(key, b"next", get=True) == b"new"
    assert await db.string_getex(key, ex=120) == b"next"
    await db.string_set(key, b"0")
    assert await db.string_incr(key) == 1
    assert await db.string_incrby(key, 4) == 5
    assert await db.string_decr(key) == 4
    assert await db.string_decrby(key, 2) == 2
    assert await db.string_incrbyfloat(key, 0.5) == 2.5


async def test_bitmap(db, key):
    assert await db.bitmap_setbit(key, 0, True) == 0
    assert await db.bitmap_getbit(key, 0) == 1
    assert await db.bitmap_bitcount(key) == 1
    assert await db.bitmap_bitpos(key, True) == 0
    assert await db.bitmap_bitop("NOT", key + "not", [key]) == 1
    assert await db.bitmap_bitcount(key + "not") == 7


async def test_hash(db, key):
    assert await db.hash_hset(key, [("one", b"\x00\xff"), ("two", b"2")]) == 2
    assert await db.hash_hget(key, "one") == b"\x00\xff"
    assert await db.hash_hget(key, "missing") is None
    assert await db.hash_hmget(key, ["two", "missing"]) == [b"2", None]
    assert await db.hash_hgetall(key) == {b"one": b"\x00\xff", b"two": b"2"}
    assert await db.hash_hexists(key, "one")
    assert await db.hash_hlen(key) == 2
    assert set(await db.hash_hkeys(key)) == {b"one", b"two"}
    assert set(await db.hash_hvals(key)) == {b"\x00\xff", b"2"}
    assert not await db.hash_hsetnx(key, "two", b"3")
    assert await db.hash_hincrby(key, "two", 3) == 5
    assert await db.hash_hincrbyfloat(key, "two", 0.5) == 5.5
    cursor, items = await db.hash_hscan(key, 0)
    assert cursor == 0 and items == {b"one": b"\x00\xff", b"two": b"5.5"}
    assert await db.hash_hrandfield(key) in (b"one", b"two")
    assert await db.hash_hdel(key, ["one", "two"]) == 2


async def test_list(db, key):
    assert await db.list_lpop(key) is None
    assert await db.list_lpushx(key, [b"missing"]) == 0
    assert await db.list_rpush(key, [b"b", b"c"]) == 2
    assert await db.list_lpush(key, [b"a"]) == 3
    assert await db.list_rpushx(key, [b"d"]) == 4
    assert await db.list_llen(key) == 4
    assert await db.list_lindex(key, -1) == b"d"
    assert await db.list_lpos(key, b"b") == 1
    assert await db.list_lpos(key, b"b", count=2) == [1]
    assert await db.list_linsert(key, "before", b"b", b"insert") == 5
    assert await db.list_lset(key, 0, b"z") is None
    assert await db.list_lrem(key, 0, b"insert") == 1
    assert await db.list_ltrim(key, 0, 2) is None
    assert await db.list_lrange(key, 0, -1) == [b"z", b"b", b"c"]
    assert await db.list_lmove(key, key + "dst", "right", "left") == b"c"
    assert await db.list_lpop(key) == b"z"
    assert await db.list_rpop(key, count=2) == [b"b"]


async def test_set(db, key):
    assert await db.set_sadd(key, [b"a", b"b"]) == 2
    assert await db.set_sismember(key, b"a")
    assert await db.set_smismember(key, [b"a", b"missing"]) == [True, False]
    assert await db.set_scard(key) == 2
    assert set(await db.set_smembers(key)) == {b"a", b"b"}
    assert await db.set_srandmember(key) in (b"a", b"b")
    assert set(await db.set_srandmember(key, count=2)) == {b"a", b"b"}
    assert await db.set_sadd(key + "2", [b"b", b"c"]) == 2
    assert await db.set_sdiff([key, key + "2"]) == [b"a"]
    assert await db.set_sinter([key, key + "2"]) == [b"b"]
    assert set(await db.set_sunion([key, key + "2"])) == {b"a", b"b", b"c"}
    assert await db.set_sunionstore(key + "out", [key, key + "2"]) == 3
    cursor, members = await db.set_sscan(key + "out", 0)
    assert cursor == 0 and set(members) == {b"a", b"b", b"c"}
    assert await db.set_smove(key, key + "2", b"a")
    assert await db.set_srem(key + "2", [b"a"]) == 1
    assert await db.set_spop(key) == b"b"


async def test_sorted_set(db, key):
    assert await db.sorted_set_zadd(key, [(1.0, b"a"), (2.0, b"b"), (3.0, b"c")]) == 3
    assert await db.sorted_set_zrange(key, 0, -1) == [b"a", b"b", b"c"]
    assert await db.sorted_set_zrange(key, 0, 1, withscores=True) == [
        (b"a", 1.0),
        (b"b", 2.0),
    ]
    assert await db.sorted_set_zrevrange(key, 0, 0) == [b"c"]
    assert await db.sorted_set_zrangebyscore(key, "(1", "+inf") == [b"b", b"c"]
    assert await db.sorted_set_zscore(key, b"a") == 1.0
    assert await db.sorted_set_zscore(key, b"missing") is None
    assert await db.sorted_set_zrank(key, b"b") == 1
    assert await db.sorted_set_zrevrank(key, b"c") == 0
    assert await db.sorted_set_zcard(key) == 3
    assert await db.sorted_set_zcount(key, "1", "2") == 2
    assert await db.sorted_set_zincrby(key, 0.5, b"a") == 1.5
    cursor, members = await db.sorted_set_zscan(key, 0)
    assert cursor == 0 and dict(members) == {b"a": 1.5, b"b": 2.0, b"c": 3.0}
    await db.sorted_set_zadd(key + "out", [(1.5, b"a"), (2.0, b"b"), (3.0, b"c")])
    assert await db.sorted_set_zpopmin(key + "out") == [(b"a", 1.5)]
    assert await db.sorted_set_zpopmax(key + "out") == [(b"c", 3.0)]
    assert await db.sorted_set_zrem(key + "out", [b"b"]) == 1
    assert await db.sorted_set_zremrangebyscore(key, "1", "2") == 2
    assert await db.sorted_set_zremrangebyrank(key, 0, -1) == 1


async def test_geo(db, key):
    assert (
        await db.geo_geoadd(
            key,
            [(13.361389, 38.115556, b"Palermo"), (15.087269, 37.502669, b"Catania")],
        )
        == 2
    )
    assert await db.geo_geodist(
        key, b"Palermo", b"Catania", unit="km"
    ) == pytest.approx(166.2742, abs=0.01)
    positions = await db.geo_geopos(key, [b"Palermo", b"missing"])
    assert float(positions[0][0]) == pytest.approx(13.361389, abs=0.00001)
    assert positions[1] is None
    assert await db.geo_georadius(key, 13.361389, 38.115556, 1, unit="km") == [
        b"Palermo"
    ]
    assert await db.geo_georadiusbymember(key, b"Palermo", 1, unit="km") == [b"Palermo"]


async def test_streams(db, key):
    first = await db.stream_xadd(key, [("field", b"value")], id="1-0")
    assert first == b"1-0"
    await db.stream_xadd(key, [("field", b"next")], id="2-0")
    assert await db.stream_xlen(key) == 2
    assert await db.stream_xrange(key, "-", "+", count=1) == [
        [b"1-0", [b"field", b"value"]]
    ]
    assert (await db.stream_xrevrange(key, "+", "-", count=1))[0][0] == b"2-0"
    rows = await db.stream_xread([(key, "0-0")], count=1)
    assert rows == [[key.encode(), [[b"1-0", [b"field", b"value"]]]]]
    assert await db.stream_xgroup_create(key, "workers", id="0") is None
    rows = await db.stream_xreadgroup("workers", "worker1", [(key, ">")], count=1)
    assert rows[0][1][0][0] == b"1-0"
    assert (await db.stream_xpending(key, "workers"))[0] == 1
    assert (await db.stream_xclaim(key, "workers", "worker2", 0, ["1-0"]))[0][
        0
    ] == b"1-0"
    claimed = await db.stream_xautoclaim(
        key, "workers", "worker3", 0, "0-0", justid=True
    )
    assert claimed[1] == [b"1-0"]
    assert await db.stream_xack(key, "workers", ["1-0"]) == 1
    assert await db.stream_xgroup_destroy(key, "workers")
    assert await db.stream_xdel(key, ["1-0"]) == 1
    assert await db.stream_xtrim(key, maxlen=0) == 1


@pytest.mark.parametrize("pattern", [False, True])
async def test_pubsub_and_close(db, key, pattern):
    subscription = await (
        db.pubsub_psubscribe([key + "*"]) if pattern else db.pubsub_subscribe([key])
    )
    try:
        payload = "hello Redis 👋".encode()
        assert await db.pubsub_publish(key, payload) == 1
        assert await asyncio.wait_for(subscription.receive(), 2) == (
            key.encode(),
            payload,
        )
        waiting = asyncio.ensure_future(subscription.receive())
        await asyncio.sleep(0)
        assert await subscription.close() is None
        assert await asyncio.wait_for(waiting, 2) is None
        assert await subscription.receive() is None
    finally:
        await subscription.close()


async def test_read_only_handle(db, key):
    from encore.internal.runtime import EncoreError

    reader = db.read(primary=True)
    await db.write().string_set(key, b"ok")
    assert await reader.string_get(key) == b"ok"
    for method, args in [
        (reader.string_set, (key, b"no")),
        (reader.hash_hset, (key, [("x", b"y")])),
        (reader.generic_delete, ([key],)),
    ]:
        with pytest.raises(EncoreError, match="read-only"):
            await method(*args)
    with pytest.raises(EncoreError, match="read-only"):
        reader.write()
    with pytest.raises(EncoreError, match="read-only"):
        reader.connection_string()
    # Selecting a reader must not mutate the original handle.
    await db.string_set(key, b"still writable")


async def test_validation_and_server_errors(db, key):
    from encore.internal.runtime import EncoreError

    with pytest.raises(ValueError):
        await db.string_set(key, b"x", nx=True, xx=True)
    with pytest.raises(ValueError):
        await db.string_getex(key, ex=1, persist=True)
    with pytest.raises(ValueError):
        await db.bitmap_bitop("INVALID", key, [key])
    with pytest.raises(ValueError):
        await db.string_mget([])
    await db.list_rpush(key, [b"not a string"])
    with pytest.raises(EncoreError, match="WRONGTYPE"):
        await db.string_get(key)
