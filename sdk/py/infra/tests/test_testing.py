"""encore.testing and the pytest plugin, over a fake of the runtime's test scope.

The runtime is in test mode only under `encore test` or a test runner talking
to the daemon, which these tests have none of: they pretend it is, and give
each test a scope whose runtime half is a fake.
"""

import contextvars
import dataclasses
import enum
import json
import os
import subprocess
import sys
import textwrap
import threading
from datetime import datetime, timedelta, timezone
from typing import Any, Iterator, Optional, cast

import pytest
from opentelemetry import context, trace
from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags

from encore import env as encore_env, pubsub, testing
from encore.config import Config
from encore.internal import reqfields, testscope
from encore.internal.lazy import Lazy
from encore.internal.runtime import _native
from encore.internal.testscope import NOT_SYSTEM, NOT_TESTING, Scope
from encore.secrets import Secret
from encore.clients import _propagate
from encore.storage import clickhouse, objects, postgres, redis
from encore.testing import system


class FakeMessage:
    def __init__(self, id: str, data: bytes, attributes: dict, attempt: int):
        self.id = id
        self.data = data
        self.attributes = attributes
        self.delivery_attempt = attempt
        self.publish_time = datetime.now(timezone.utc)
        self.ordering_key = None
        self.span_context = None
        self.tracestate = ""


class FakeHandle:
    def with_access(self, access):
        return FakeHandle()


class FakeScope:
    """The runtime's half of a test scope."""

    def __init__(self) -> None:
        self.published_: dict[str, list[FakeMessage]] = {}
        # (topic, subscription) -> (next index, failed attempts)
        self.cursors: dict[tuple[str, str], tuple[int, int]] = {}
        self.secrets: dict[str, bytes] = {}
        self.configs: dict[tuple[bool, str], str] = {}
        self.fixture: Any = "unset"
        self.ended = False
        self.made: list[tuple[str, str]] = []
        # A system test's: what it carries, how it waited and read, and how
        # it ended.
        self.carry: Optional[tuple[str, Optional[tuple[bytes, str]]]] = None
        self.waits: list[Optional[float]] = []
        self.reads: list[tuple[bool, Optional[float]]] = []
        self.recorded = "{}"
        self.outcome: Optional[str] = None

    def sql_database(self, name):
        self.made.append(("database", name))
        return FakeHandle()

    def clickhouse_database(self, name):
        self.made.append(("clickhouse", name))
        return FakeHandle()

    def bucket(self, name):
        self.made.append(("bucket", name))
        return object()

    def redis_database(self, name):
        self.made.append(("redis", name))
        return object()

    def record_published(self, topic, payload, attributes, ordering_key=None):
        messages = self.published_.setdefault(topic, [])
        id = f"m{len(messages)}"
        messages.append(FakeMessage(id, payload, attributes, 1))
        return id

    def published(self, topic):
        return list(self.published_.get(topic, []))

    def next_delivery(self, topic, subscription):
        at, failed = self.cursors.get((topic, subscription), (0, 0))
        messages = self.published_.get(topic, [])
        if at >= len(messages):
            return None
        m = messages[at]
        return FakeMessage(m.id, m.data, m.attributes, failed + 1)

    def settle_delivery(self, topic, subscription, handled):
        at, failed = self.cursors.get((topic, subscription), (0, 0))
        self.cursors[(topic, subscription)] = (
            (at + 1, 0) if handled else (at, failed + 1)
        )

    def set_secret(self, name, value):
        self.secrets[name] = value

    def secret(self, name):
        return self.secrets.get(name)

    def set_config(self, name, value):
        if "invalid" in json.loads(value):
            raise ValueError(
                f"the value for config {name!r} does not satisfy its schema"
            )
        self.configs[name] = value
        return value

    def use_fixture(self, name):
        self.fixture = name

    def carried(self):
        return self.carry

    def headers(self):
        if self.carry is None:
            return []
        return [(FIELD_HEADER, self.carry[0]), *TRACE_HEADERS.items()]

    def settled(self, timeout=None):
        self.waits.append(timeout)

    def telemetry(self, settle, timeout=None):
        self.reads.append((settle, timeout))
        return self.recorded

    def set_outcome(self, outcome):
        self.outcome = outcome

    def end(self):
        self.ended = True


@pytest.fixture
def in_test(monkeypatch) -> Iterator[Scope]:
    """A test, as if the process ran tests."""
    monkeypatch.setattr(testscope, "_testing", True)
    scope = fake_scope("a test")
    with scope:
        yield scope


