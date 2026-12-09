"""Public Redis value codecs, typed reads, and metadata preservation."""

from __future__ import annotations

import asyncio
import json
import math
import sys
from dataclasses import dataclass
from typing import TYPE_CHECKING
from uuid import uuid4

import pytest

from encore.storage.redis import Database, RedisValue, Value
from encore.storage.redis import _responses, geo, hash, stream
from encore.storage.redis._values import encode
from test_redis_sdk import Native


@dataclass
class User:
    """Structural protocol implementation: no RedisValue base class."""

    name: str

    def encode(self) -> bytes:
        return json.dumps({"name": self.name}).encode("utf-8")

    @classmethod
    def decode(cls, data: bytes) -> User:
        return cls(**json.loads(data))


@pytest.fixture
async def redis_values():
    db = Database("public-redis")
    key = "values:" + uuid4().hex
    yield db, key
    await db.generic.delete(key, key + ":other", key + ":missing")


@pytest.mark.parametrize(
    "value", [b"\x00\xff", "héllo 👋", 0, -123, 1.5, -2.75, User("Ada")]
)
async def test_string_round_trip_and_default_bytes(redis_values, value):
    db, key = redis_values
    await db.string.set(key, value)
    assert await db.string.get(key) == encode(value)
    assert await db.read().string.get[type(value)](key) == value
    assert await db.string.get[type(value)](key + ":missing") is None
    assert await db.string.mget[type(value)](key, key + ":missing") == [
        value,
        None,
    ]
    assert await db.string.getex[type(value)](key, ex=60) == value
    assert await db.string.getdel[type(value)](key) == value
    assert await db.string.get(key) is None


async def test_string_updates_and_set_status(redis_values):
    db, key = redis_values
    await db.string.mset((key, 12), (key + ":other", "34"))
    assert await db.string.mget[int](key, key + ":other") == [12, 34]
    assert await db.string.set[int](key, "next", get=True) == 12
    assert await db.string.set(key, "ignored", nx=True) is None
    assert await db.string.set(key + ":missing", "created", nx=True) == b"OK"
    await db.string.append(key, "!")
    await db.string.setrange(key, 0, "N")
    assert await db.string.getrange[str](key, 0, -1) == "Next!"
    await db.string.setex(key, 30, 5)
    assert await db.string.incr(key) == 6
    await db.string.psetex(key, 30000, User("Ada"))
    assert await db.string.get[User](key) == User("Ada")
    assert not await db.string.setnx(key, User("Grace"))
    assert not await db.string.msetnx((key, 0))


async def test_list_values_and_pop_shapes(redis_values):
    db, key = redis_values
    await db.list.rpush(key, User("Ada"), User("Grace"))
    assert await db.list.lrange[User](key, 0, -1) == [
        User("Ada"),
        User("Grace"),
    ]
    assert await db.list.lindex[User](key, 0) == User("Ada")
    assert await db.list.lpos(key, User("Grace")) == 1
    await db.list.linsert(key, "before", User("Grace"), User("Lin"))
    await db.list.lset(key, 0, User("Jo"))
    assert await db.list.lrem(key, 1, User("Lin")) == 1
    assert await db.list.lmove[User](key, key + ":other", "right", "left") == User(
        "Grace"
    )
    assert await db.list.lpop[User](key) == User("Jo")
    assert await db.list.rpop[User](key + ":other", count=2) == [User("Grace")]
    assert await db.list.rpop[User](key, count=2) is None
    await db.list.lpush(key, 1, 2)
    await db.list.lpushx(key, 3)
    await db.list.rpushx(key, 0)
    assert await db.list.lrange[int](key, 0, -1) == [3, 2, 1, 0]


@pytest.mark.parametrize("command", ["lpush", "rpush"])
async def test_variadic_list_push_preserves_values_and_order(redis_values, command):
    db, key = redis_values
    push = getattr(db.list, command)
    assert await push(key, b"first") == 1
    values = ["héllo", 42, User("Ada")]
    assert await push(key, *values) == 4
    expected = [b"first", *(encode(value) for value in values)]
    if command == "lpush":
        expected.reverse()
    assert await db.list.lrange(key, 0, -1) == expected


