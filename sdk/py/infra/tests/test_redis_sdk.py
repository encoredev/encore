"""Public Redis handles, command delegation, and subscription lifecycle."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace
from typing import Any
from uuid import uuid4

import pytest
from opentelemetry import trace

from encore.storage import redis
from encore.storage.redis import Database, DatabaseRef, ReadOnlyDatabaseRef
from encore.storage.redis.pubsub import Message
from encore.tracing._context import active_ctx_bytes


class Native:
    def __init__(self):
        self.calls = []
        self.results: dict[str, Any] = {}

    def read(self, *, primary):
        self.calls.append(("read", (), {"primary": primary}))
        return self

    def write(self):
        self.calls.append(("write", (), {}))
        return self

    def __getattr__(self, name):
        async def call(*args, **kwargs):
            self.calls.append((name, args, kwargs))
            return self.results.get(name)

        return call


async def test_lazy_handles_and_context(monkeypatch):
    native = Native()
    lookups = []
    monkeypatch.setattr(
        redis,
        "runtime",
        lambda: SimpleNamespace(
            redis_database=lambda name: lookups.append(name) or native
        ),
    )
    db = Database("sessions")
    reader = db.read(primary=True)
    writer = db.write()
    strings = reader.string
    assert not lookups
    assert isinstance(reader, ReadOnlyDatabaseRef)
    assert isinstance(writer, DatabaseRef)
    # Use a real active OTel context, supplied when executing, not at creation.
    context = trace.SpanContext(123, 456, is_remote=False)
    with trace.use_span(trace.NonRecordingSpan(context)):
        expected = active_ctx_bytes()
        await strings.get("key")
        assert native.calls[-1] == ("string_get", ("key",), {"source": expected})
    await writer.string.set("key", b"value")
    await db.hash.hget("key", "field")
    assert lookups == ["sessions"]
    assert native.calls[0] == ("read", (), {"primary": True})
    assert native.calls[-1][2]["source"] is None


def test_read_only_interfaces_exclude_writes():
    db = Database("sessions")
    reader = db.read()
    writer = db.write()
    for family, method in [
        ("generic", "delete"),
        ("string", "set"),
        ("bitmap", "setbit"),
        ("hash", "hset"),
        ("json", "set"),
        ("list", "lpush"),
        ("set", "sadd"),
        ("sorted_set", "zadd"),
        ("geo", "geoadd"),
        ("stream", "xadd"),
        ("pubsub", "publish"),
    ]:
        assert not hasattr(getattr(reader, family), method)
        assert hasattr(getattr(db, family), method)
        assert hasattr(getattr(writer, family), method)
    assert not hasattr(reader, "connection_string")
    assert not hasattr(reader, "write")


async def test_json_serialization_and_replies():
    from encore.storage.redis import json

    native = Native()
    commands = json.Interface(lambda: native)  # ty: ignore[invalid-argument-type]
    await commands.strappend("doc", "$.hello", "!")
    assert native.calls[-1][1][-1] == '"!"'
    await commands.arrappend("doc", "$.items", 1, "x", None)
    assert native.calls[-1][1][-1] == ["1", '"x"', "null"]
    native.results.update(
        json_get=b'[1,{"x":2}]',
        json_mget=[b"[1]", None],
        json_arrpop=[b'"hello"', None],
        json_type=[b"object", None],
        json_objkeys=[[b"name"]],
        json_numincrby=b"[3.5]",
    )
    assert await commands.get("doc") == [1, {"x": 2}]
    assert await commands.mget("a", "b", path="$") == [[1], None]
    assert await commands.arrpop("doc") == ["hello", None]
    assert native.calls[-1][2]["index"] == -1
    assert await commands.type("doc") == ["object", None]
    assert await commands.objkeys("doc") == [["name"]]
    assert await commands.numincrby("doc", "$", 1.0) == [3.5]
    with pytest.raises(ValueError):
        await commands.set("doc", "$", float("nan"))


@pytest.mark.parametrize("count,size", [(130, 8), (6, 65536)])
async def test_subscription_burst_yields_and_preserves_order(count, size):
    db = Database("public-redis")
    channel = uuid4().hex
    async with await db.pubsub.subscribe(channel) as sub:
        payloads = [bytes([i]) * size for i in range(count)]
        pipe = db.pipeline()
        for payload in payloads:
            pipe.pubsub.publish(channel, payload)
        assert await pipe.execute() == [1] * count

        # Even with all messages queued, give other tasks a chance to run.
        ran = asyncio.Event()
        asyncio.get_running_loop().call_soon(ran.set)
        for payload in payloads:
            assert await sub.receive() == Message(channel.encode(), payload)
        assert ran.is_set()


async def test_subscription_close_interrupts_multiple_receivers():
    db = Database("public-redis")
    async with await db.pubsub.subscribe(uuid4().hex) as sub:
        waiting = [asyncio.create_task(sub.receive()) for _ in range(3)]
        await asyncio.sleep(0)
        await sub.close()
        assert await asyncio.wait_for(asyncio.gather(*waiting), 2) == [None] * 3


@pytest.mark.parametrize("pattern", [False, True])
async def test_subscription_iteration_and_exception_cleanup(pattern):
    db = Database("public-redis")
    channel = uuid4().hex
    sub = await (
        db.pubsub.psubscribe(channel + "*") if pattern else db.pubsub.subscribe(channel)
    )
    with pytest.raises(RuntimeError, match="body failed"):
        async with sub:
            await db.pubsub.publish(channel, "hello 👋".encode())
            message = await asyncio.wait_for(sub.__aiter__().__anext__(), 2)
            assert message == Message(channel.encode(), "hello 👋".encode())
            raise RuntimeError("body failed")
    assert await asyncio.wait_for(sub.receive(), 2) is None
    with pytest.raises(StopAsyncIteration):
        await asyncio.wait_for(sub.__anext__(), 2)
    await sub.close()


@pytest.mark.parametrize(
    "family,method,args,kwargs,native_args",
    [
        ("generic", "delete", ("a", "b"), {}, (("a", "b"),)),
        ("generic", "exists", ("a", "a"), {}, (("a", "a"),)),
        ("string", "mget", ("a", "b"), {}, (("a", "b"),)),
        (
            "string",
            "mset",
            (("a", "one"), ("b", 2)),
            {},
            ([("a", b"one"), ("b", b"2")],),
        ),
        ("hash", "hmget", ("h", "a", "b"), {}, ("h", ("a", "b"))),
        (
            "hash",
            "hset",
            ("h", ("a", "one"), ("b", 2)),
            {},
            ("h", [("a", b"one"), ("b", b"2")]),
        ),
        ("set", "sadd", ("s", "one", 2), {}, ("s", [b"one", b"2"])),
        ("set", "sunionstore", ("out", "a", "b"), {}, ("out", ("a", "b"))),
        ("list", "lpushx", ("l", "one", 2), {}, ("l", [b"one", b"2"])),
        ("list", "rpushx", ("l", "one", 2), {}, ("l", [b"one", b"2"])),
        (
            "sorted_set",
            "zadd",
            ("z", (1.5, "one"), (2.5, 2)),
            {"nx": True},
            ("z", [(1.5, b"one"), (2.5, b"2")]),
        ),
        (
            "sorted_set",
            "zunionstore",
            ("out", "a", "b"),
            {"weights": [2.0, 3.0]},
            ("out", ("a", "b")),
        ),
        (
            "geo",
            "geoadd",
            ("g", (1.0, 2.0, "one"), (3.0, 4.0, 2)),
            {},
            ("g", [(1.0, 2.0, b"one"), (3.0, 4.0, b"2")]),
        ),
        ("geo", "geohash", ("g",), {}, ("g", [])),
        ("geo", "geopos", ("g",), {}, ("g", [])),
        (
            "stream",
            "xread",
            (("a", "0-0"), ("b", "$")),
            {"count": 2},
            ((("a", "0-0"), ("b", "$")),),
        ),
        (
            "stream",
            "xadd",
            ("s", ("a", "one"), ("b", 2)),
            {"id": "1-0"},
            ("s", [("a", b"one"), ("b", b"2")]),
        ),
        (
            "stream",
            "xack",
            ("s", "group", "1-0", "2-0"),
            {},
            ("s", "group", ("1-0", "2-0")),
        ),
        (
            "stream",
            "xclaim",
            ("s", "group", "consumer", 0, "1-0", "2-0"),
            {"justid": True},
            ("s", "group", "consumer", 0, ("1-0", "2-0")),
        ),
        ("pubsub", "subscribe", ("a", "b"), {}, (("a", "b"),)),
        ("pubsub", "psubscribe", ("a:*", "b:*"), {}, (("a:*", "b:*"),)),
        ("bitmap", "bitop", ("OR", "out", "a", "b"), {}, ("OR", "out", ("a", "b"))),
        ("json", "get", ("doc",), {"paths": None}, ("doc",)),
        ("json", "get", ("doc", "$.a", "$.b"), {"paths": ("$.a", "$.b")}, ("doc",)),
        ("json", "mget", ("a", "b"), {"path": "$"}, (("a", "b"), "$")),
        (
            "json",
            "mset",
            (("a", "$", [1, 2]), ("b", "$", None)),
            {},
            ([("a", "$", "[1,2]"), ("b", "$", "null")],),
        ),
        (
            "json",
            "arrinsert",
            ("doc", "$", 0, [1, 2], None),
            {},
            ("doc", "$", 0, ["[1,2]", "null"]),
        ),
    ],
)
async def test_variadic_command_arguments(family, method, args, kwargs, native_args):
    """Keep argument grouping, order, encoding, and options across the boundary."""
    from importlib import import_module

    native = Native()
    native_method = f"{family}_{method}"
    native.results[native_method] = []
    interface = import_module(f"encore.storage.redis.{family}").Interface(
        lambda: native
    )
    call_kwargs = dict(kwargs)
    if family == "json" and method == "get":
        del call_kwargs["paths"]  # Paths are positional in the public API.
    await getattr(interface, method)(*args, **call_kwargs)
    name, actual_args, actual_kwargs = native.calls[-1]
    assert name == native_method
    assert actual_args == native_args
    for key, value in kwargs.items():
        if family == "json" and method == "mget" and key == "path":
            continue  # The native method takes path positionally.
        assert actual_kwargs[key] == value


class FailingBatch:
    """A native batch handle whose commands queue and whose execution fails."""

    def __init__(self, error: BaseException):
        self.error = error
        self.queued = 0

    def __getattr__(self, name):
        def queue(*args, **kwargs):
            self.queued += 1
            return self.queued - 1

        return queue

    async def execute_batch(self, atomic, *, source):
        raise self.error


@pytest.mark.parametrize(
    "error", [ConnectionError("connection reset"), asyncio.CancelledError()]
)
async def test_a_failed_batch_leaves_no_result_unresolved(error):
    pipe = redis.Pipeline(FailingBatch(error))  # ty: ignore[invalid-argument-type]
    hits = pipe.string.incr("hits")
    with pytest.raises(type(error)):
        await pipe.execute()
    with pytest.raises(
        RuntimeError, match="whether the command ran is unknown"
    ) as raised:
        _ = hits.value
    assert raised.value.__cause__ is error
    assert len(pipe) == 0