#: What a system test carries: its id, as the field's value, and its span.
TEST_ID = "0123456789abcdef"
FIELD = reqfields.encode(TEST_ID)
FIELD_HEADER = "x-encore-meta-ctx-encore-test"
SPAN = bytes([1]) * 16 + bytes([2]) * 8 + b"\x01"
TRACE_HEADERS = {
    "traceparent": f"00-{'01' * 16}-{'02' * 8}-01",
    "tracestate": "encore=rc",
}


@pytest.fixture
def in_system_test(monkeypatch) -> Iterator[Scope]:
    """A system test, as if the process ran against the app's test session."""
    monkeypatch.setattr(testscope, "_testing", True)
    monkeypatch.setattr(testscope, "_system", True)
    # No test but the one entered: the plugin's has no runtime to begin it.
    monkeypatch.setattr(testscope, "_process", None)
    scope = fake_scope("a system test")
    native(scope).carry = (FIELD, (SPAN, "encore=rc"))
    with scope:
        yield scope


def fake_scope(name: str) -> Scope:
    return Scope(name, native=cast(Any, FakeScope()))


def native(scope: Scope) -> FakeScope:
    return cast(FakeScope, scope._native)


async def test_tasks_entering_one_scope_each_leave_their_own(monkeypatch):
    # Two tasks in the same scope, the first leaving while the second is in
    # it: each restores what its own context had.
    import asyncio

    monkeypatch.setattr(testscope, "_testing", True)
    scope = fake_scope("shared")
    before = testscope._entered.get()
    first_in, second_in, first_out = asyncio.Event(), asyncio.Event(), asyncio.Event()

    async def first() -> Optional[Scope]:
        with scope:
            first_in.set()
            await second_in.wait()
        first_out.set()
        return testscope._entered.get()

    async def second() -> Optional[Scope]:
        await first_in.wait()
        with scope:
            second_in.set()
            await first_out.wait()
            assert testscope.current() is scope
        return testscope._entered.get()

    assert await asyncio.gather(first(), second()) == [before, before]


def test_helpers_need_test_mode():
    with pytest.raises(RuntimeError, match=NOT_TESTING):
        testing.current()
    with pytest.raises(RuntimeError, match=NOT_TESTING):
        testing.published(pubsub.Topic("orders"))
    with pytest.raises(RuntimeError, match=NOT_TESTING):
        testing.set_secret(Secret[str]("ApiKey"), "x")


def test_the_plugin_begins_each_test():
    scope = testscope.current()
    assert scope is not None
    assert scope.name is not None and scope.name.endswith(
        "test_the_plugin_begins_each_test"
    )


def test_resources_have_a_handle_per_test(in_test):
    db = postgres.Database("orders")
    bucket = objects.Bucket("uploads")
    cache = redis.Database("cache")
    handle = db._handle.get()
    assert db._handle.get() is handle
    assert bucket._impl is bucket._impl
    cache._handle.get()
    assert native(in_test).made == [
        ("database", "orders"),
        ("bucket", "uploads"),
        ("redis", "cache"),
    ]

    other = fake_scope("another test")
    with other:
        assert db._handle.get() is not handle
    # A view of the database is the test's too.
    assert db._reader.get() is not None


def test_clickhouse_databases_have_a_handle_per_test(in_test):
    db = clickhouse.Database("events")
    handle = db._handle.get()
    assert db._handle.get() is handle
    assert native(in_test).made == [("clickhouse", "events")]
    with fake_scope("another test"):
        assert db._handle.get() is not handle
    # Its other access levels' handles are the test's too.
    assert db._reader.get() is not None
    assert db._admin.get() is not None


def test_a_resource_used_outside_a_test_says_why_not(monkeypatch):
    monkeypatch.setattr(testscope, "_testing", True)
    monkeypatch.setattr(testscope, "_process", None)
    db = postgres.Database("orders")
    with pytest.raises(RuntimeError, match="database 'orders' was used outside a test"):
        db._handle.get()
    with pytest.raises(RuntimeError, match="testing.Fixture"):
        db.read()._queries.get_handle()
    events = clickhouse.Database("events")
    with pytest.raises(
        RuntimeError, match="ClickHouse database 'events' was used outside a test"
    ):
        events._handle.get()