async def test_hash_values_leave_field_names_as_bytes(redis_values):
    db, key = redis_values
    await db.hash.hset(key, ("user", User("Ada")))
    await db.hash.hsetnx(key, "other", User("Grace"))
    assert await db.hash.hget[User](key, "user") == User("Ada")
    assert await db.hash.hmget[User](key, "user", "missing") == [
        User("Ada"),
        None,
    ]
    expected = {b"user": User("Ada"), b"other": User("Grace")}
    assert await db.hash.hgetall[User](key) == expected
    assert await db.hash.hscan[User](key, 0) == (0, expected)
    assert sorted(v.name for v in await db.hash.hvals[User](key)) == [
        "Ada",
        "Grace",
    ]
    assert set(await db.hash.hkeys(key)) == {b"user", b"other"}


async def test_hash_field_names_alone_are_decoded_as_values(redis_values):
    db, key = redis_values
    await db.hash.hset(key, ("user", "Ada"), ("other", "Grace"))
    assert set(await db.hash.hkeys[str](key)) == {"user", "other"}
    assert await db.hash.hrandfield[str](key) in ("user", "other")
    assert set(await db.hash.hrandfield[str](key, count=2)) == {"user", "other"}
    assert await db.hash.hrandfield[str](key + ":missing") is None
    # Plain calls keep them as bytes, and beside values they stay bytes.
    assert await db.hash.hrandfield(key) in (b"user", b"other")
    pairs = await db.hash.hrandfield[str](key, count=2, withvalues=True)
    flat = [x for pair in pairs for x in pair] if isinstance(pairs[0], list) else pairs
    assert dict(zip(flat[::2], flat[1::2])) == {b"user": "Ada", b"other": "Grace"}


async def test_set_members_and_predicates(redis_values):
    db, key = redis_values
    await db.set.sadd(key, 1, 2)
    assert await db.set.sismember(key, 1)
    assert await db.set.smismember(key, 1, 3) == [True, False]
    assert set(await db.set.smembers[int](key)) == {1, 2}
    assert set(await db.set.sunion[int](key)) == {1, 2}
    assert set(await db.set.sinter[int](key)) == {1, 2}
    assert set(await db.set.sdiff[int](key, key + ":missing")) == {1, 2}
    cursor, members = await db.set.sscan[int](key, 0)
    assert cursor == 0 and set(members) == {1, 2}
    assert await db.set.srandmember[int](key) in (1, 2)
    assert await db.set.smove(key, key + ":other", 1)
    assert await db.set.spop[int](key + ":other") == 1
    assert await db.set.spop[int](key, count=2) == [2]
    assert await db.set.srem(key, 2) == 0


async def test_sorted_set_members_leave_scores_numeric(redis_values):
    db, key = redis_values
    await db.sorted_set.zadd(key, (1.5, User("Ada")), (2.5, User("Grace")))
    assert await db.sorted_set.zscore(key, User("Ada")) == 1.5
    assert await db.sorted_set.zrank(key, User("Ada")) == 0
    assert await db.sorted_set.zrevrank(key, User("Ada")) == 1
    assert await db.sorted_set.zrange[User](key, 0, -1) == [
        User("Ada"),
        User("Grace"),
    ]
    expected = [(User("Ada"), 1.5), (User("Grace"), 2.5)]
    assert (
        await db.sorted_set.zrangebyscore[User](key, "-inf", "+inf", withscores=True)
        == expected
    )
    assert await db.sorted_set.zrevrange[User](key, 0, -1, withscores=True) == list(
        reversed(expected)
    )
    assert await db.sorted_set.zscan[User](key, 0) == (0, expected)
    assert await db.sorted_set.zrandmember[User](key) in [
        User("Ada"),
        User("Grace"),
    ]
    assert await db.sorted_set.zincrby(key, 1, User("Ada")) == 2.5
    assert await db.sorted_set.zpopmin[User](key) == [(User("Ada"), 2.5)]
    assert await db.sorted_set.zpopmax[User](key) == [(User("Grace"), 2.5)]
    assert await db.sorted_set.zrem(key, User("Ada")) == 0


