"""Publishing batches, topic and subscription names, and topic references."""

from __future__ import annotations

import copy
from typing import TYPE_CHECKING, Any, Protocol, cast

import pytest

from encore import EncoreError, pubsub, reqctx
from encore.internal import reqfields
from encore.internal.lazy import Lazy
from encore.internal.runtime import _native

batch_field = reqctx.Field[str]("test-batch", pubsub=True)

#: The content types a payload is published with.
JSON = {pubsub.CONTENT_TYPE_ATTRIBUTE: "application/json"}
BYTES = {pubsub.CONTENT_TYPE_ATTRIBUTE: "application/octet-stream"}


class FakeTopic:
    """A native topic that answers each message of a batch as told."""

    def __init__(self, answers: list[tuple[str | None, str | None]] | None = None):
        self.answers = answers
        self.batches: list[list[tuple[bytes, dict[str, str], str | None]]] = []
        self.sources: list[bytes | None] = []

    async def publish_batch(self, messages, source=None):
        self.batches.append(list(messages))
        self.sources.append(source)
        if self.answers is not None:
            return self.answers
        return [(f"id-{i}", None) for i in range(len(messages))]

    async def publish(self, payload, attributes, source=None, *, ordering_key=None):
        return "single-id"


def faked(topic, native: FakeTopic):
    topic._handle = Lazy(lambda: cast(_native.PubSubTopic, native))
    return topic


async def test_a_batch_answers_each_message_s_id_in_order():
    native = FakeTopic()
    topic = faked(pubsub.Topic("orders"), native)

    ids = await topic.publish_batch(
        [
            pubsub.BatchMessage({"id": 1}),
            pubsub.BatchMessage(b"raw", attributes={"k": "v"}),
        ]
    )

    assert ids == ["id-0", "id-1"]
    assert native.batches == [
        [(b'{"id": 1}', JSON, None), (b"raw", {"k": "v", **BYTES}, None)]
    ]


async def test_a_batch_carries_the_request_context_of_each_message():
    native = FakeTopic()
    topic = faked(pubsub.Topic("orders"), native)

    forged = {"k": "v", "encore_ctx_test-batch": "forged"}
    with batch_field.set("b"):
        await topic.publish_batch(
            [pubsub.BatchMessage(1, attributes=forged), pubsub.BatchMessage(2)]
        )

    field = {"encore_ctx_test-batch": reqfields.encode("b")}
    assert [attrs for _, attrs, _ in native.batches[0]] == [
        {"k": "v", **JSON, **field},
        {**JSON, **field},
    ]


async def test_an_ordered_batch_hands_on_each_message_s_key():
    native = FakeTopic()
    topic = faked(pubsub.OrderedTopic("carts"), native)

    await topic.publish_batch(
        [
            pubsub.OrderedBatchMessage("a", "cart-1"),
            pubsub.OrderedBatchMessage("b", "cart-2", attributes={"k": "v"}),
        ]
    )

    assert native.batches == [
        [(b'"a"', JSON, "cart-1"), (b'"b"', {"k": "v", **JSON}, "cart-2")]
    ]


class RecordingTopic(FakeTopic):
    """A native topic that notes the attributes of each message published."""

    def __init__(self):
        super().__init__()
        self.published: list[dict[str, str]] = []

    async def publish(self, payload, attributes, source=None, *, ordering_key=None):
        self.published.append(attributes)
        return "single-id"


async def test_a_message_carries_its_payload_s_content_type():
    native = RecordingTopic()
    topic = faked(pubsub.Topic("orders"), native)

    await topic.publish({"id": 1})
    await topic.publish(b"\x08\x96\x01")
    own = {pubsub.CONTENT_TYPE_ATTRIBUTE: "application/avro"}
    await topic.publish(b"\x00", own)
    await topic.publish_batch([pubsub.BatchMessage(b"\x00", attributes=own)])

    assert native.published == [JSON, BYTES, own]
    assert native.batches == [[(b"\x00", own, None)]]
    assert own == {pubsub.CONTENT_TYPE_ATTRIBUTE: "application/avro"}, "not changed"


async def test_an_ordered_message_carries_its_payload_s_content_type():
    native = RecordingTopic()
    topic = faked(pubsub.OrderedTopic("carts"), native)

    await topic.publish(b"raw", "cart-1", {"k": "v"})

    assert native.published == [{"k": "v", **BYTES}]