async def test_publishing_is_recorded(in_test):
    topic = pubsub.Topic("orders")
    first = await topic.publish({"id": 1}, {"region": "eu"})
    batch = await topic.publish_batch([pubsub.BatchMessage({"id": 2})])
    published = testing.published(topic)
    assert [m.id for m in published] == [first, *batch]
    assert [m.data for m in published] == [{"id": 1}, {"id": 2}]
    assert published[0].attributes == {
        "region": "eu",
        pubsub.CONTENT_TYPE_ATTRIBUTE: "application/json",
    }
    # Through a reference too.
    assert len(testing.published(topic.ref(pubsub.Publisher))) == 2


async def test_deliver_stops_at_a_failure_and_hands_it_over_again(in_test, monkeypatch):
    monkeypatch.setattr(pubsub, "_subscriptions", [])
    topic = pubsub.Topic("orders")
    seen = []

    async def handle(msg):
        seen.append((msg.data["id"], msg.delivery_attempt))
        if msg.data["id"] == 1 and msg.delivery_attempt == 1:
            raise ValueError("first attempt fails")

    sub = pubsub.Subscription(topic, "fulfil", handler=handle)
    await topic.publish({"id": 1})
    await topic.publish({"id": 2})
    with pytest.raises(ValueError, match="first attempt"):
        await testing.deliver(sub)
    assert await testing.deliver(sub) == 2
    assert await testing.deliver(sub) == 0
    assert seen == [(1, 1), (1, 2), (2, 1)]


async def test_deliver_refuses_a_handler_that_publishes_for_ever(in_test, monkeypatch):
    monkeypatch.setattr(pubsub, "_subscriptions", [])
    monkeypatch.setattr(_native, "MAX_DELIVERIES", 3)
    topic = pubsub.Topic("orders")

    async def handle(msg):
        await topic.publish(msg.data)

    sub = pubsub.Subscription(topic, "loop", handler=handle)
    await topic.publish({"id": 1})
    with pytest.raises(RuntimeError, match="still handed more"):
        await testing.deliver(sub)


def test_set_secret_lasts_for_the_test(in_test):
    secret = Secret[str]("StripeKey")
    testing.set_secret(secret, "sk_test")
    assert secret.value == "sk_test"
    with fake_scope("another test"):
        # The tests' runtime is on GCP, where an unset secret is an error.
        with pytest.raises(KeyError):
            _ = secret.value


@dataclasses.dataclass
class Flags:
    new_checkout: bool = False
    wait: Optional[timedelta] = None


def test_set_config_takes_an_instance_or_its_json(in_test):
    flags = Config[Flags]("flags", scope="shared")
    assert flags.value == Flags(new_checkout=True)
    testing.set_config(flags, Flags(wait=timedelta(seconds=1.5)))
    assert native(in_test).configs == {"flags": '{"wait": "1500000us"}'}
    assert flags.value == Flags(wait=timedelta(seconds=1.5))
    testing.set_config(flags, {"new_checkout": True})
    assert flags.value == Flags(new_checkout=True)
    with pytest.raises(ValueError, match="schema"):
        testing.set_config(flags, {"invalid": True})
    with fake_scope("another test"):
        assert flags.value == Flags(new_checkout=True)


@pytest.mark.parametrize("value", [float("nan"), float("inf"), float("-inf")])
def test_set_config_refuses_nan_and_infinity(in_test, value):
    # JSON has no form for them: the runtime is never handed one.
    flags = Config[Flags]("flags", scope="shared")
    with pytest.raises(ValueError, match="JSON compliant"):
        testing.set_config(flags, {"ratio": value})
    assert native(in_test).configs == {}


class Color(enum.Enum):
    RED = "red"


@dataclasses.dataclass
class WithEverything:
    color: Color
    wait: timedelta
    key: Secret[str] = dataclasses.field(default_factory=lambda: Secret[str]("Key"))
    nested: Optional[dict] = None


def test_a_config_value_s_json_form():
    value = WithEverything(Color.RED, timedelta(minutes=1), nested={"a": (1, 2)})
    assert testing._json_form(value) == {
        "color": "red",
        "wait": "60000000us",
        "nested": {"a": [1, 2]},
    }
    # A field with its default is left out, as a file would.
    assert testing._json_form(WithEverything(Color.RED, timedelta(0))) == {
        "color": "red",
        "wait": "0us",
    }


def test_a_system_test_s_httpx_client_has_no_time_limit(in_system_test, monkeypatch):
    import httpx

    from encore.clients import httpx as clients

    monkeypatch.setattr(
        encore_env,
        "service",
        lambda name: encore_env.ServiceMeta(name, "http://127.0.0.1:1"),
    )
    # A call waits for its service to start: httpx's 5 seconds are not it.
    assert clients.service_client("orders").timeout == httpx.Timeout(None)
    with clients.sync_service_client("orders") as client:
        assert client.timeout == httpx.Timeout(None)
    # A limit the test sets is the client's.
    assert clients.service_client("orders", timeout=2).timeout == httpx.Timeout(2)
    with clients.sync_service_client("orders", timeout=None) as client:
        assert client.timeout == httpx.Timeout(None)