async def test_geo_member_encoding_and_decoding(redis_values):
    db, key = redis_values
    await db.geo.geoadd(key, (13.361389, 38.115556, User("Palermo")))
    assert await db.geo.geodist(key, User("Palermo"), User("Palermo")) == 0
    assert await db.geo.geopos(key, User("Palermo"))
    assert await db.geo.georadius[User](key, 13.361389, 38.115556, 1, unit="km") == [
        User("Palermo")
    ]
    assert await db.geo.georadiusbymember[User](key, User("Palermo"), 1, unit="km") == [
        User("Palermo")
    ]


async def test_stream_values_leave_ids_keys_and_fields_as_bytes(redis_values):
    db, key = redis_values
    entry_id = await db.stream.xadd(key, ("user", User("Ada")))
    entry = [entry_id, [b"user", User("Ada")]]
    assert await db.stream.xrange[User](key, "-", "+") == [entry]
    assert await db.stream.xrevrange[User](key, "+", "-") == [entry]
    assert await db.stream.xread[User]((key, "0-0")) == [[key.encode(), [entry]]]
    await db.stream.xgroup_create(key, "group", id="0-0")
    assert await db.stream.xreadgroup[User]("group", "consumer", (key, ">")) == [
        [key.encode(), [entry]]
    ]
    assert await db.stream.xclaim[User](
        key, "group", "other", 0, entry_id.decode()
    ) == [entry]
    assert (await db.stream.xautoclaim[User](key, "group", "consumer", 0, "0-0"))[
        1
    ] == [entry]


@pytest.mark.parametrize("pattern", [False, True])
async def test_pubsub_decodes_only_payload_and_closes(redis_values, pattern):
    db, channel = redis_values
    sub = await (
        db.pubsub.psubscribe[User](channel + "*")
        if pattern
        else db.pubsub.subscribe[User](channel)
    )
    async with sub:
        await db.pubsub.publish(channel, User("Ada"))
        message = await asyncio.wait_for(sub.__anext__(), 2)
        assert message.channel == channel.encode()
        assert message.payload == User("Ada")
    assert await sub.receive() is None


async def test_decode_errors_are_distinct_from_missing_and_mutations_are_not_rolled_back(
    redis_values,
):
    db, key = redis_values
    await db.string.set(key, b"\xff")
    with pytest.raises(UnicodeDecodeError):
        await db.string.get[str](key)
    with pytest.raises(ValueError):
        await db.string.get[int](key)
    with pytest.raises(UnicodeDecodeError):
        await db.string.getdel[str](key)
    assert await db.string.get[str](key) is None
    await db.string.set(key, b"not json")
    with pytest.raises(json.JSONDecodeError):
        await db.string.get[User](key)


async def test_invalid_values_and_decoder_fail_before_writing(redis_values):
    db, key = redis_values

    class Broken:
        def encode(self):
            return "not bytes"

    for value in [True, False, object(), Broken()]:
        with pytest.raises(TypeError):
            await db.string.mset((key, b"valid"), (key + ":other", value))
        assert await db.string.get(key) is None
    await db.string.set(key, "original")
    with pytest.raises(TypeError):
        await db.string.getdel[bool](key)
    with pytest.raises(ValueError, match="requires get=True"):
        await db.string.set[str](key, "replacement")
    assert await db.string.get[str](key) == "original"