async def test_a_partly_published_batch_raises_with_each_message_s_result():
    native = FakeTopic(answers=[("id-0", None), (None, "refused"), ("id-2", None)])
    topic = faked(pubsub.Topic("orders"), native)

    with pytest.raises(pubsub.PublishBatchError) as raised:
        await topic.publish_batch([pubsub.BatchMessage(i) for i in range(3)])

    results = raised.value.results
    assert results[0] == "id-0" and results[2] == "id-2"
    assert isinstance(results[1], EncoreError) and str(results[1]) == "refused"
    assert str(raised.value) == "1 of 3 messages failed to publish: refused"
    assert isinstance(raised.value, EncoreError)


async def test_an_empty_batch_publishes_nothing():
    native = FakeTopic()
    topic = faked(pubsub.Topic("orders"), native)
    ordered = faked(pubsub.OrderedTopic("carts"), native)

    assert await topic.publish_batch([]) == []
    assert await ordered.publish_batch([]) == []
    assert native.batches == []


async def test_a_batch_that_cannot_be_serialized_publishes_nothing():
    native = FakeTopic()
    topic = faked(pubsub.Topic("orders"), native)
    ordered = faked(pubsub.OrderedTopic("carts"), native)

    with pytest.raises(TypeError, match="Cannot publish"):
        await topic.publish_batch([pubsub.BatchMessage(1), pubsub.BatchMessage({1j})])
    with pytest.raises(TypeError, match="BatchMessage"):
        await topic.publish_batch([cast(Any, {"id": 1})])
    with pytest.raises(TypeError, match="OrderedBatchMessage"):
        await ordered.publish_batch([cast(Any, pubsub.BatchMessage(1))])
    assert native.batches == []


async def test_a_batch_over_the_limit_is_refused_before_it_is_serialized():
    native = FakeTopic()
    topic = faked(pubsub.Topic("orders"), native)
    ordered = faked(pubsub.OrderedTopic("carts"), native)
    count = pubsub.MAX_BATCH_SIZE + 1

    # Not serializable: serializing first would raise TypeError instead.
    with pytest.raises(
        EncoreError, match=f"at most 1000 messages, and this one has {count}"
    ):
        await topic.publish_batch([pubsub.BatchMessage({1j})] * count)
    with pytest.raises(EncoreError, match="at most 1000"):
        await ordered.publish_batch([pubsub.OrderedBatchMessage({1j}, "k")] * count)
    assert native.batches == []


async def test_an_ordered_batch_with_an_empty_key_publishes_nothing():
    native = FakeTopic()
    ordered = faked(pubsub.OrderedTopic("carts"), native)

    with pytest.raises(ValueError, match="message 1 of the batch"):
        await ordered.publish_batch(
            [
                pubsub.OrderedBatchMessage("a", "cart-1"),
                pubsub.OrderedBatchMessage("b", ""),
            ]
        )
    assert native.batches == []


async def test_the_runtime_answers_each_message_of_a_batch():
    # No topic is configured in the tests: the runtime has each message fail.
    topic = pubsub.Topic("unconfigured-batch")

    with pytest.raises(pubsub.PublishBatchError) as raised:
        await topic.publish_batch([pubsub.BatchMessage(1), pubsub.BatchMessage(2)])
    assert len(raised.value.results) == 2
    for result in raised.value.results:
        assert isinstance(result, EncoreError)
        assert "topic not configured" in str(result)

    # And refuses keys on a topic that is not ordered, message by message.
    ordered = pubsub.OrderedTopic("unconfigured-batch")
    with pytest.raises(pubsub.PublishBatchError) as raised:
        await ordered.publish_batch([pubsub.OrderedBatchMessage(1, "k")])
    assert "not ordered" in str(raised.value.results[0])


async def test_the_runtime_refuses_a_batch_that_is_too_large():
    topic = pubsub.Topic("unconfigured-batch")
    messages = [pubsub.BatchMessage(i) for i in range(pubsub.MAX_BATCH_SIZE + 1)]

    with pytest.raises(EncoreError, match="at most 1000") as raised:
        await topic.publish_batch(messages)
    assert not isinstance(raised.value, pubsub.PublishBatchError)


async def handle(message: pubsub.Message) -> None:
    pass


def test_topics_and_subscriptions_have_their_declared_names(monkeypatch):
    monkeypatch.setattr(pubsub, "_subscriptions", [])
    topic = pubsub.Topic("orders")
    ordered = pubsub.OrderedTopic.named("carts")
    subscription = pubsub.Subscription(topic, "process", handler=handle)

    assert (topic.name, ordered.name, subscription.name) == (
        "orders",
        "carts",
        "process",
    )
    with pytest.raises(AttributeError):
        topic.name = "other"  # ty: ignore[invalid-assignment]