def test_an_httpx_client_outside_a_system_test_keeps_httpx_s_limit(
    in_test, monkeypatch
):
    import httpx

    from encore.clients import httpx as clients

    monkeypatch.setattr(
        encore_env,
        "service",
        lambda name: encore_env.ServiceMeta(name, "http://127.0.0.1:1"),
    )
    monkeypatch.setattr(testscope, "_system", False)
    assert clients.service_client("orders").timeout == httpx.Timeout(5.0)


async def test_system_helpers_need_a_system_test(in_test):
    with pytest.raises(RuntimeError, match=NOT_SYSTEM):
        await system.settled()
    with pytest.raises(RuntimeError, match=NOT_SYSTEM):
        await system.telemetry()
    with pytest.raises(RuntimeError, match=NOT_SYSTEM):
        system.headers()
    with pytest.raises(RuntimeError, match=NOT_SYSTEM):
        system.url("api")
    # A service's test publishes nothing, and carries nothing.
    assert testscope.outgoing() is context.get_current()


def test_system_helpers_need_test_mode():
    with pytest.raises(RuntimeError, match=NOT_SYSTEM):
        system.headers()
    with pytest.raises(RuntimeError, match=NOT_SYSTEM):
        system.url("api")


class SentTopic:
    """A native topic that keeps what it is handed to send."""

    def __init__(self) -> None:
        # (payload, attributes, source, ordering key)
        self.sent: list[tuple[Any, ...]] = []

    async def publish(self, payload, attributes, source=None, *, ordering_key=None):
        self.sent.append((payload, attributes, source, ordering_key))
        return f"sent-{len(self.sent)}"

    async def publish_batch(self, messages, source=None):
        for payload, attributes, key in messages:
            self.sent.append((payload, attributes, source, key))
        return [(f"sent-{n}", None) for n in range(len(messages))]


def sending(topic, sent: SentTopic):
    topic._handle = Lazy(lambda: cast(_native.PubSubTopic, sent))
    return topic


async def test_a_system_test_s_publish_is_sent_with_the_test(in_system_test):
    sent = SentTopic()
    topic = sending(pubsub.Topic("orders"), sent)
    ordered = sending(pubsub.OrderedTopic("ordered"), sent)
    carried = {"encore_ctx_encore-test": FIELD}
    json = {pubsub.CONTENT_TYPE_ATTRIBUTE: "application/json"}
    # Under the test's span, whose id the runtime's spans are found by too.
    source = SPAN + FIELD.encode()

    assert await topic.publish({"id": 1}, {"region": "eu"}) == "sent-1"
    assert await ordered.publish({"id": 2}, "ada") == "sent-2"
    await topic.publish_batch([pubsub.BatchMessage({"id": 3})])
    assert sent.sent == [
        (b'{"id": 1}', {"region": "eu", **json, **carried}, source, None),
        (b'{"id": 2}', {**json, **carried}, source, "ada"),
        (b'{"id": 3}', {**json, **carried}, source, None),
    ]
    # Sent, not kept: the subscriptions handle it, in their services.
    assert native(in_system_test).published_ == {}
    with pytest.raises(RuntimeError, match="what a system test published is sent"):
        testing.published(topic)
    with pytest.raises(RuntimeError, match="subscriptions run on their own"):
        await testing.deliver(cast(Any, None))


def test_a_system_test_cannot_give_a_secret_or_config_a_value(in_system_test):
    # The services it calls read their own: the test's value would reach none.
    with pytest.raises(RuntimeError, match="secrets.test.toml"):
        testing.set_secret(cast(Any, None), "x")
    with pytest.raises(RuntimeError, match="test.config.toml"):
        testing.set_config(cast(Any, None), {"max": 1})