@pytest.mark.parametrize(
    "reply", [[b"field", b"42"], [[b"field", b"42"]], {b"field": b"42"}]
)
async def test_hash_raw_reply_shapes(reply):
    native = Native()
    native.results["hash_hrandfield"] = reply
    commands = hash.Interface(lambda: native)  # ty: ignore[invalid-argument-type]
    result = await commands.hrandfield[int]("key", count=1, withvalues=True)
    if isinstance(reply, dict):
        assert result == {b"field": 42}
    elif isinstance(reply[0], list):
        assert result == [[b"field", 42]]
    else:
        assert result == [b"field", 42]


async def test_geo_decoding_preserves_metadata_and_store_count():
    native = Native()
    native.results["geo_geosearch"] = [[b"42", b"1.2", 123, [b"13.1", b"38.1"]]]
    native.results["geo_georadius"] = 1
    native.results["geo_geohash"] = [b"sqc8b49rny0"]
    commands = geo.Interface(lambda: native)  # ty: ignore[invalid-argument-type]
    assert await commands.geohash("key", 42) == [b"sqc8b49rny0"]
    assert native.calls[-1][1] == ("key", [b"42"])
    assert await commands.geosearch[int](
        "key",
        member=42,
        radius=1,
        withdist=True,
        withcoord=True,
        withhash=True,
    ) == [[42, b"1.2", 123, [b"13.1", b"38.1"]]]
    assert await commands.georadius[int]("key", 13, 38, 1, store="other") == 1


@pytest.mark.parametrize("resp3", [False, True])
async def test_stream_decoding_preserves_protocol_shape(resp3):
    native = Native()
    raw_entries = [[b"1-0", [b"field", b"42"]], [b"2-0", None]]
    decoded_entries = [[b"1-0", [b"field", 42]], [b"2-0", None]]
    native.results["stream_xread"] = (
        {b"key": raw_entries} if resp3 else [[b"key", raw_entries]]
    )
    commands = stream.Interface(lambda: native)  # ty: ignore[invalid-argument-type]
    expected = {b"key": decoded_entries} if resp3 else [[b"key", decoded_entries]]
    assert await commands.xread[int](("key", "0-0")) == expected
    info = {
        b"first-entry": raw_entries[0],
        b"last-entry": None,
        b"length": 2,
        b"entries": raw_entries,
        b"groups": [[b"name", b"group"]],
    }
    info_expected = {
        **info,
        b"first-entry": decoded_entries[0],
        b"entries": decoded_entries,
    }
    if not resp3:
        info = [part for pair in info.items() for part in pair]
        info_expected = [part for pair in info_expected.items() for part in pair]
    native.results["stream_xinfo_stream"] = info
    assert await commands.xinfo_stream[int]("key", full=True) == info_expected
    assert _responses.autoclaim([b"0-0", [b"1-0"], [b"3-0"]], int, True) == [
        b"0-0",
        [b"1-0"],
        [b"3-0"],
    ]


if TYPE_CHECKING:
    from typing_extensions import assert_type

    from encore.storage.redis.pubsub import Message, Subscription

    async def check_inferred_types(db: Database) -> None:
        value: RedisValue = User("Ada")
        encoded: Value = value
        await db.string.set("key", encoded)
        assert_type(await db.string.get("key"), bytes | None)
        assert_type(await db.string.get[str]("key"), str | None)
        assert_type(await db.string.get[int]("key"), int | None)
        await db.string.set("key", 1.5)
        assert_type(await db.string.get[float]("key"), float | None)
        assert_type(await db.list.lrange[float]("key", 0, -1), list[float])
        assert_type(await db.hash.hgetall[float]("key"), dict[bytes, float])
        assert_type(await db.hash.hkeys("key"), list[bytes])
        assert_type(await db.hash.hkeys[str]("key"), list[str])
        assert_type(await db.string.get[User]("key"), User | None)
        assert_type(
            await db.string.set[User]("key", User("Ada"), get=True), User | None
        )
        assert_type(await db.string.mget[User]("key"), list[User | None])
        assert_type(await db.list.lrange[User]("key", 0, -1), list[User])
        assert_type(await db.hash.hgetall[User]("key"), dict[bytes, User])
        assert_type(await db.set.smembers[User]("key"), list[User])
        assert_type(await db.sorted_set.zpopmin[User]("key"), list[tuple[User, float]])
        sub = await db.pubsub.subscribe[User]("channel")
        assert_type(sub, Subscription[User])
        assert_type(await sub.receive(), Message[User] | None)
        assert_type(await db.pubsub.subscribe("channel"), Subscription[bytes])