class Pub(pubsub.Publisher[int], Protocol):
    """A combination of the app's: here, of one permission."""


class OrderedPub(pubsub.OrderedPublisher[int], Protocol): ...


async def test_a_reference_publishes_to_its_topic():
    native = FakeTopic()
    topic = faked(pubsub.Topic("orders"), native)

    for perms in (pubsub.Publisher, pubsub.Publisher[int], Pub):
        ref = topic.ref(perms)
        assert ref.name == "orders"
        assert await ref.publish(1) == "single-id"
        assert await ref.publish_batch([pubsub.BatchMessage(1)]) == ["id-0"]
    assert sorted(dir(ref)) == ["name", "publish", "publish_batch"]
    assert repr(ref) == "<Publisher reference to topic 'orders'>"


async def test_an_ordered_reference_publishes_to_its_topic():
    native = FakeTopic()
    topic = faked(pubsub.OrderedTopic("carts"), native)

    for perms in (pubsub.OrderedPublisher, OrderedPub):
        ref = topic.ref(perms)
        assert ref.name == "carts"
        assert await ref.publish(1, "cart-1") == "single-id"
        batch = [pubsub.OrderedBatchMessage(1, "cart-1")]
        assert await ref.publish_batch(batch) == ["id-0"]


def test_references_share_their_topic_s_native_handle():
    topic = pubsub.Topic("orders")
    ref = topic.ref(pubsub.Publisher)
    assert cast(Any, ref)._topic is topic
    assert cast(Any, copy.copy(ref))._topic is topic


def test_a_reference_has_only_what_its_permission_grants():
    ref = cast(Any, pubsub.Topic("orders").ref(pubsub.Publisher))

    for attr in ("ref", "named", "_impl", "_handle", "subscribe"):
        with pytest.raises(
            AttributeError, match=f"has no attribute '{attr}'.*Publisher"
        ):
            getattr(ref, attr)
    with pytest.raises(AttributeError):
        ref.name = "other"


def test_a_topic_grants_only_its_own_permission():
    topic = pubsub.Topic("orders")
    ordered = pubsub.OrderedTopic("carts")

    with pytest.raises(TypeError, match="cannot grant OrderedPublisher"):
        topic.ref(cast(Any, pubsub.OrderedPublisher))
    with pytest.raises(TypeError, match="cannot grant OrderedPublisher"):
        topic.ref(cast(Any, OrderedPub))
    with pytest.raises(TypeError, match="cannot grant Publisher"):
        ordered.ref(cast(Any, pubsub.Publisher))


class NotAPermission(Protocol):
    async def publish(self, message: int) -> str: ...


class ConcretePublisher(pubsub.Publisher[int]):
    """Implements the protocol, so it is no permission."""


def test_a_reference_takes_a_permission():
    topic = pubsub.Topic("orders")

    with pytest.raises(TypeError, match="not a permission on a topic"):
        topic.ref(cast(Any, NotAPermission))
    for perms in (ConcretePublisher, "Publisher", None, int, pubsub.Topic):
        with pytest.raises(TypeError, match="takes a permission"):
            topic.ref(cast(Any, perms))


if TYPE_CHECKING:
    from typing_extensions import assert_type

    signups = pubsub.Topic[int]("signups")
    carts = pubsub.OrderedTopic[str]("carts")

    async def send(publisher: pubsub.Publisher[int]) -> None:
        await publisher.publish(1)

    async def send_ordered(publisher: pubsub.OrderedPublisher[str]) -> None:
        await publisher.publish("item", "cart-1")

    async def check_inferred_types() -> None:
        ref = signups.ref(pubsub.Publisher)
        assert_type(ref, pubsub.Publisher[int])
        assert_type(ref.name, str)
        assert_type(await ref.publish_batch([pubsub.BatchMessage(1)]), list[str])
        await send(ref)
        await send(signups)
        await send(signups.ref(Pub))

        ordered = carts.ref(pubsub.OrderedPublisher)
        assert_type(ordered, pubsub.OrderedPublisher[str])
        await send_ordered(ordered)
        await send_ordered(carts)

        ids = await carts.publish_batch([pubsub.OrderedBatchMessage("a", "cart-1")])
        assert_type(ids, list[str])
        assert_type(pubsub.PublishBatchError([]).results, list[str | Exception])