async def test_a_publish_keeps_the_test_and_the_span_its_context_holds(in_system_test):
    sent = SentTopic()
    topic = sending(pubsub.Topic("orders"), sent)
    theirs = reqfields.encode("fedcba9876543210")
    own = SpanContext(0x3, 0x4, is_remote=False, trace_flags=TraceFlags(1))
    ctx = trace.set_span_in_context(NonRecordingSpan(own))
    token = context.attach(reqfields.with_fields({"encore-test": theirs}, ctx))
    try:
        await topic.publish({"id": 1})
    finally:
        context.detach(token)
    span = bytes(15) + b"\x03" + bytes(7) + b"\x04\x01"
    assert sent.sent == [
        (
            b'{"id": 1}',
            {
                pubsub.CONTENT_TYPE_ATTRIBUTE: "application/json",
                "encore_ctx_encore-test": theirs,
            },
            span + theirs.encode(),
            None,
        )
    ]


def test_a_system_test_s_call_carries_the_test(in_system_test):
    _propagate.register("http://orders.systest")
    url = "http://orders.systest/orders"
    carried = {FIELD_HEADER: FIELD, **TRACE_HEADERS}

    headers: dict[str, str] = {"x-encore-meta-ctx-user": "forged"}
    _propagate.prepare(url, headers)
    assert headers == carried
    assert system.headers() == carried

    # What the test's own code does with a resource is the test's too: the
    # runtime records its spans under the test's span, with its id.
    from encore.tracing._context import active_ctx_bytes

    assert active_ctx_bytes() == bytes(SPAN) + FIELD.encode()

    # A third party is told nothing of the test.
    headers = {}
    _propagate.prepare("http://elsewhere.example/x", headers)
    assert headers == {}
    assert _propagate.traced("http://elsewhere.example/x") is None

    # A client that sends the trace itself sends the test's span from the
    # context it is handed.
    headers = {}
    _propagate.prepare(url, headers, trace=False)
    assert headers == {FIELD_HEADER: FIELD}
    traced = _propagate.traced(url)
    assert traced is not None
    sc = trace.get_current_span(traced).get_span_context()
    assert (sc.trace_id, sc.span_id) == (
        int.from_bytes(SPAN[:16], "big"),
        int.from_bytes(SPAN[16:24], "big"),
    )
    assert sc.trace_state.get("encore") == "rc"


def test_a_call_keeps_the_test_and_the_span_its_context_holds(in_system_test):
    _propagate.register("http://orders.systest")
    url = "http://orders.systest/orders"
    theirs = reqfields.encode("fedcba9876543210")
    own = SpanContext(0x3, 0x4, is_remote=False, trace_flags=TraceFlags(1))

    # A context that holds a test keeps it, and gets the span it lacks.
    token = context.attach(reqfields.with_fields({"encore-test": theirs}))
    try:
        headers: dict[str, str] = {}
        _propagate.prepare(url, headers)
    finally:
        context.detach(token)
    assert headers == {FIELD_HEADER: theirs, **TRACE_HEADERS}

    # One that holds a span keeps it, and gets the test it lacks.
    token = context.attach(trace.set_span_in_context(NonRecordingSpan(own)))
    try:
        headers = {}
        _propagate.prepare(url, headers)
        assert _propagate.traced(url) is None
    finally:
        context.detach(token)
    assert headers == {
        FIELD_HEADER: FIELD,
        "traceparent": f"00-{3:032x}-{4:016x}-01",
    }

    # A request that carries a trace already, as an instrumented client's
    # does, keeps it.
    headers = {"traceparent": "00-" + "0a" * 16 + "-" + "0b" * 8 + "-01"}
    _propagate.prepare(url, headers)
    assert headers == {
        FIELD_HEADER: FIELD,
        "traceparent": "00-" + "0a" * 16 + "-" + "0b" * 8 + "-01",
    }


def test_a_call_outside_any_test_carries_nothing(in_system_test, monkeypatch):
    _propagate.register("http://orders.systest")
    url = "http://orders.systest/orders"

    def call() -> dict[str, str]:
        headers: dict[str, str] = {}
        _propagate.prepare(url, headers)
        return headers

    # In a context that entered no test, with no test running: as at import,
    # or in a session-scoped fixture.
    assert contextvars.Context().run(call) == {}
    assert contextvars.Context().run(_propagate.traced, url) is None

    # A thread the test started is the process's current test's.
    monkeypatch.setattr(testscope, "_process", in_system_test)
    seen: list[dict[str, str]] = []
    thread = threading.Thread(target=lambda: seen.append(call()))
    thread.start()
    thread.join()
    assert seen == [{FIELD_HEADER: FIELD, **TRACE_HEADERS}]

    # A test that has ended carries nothing, and fails no call.
    in_system_test._end()
    assert call() == {}