async def test_pubsub_decode_failure_closes_context(redis_values):
    db, channel = redis_values
    sub = await db.pubsub.subscribe[User](channel)
    with pytest.raises(json.JSONDecodeError):
        async with sub:
            await db.pubsub.publish(channel, b"not json")
            await asyncio.wait_for(sub.receive(), 2)
    assert await sub.receive() is None


@pytest.mark.parametrize("withscores", [False, True])
async def test_sorted_set_random_member_collection_shapes(redis_values, withscores):
    db, key = redis_values
    await db.sorted_set.zadd(key, (1.0, 42))
    result = await db.sorted_set.zrandmember[int](key, count=1, withscores=withscores)
    assert result == ([(42, 1.0)] if withscores else [42])
    assert (
        await db.sorted_set.zrandmember[User](key, count=0, withscores=withscores) == []
    )


async def test_typed_commands_are_lazy_independent_and_capture_call_context(
    monkeypatch,
):
    from types import SimpleNamespace

    from opentelemetry import trace

    from encore.storage import redis
    from encore.tracing._context import active_ctx_bytes

    native = Native()
    lookups = []
    monkeypatch.setattr(
        redis,
        "runtime",
        lambda: SimpleNamespace(
            redis_database=lambda name: lookups.append(name) or native,
        ),
    )
    reader = Database("sessions").read()
    getter = reader.string.get
    users = getter[User]
    text = getter[str]
    assert not lookups
    assert not native.calls
    native.results["string_get"] = User("Ada").encode()
    assert await users("user") == User("Ada")
    assert await text("user") == User("Ada").encode().decode()
    assert await getter("user") == User("Ada").encode()
    assert lookups == ["sessions"]
    context = trace.SpanContext(123, 456, is_remote=False)
    with trace.use_span(trace.NonRecordingSpan(context)):
        expected = active_ctx_bytes()
        await users("user")
        assert native.calls[-1] == ("string_get", ("user",), {"source": expected})


@pytest.mark.parametrize(
    "value",
    [
        0.0,
        -0.0,
        0.1,
        1e-100,
        1e100,
        sys.float_info.max,
        sys.float_info.min,
        5e-324,
        float("inf"),
        float("-inf"),
        float("nan"),
    ],
)
async def test_float_roundtrip_preserves_representation(redis_values, value):
    db, key = redis_values
    await db.string.set(key, value)
    assert await db.string.get(key) == repr(value).encode("ascii")
    decoded = await db.string.get[float](key)
    assert isinstance(decoded, float)
    if math.isnan(value):
        assert math.isnan(decoded)
    else:
        assert decoded.hex() == value.hex()


async def test_float_values_work_with_redis_numeric_commands(redis_values):
    db, key = redis_values
    await db.string.set(key, 1.25)
    assert await db.string.incrbyfloat(key, 0.5) == 1.75
    assert await db.string.get[float](key) == 1.75
    await db.hash.hset(key + ":other", ("balance", 2.5))
    assert await db.hash.hincrbyfloat(key + ":other", "balance", 0.25) == 2.75
    assert await db.hash.hget[float](key + ":other", "balance") == 2.75


async def test_float_collection_values_and_invalid_decoding(redis_values):
    db, key = redis_values
    await db.list.rpush(key, 1.25, -2.5)
    assert await db.list.lrange[float](key, 0, -1) == [1.25, -2.5]
    await db.string.set(key + ":other", b"not a number")
    with pytest.raises(ValueError):
        await db.string.get[float](key + ":other")
    assert await db.string.get[float](key + ":missing") is None