async def test_a_system_test_waits_for_the_app(in_system_test):
    await system.settled()
    await system.settled(timeout=2.5)
    assert native(in_system_test).waits == [None, 2.5]

    def not_settled(timeout=None):
        raise TimeoutError("the app did not settle: still under way:\n  a request")

    native(in_system_test).settled = not_settled  # ty: ignore[invalid-assignment]
    with pytest.raises(TimeoutError, match="still under way"):
        await system.settled()


#: What the runtime hands over of a test's telemetry: see the core's
#: `Telemetry::to_json`.
RECORDED = {
    "test_id": TEST_ID,
    "spans": [
        {
            "trace_id": "01" * 16,
            "span_id": "02" * 8,
            "name": "a system test",
            "kind": "internal",
            "service": "shop",
            "scope": "encore",
            "start_unix_nanos": 1_000,
            "end_unix_nanos": 9_000,
            "status": "unset",
            "attributes": {"encore.test.id": TEST_ID},
            "what": {"type": "test", "name": "a system test"},
        },
        {
            "trace_id": "01" * 16,
            "span_id": "03" * 8,
            "parent_span_id": "02" * 8,
            "name": "POST /orders",
            "kind": "server",
            "service": "orders",
            "scope": "encore-gateway",
            "start_unix_nanos": 2_000,
            "end_unix_nanos": 5_000,
            "status": "error",
            "status_message": "boom",
            "attributes": {"encore.test.id": TEST_ID, "http.response.status_code": 500},
            "events": [
                {"name": "exception", "time_unix_nanos": 4_000, "attributes": {}}
            ],
            "what": {
                "type": "request",
                "service": "orders",
                "method": "POST",
                "path": "/orders",
                "status": 500,
                "caller": "test",
                "cold_start_nanos": 1_000,
            },
        },
        {
            "trace_id": "01" * 16,
            "span_id": "04" * 8,
            "parent_span_id": "03" * 8,
            "name": "INSERT orders",
            "kind": "client",
            "service": "orders",
            "scope": "encore",
            "start_unix_nanos": 3_000,
            "end_unix_nanos": 3_500,
            "status": "unset",
            "attributes": {},
            "what": {
                "type": "query",
                "database": "orders",
                "summary": "INSERT orders",
                "statement": "INSERT INTO orders (sku) VALUES ($1)",
            },
        },
        {
            "trace_id": "01" * 16,
            "span_id": "05" * 8,
            "parent_span_id": "03" * 8,
            "name": "publish order-placed",
            "kind": "producer",
            "service": "orders",
            "scope": "encore",
            "start_unix_nanos": 3_600,
            "end_unix_nanos": 3_700,
            "status": "unset",
            "attributes": {},
            "what": {"type": "publish", "topic": "order-placed", "message_id": "m1"},
        },
        {
            "trace_id": "0a" * 16,
            "span_id": "06" * 8,
            "name": "process charge-on-order",
            "kind": "consumer",
            "service": "billing",
            "scope": "encore",
            "start_unix_nanos": 6_000,
            "end_unix_nanos": 8_000,
            "status": "unset",
            "attributes": {},
            "links": [{"trace_id": "01" * 16, "span_id": "05" * 8}],
            "what": {
                "type": "delivery",
                "topic": "order-placed",
                "subscription": "charge-on-order",
                "message_id": "m1",
                "attempt": 1,
                "handled": True,
            },
        },
        {
            "trace_id": "0a" * 16,
            "span_id": "07" * 8,
            "name": "later",
            "kind": "internal",
            "service": "billing",
            "scope": "app",
            "start_unix_nanos": 7_000,
            "end_unix_nanos": 7_100,
            "status": "unset",
            "attributes": {},
            # A kind this SDK does not know, and a field it does not.
            "what": {"type": "newer", "of": "something"},
            "newer": True,
        },
    ],
    "logs": [
        {
            "time_unix_nanos": 4_000,
            "level": "error",
            "body": "boom",
            "service": "orders",
            "trace_id": "01" * 16,
            "span_id": "03" * 8,
            "attributes": {"order": 1},
        }
    ],
    "rendered": "test a system test\n  POST orders /orders 500  0ms\n",
    "shape": "test a system test\n  POST orders /orders 500\n",
    "errors": ["POST orders /orders: 500", "orders: boom"],
}


async def test_a_system_test_reads_what_the_app_recorded(in_system_test):
    native(in_system_test).recorded = json.dumps(RECORDED)
    recorded = await system.telemetry()
    await system.telemetry(settle=False, timeout=1)
    assert native(in_system_test).reads == [(True, None), (False, 1)]

    assert recorded.test_id == TEST_ID
    test, request, query, publish, delivery, later = recorded.spans
    assert test.what == system.Test(name="a system test")
    assert test.parent_span_id is None and test.events == [] and test.links == []
    assert request.what == system.Request(
        service="orders",
        method="POST",
        path="/orders",
        status=500,
        caller="test",
        cold_start_nanos=1_000,
    )
    assert (request.kind, request.status, request.status_message) == (
        "server",
        "error",
        "boom",
    )
    assert request.duration_nanos == 3_000
    assert request.parent_span_id == test.span_id
    assert request.attributes["http.response.status_code"] == 500
    assert request.events == [system.Event("exception", 4_000)]
    assert delivery.links == [system.Link("01" * 16, "05" * 8)]
    assert later.what == system.Other()

    assert recorded.requests() == [request]
    assert recorded.requests(service="orders", caller="test") == [request]
    assert recorded.requests(service="billing") == []
    assert recorded.requests(endpoint="place") == []
    assert recorded.queries() == recorded.queries(database="orders") == [query]
    assert recorded.queries(database="billing") == []
    assert recorded.publishes(topic="order-placed") == [publish]
    assert recorded.deliveries() == [delivery]
    assert recorded.deliveries(topic="order-placed", subscription="other") == []
    assert isinstance(delivery.what, system.Delivery) and delivery.what.handled

    assert recorded.logs == [
        system.Log(
            time_unix_nanos=4_000,
            level="error",
            body="boom",
            service="orders",
            trace_id="01" * 16,
            span_id="03" * 8,
            attributes={"order": 1},
        )
    ]
    assert recorded.errors() == ["POST orders /orders: 500", "orders: boom"]
    assert str(recorded) == RECORDED["rendered"]
    assert recorded.shape() == RECORDED["shape"]


def test_a_test_s_end_is_told_its_session(in_system_test, monkeypatch):
    fake = native(in_system_test)
    fake.recorded = json.dumps(RECORDED)
    assert system._ended(in_system_test, "passed") is None
    assert (fake.outcome, fake.reads) == ("passed", [])
    # A failed test says what it caused, as it is now.
    assert system._ended(in_system_test, "failed") == RECORDED["rendered"]
    assert (fake.outcome, fake.reads) == ("failed", [(False, None)])
    # One that caused nothing has nothing to say.
    fake.recorded = "{}"
    assert system._ended(in_system_test, "failed") is None

    # A test that never reached the runtime tells nothing, and builds none.
    assert system._ended(Scope("untouched"), "failed") is None
    # Nor does a service's test.
    monkeypatch.setattr(testscope, "_system", False)
    fake.outcome = None
    assert system._ended(in_system_test, "failed") is None
    assert fake.outcome is None


class FakeRuntime:
    def __init__(self) -> None:
        self.acquired: list[str] = []
        self.saved: list[str] = []
        self.failed: list[tuple[str, str]] = []
        self.built: dict[str, FakeScope] = {}

    def acquire_fixture(self, name, parent=None):
        self.acquired.append(name)
        if name in self.saved:
            return None
        self.built[name] = FakeScope()
        return self.built[name]

    def save_fixture(self, name, built):
        self.saved.append(name)
        built.end()

    def fail_fixture(self, name, message):
        self.failed.append((name, message))


@pytest.fixture
def fake_runtime(monkeypatch) -> FakeRuntime:
    import encore.internal.runtime as runtime_module

    fake = FakeRuntime()
    monkeypatch.setattr(runtime_module, "runtime", lambda: fake)
    return fake


async def test_a_fixture_is_built_in_a_scope_of_its_own_once(in_test, fake_runtime):
    scopes = []

    async def seed():
        scopes.append(testscope.current())

    parent = testing.Fixture("parent", setup=lambda: scopes.append("parent"))
    child = testing.Fixture("child", setup=seed, parent=parent)
    await child.load()
    await child.load()
    assert fake_runtime.acquired == ["parent", "child"]
    assert fake_runtime.saved == ["parent", "child"]
    assert scopes[0] == "parent"
    assert scopes[1] is not in_test and scopes[1].name == "fixture 'child'"
    assert native(in_test).fixture == "child"
    assert fake_runtime.built["child"].ended


async def test_a_failed_setup_fails_each_load(in_test, fake_runtime):
    async def boom():
        raise ValueError("boom")

    fixture = testing.Fixture("broken", setup=boom)
    for _ in range(2):
        with pytest.raises(RuntimeError, match="'broken': its setup failed: boom"):
            await fixture.load()
    assert fake_runtime.acquired == ["broken"]
    assert fake_runtime.failed == [("broken", "its setup failed: boom")]


def run_pytest(tmp_path, files: dict[str, str]) -> subprocess.CompletedProcess:
    for name, text in files.items():
        (tmp_path / name).write_text(textwrap.dedent(text))
    # No runtime config: a runtime built would fail the run.
    env = {k: v for k, v in os.environ.items() if not k.startswith("ENCORE_")}
    return subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-p",
            "no:cacheprovider",
            # As `encore test` loads it: once, with the entry point.
            "-p",
            "encore.testing.pytest_plugin",
            str(tmp_path),
        ],
        cwd=tmp_path,
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )


def test_the_plugin_builds_no_runtime(tmp_path):
    result = run_pytest(
        tmp_path,
        {
            "test_plain.py": """
            import sys

            def test_plain():
                assert "encore.internal.runtime" not in sys.modules
            """
        },
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_the_plugin_begins_tests_and_loads_the_closest_fixture(tmp_path):
    result = run_pytest(
        tmp_path,
        {
            "conftest.py": """
            from encore import testing
            from encore.internal import testscope

            testscope._testing = True
            loaded = []
            testing.Fixture._load = lambda self, scope: loaded.append(
                (self.name, scope.name)
            )
            """,
            "test_marked.py": """
            import pytest

            from encore import testing
            from encore.internal import testscope
            from conftest import loaded

            A = testing.Fixture("a", setup=lambda: None)
            B = testing.Fixture("b", setup=lambda: None)
            pytestmark = pytest.mark.encore(fixture=A)


            @pytest.fixture(scope="module")
            def outside():
                return testscope.current()


            @pytest.fixture
            def inside():
                return testscope.current()


            def test_the_module_s(request, outside, inside):
                assert outside is None
                assert inside.name == request.node.nodeid
                assert loaded[-1] == ("a", request.node.nodeid)


            @pytest.mark.encore(fixture=B)
            def test_its_own(request):
                assert loaded[-1] == ("b", request.node.nodeid)


            @pytest.mark.encore(fixture=None)
            def test_none(request):
                assert all(test != request.node.nodeid for _, test in loaded)


            class TestAClass:
                pytestmark = pytest.mark.encore(fixture=B)

                def test_the_class_s(self, request):
                    assert loaded[-1] == ("b", request.node.nodeid)


            def test_the_previous_tests_have_ended(encore_test):
                assert testscope.current() is encore_test
            """,
        },
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "5 passed" in result.stdout


def test_the_plugin_says_how_a_system_test_ended_and_what_a_failed_one_caused(
    tmp_path,
):
    result = run_pytest(
        tmp_path,
        {
            "conftest.py": """
            import json

            from encore.internal import testscope

            testscope._testing = True
            testscope._system = True
            ended = {}


            class Native:
                def __init__(self, name):
                    self.name = name

                def set_outcome(self, outcome):
                    ended[self.name] = outcome

                def telemetry(self, settle, timeout=None):
                    assert not settle
                    tree = f"test {self.name}\\n  POST orders /orders 500\\n"
                    return json.dumps({"rendered": tree})

                def end(self):
                    pass


            def reach():
                # As the test's first use of the runtime begins its scope.
                scope = testscope.current()
                scope._native = Native(scope.name.split("::")[-1])
            """,
            "test_outcomes.py": """
            import pytest

            from conftest import ended, reach


            def test_passes():
                reach()


            def test_fails():
                reach()
                assert 1 == 2


            def test_skips():
                reach()
                pytest.skip("not today")


            @pytest.mark.xfail
            def test_fails_as_expected():
                reach()
                assert 1 == 2


            def test_never_reached_the_runtime():
                assert 1 == 2


            @pytest.fixture
            def broken():
                reach()
                raise ValueError("the fixture's own failure")


            def test_fails_in_its_setup(broken):
                pass


            def test_each_was_told():
                assert ended == {
                    "test_passes": "passed",
                    "test_fails": "failed",
                    "test_skips": "skipped",
                    "test_fails_as_expected": "skipped",
                    "test_fails_in_its_setup": "failed",
                }
            """,
        },
    )
    assert result.returncode == 1, result.stdout + result.stderr
    assert "2 failed, 2 passed, 1 skipped, 1 xfailed, 1 error" in result.stdout
    # Under each failure that caused something, and no other.
    assert result.stdout.count("What this test caused in the app:") == 2
    for test in ("test_fails", "test_fails_in_its_setup"):
        assert f"  test {test}\n    POST orders /orders 500\n" in result.stdout
