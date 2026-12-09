"""Property tests exercise type validation, dispatch, and payload decoding."""

from __future__ import annotations

import asyncio
from dataclasses import dataclass
from datetime import datetime, timezone
import functools
import json
from types import SimpleNamespace
from typing import Annotated, Any, Dict, ForwardRef, List, Optional, Union, cast

from hypothesis import given, strategies as st
from pydantic import BaseModel, ConfigDict, Field
from pydantic.alias_generators import to_camel
import pytest

from encore import Sensitive, pubsub


class Item(BaseModel):
    name: str
    quantity: int


class Order(BaseModel):
    items: list[Item]
    note: Optional[str] = None


@dataclass
class Unsupported:
    name: str


finite_floats = st.floats(allow_nan=False, allow_infinity=False)
orders = st.builds(
    Order,
    items=st.lists(st.builds(Item, name=st.text(), quantity=st.integers()), max_size=5),
    note=st.one_of(st.none(), st.text()),
)
json_values = st.recursive(
    st.none() | st.booleans() | st.integers() | finite_floats | st.text(),
    lambda children: (
        st.lists(children, max_size=5)
        | st.dictionaries(st.text(), children, max_size=5)
    ),
    max_leaves=20,
)


_DEFAULT = object()


def dispatch(raw: bytes, handler, payload_type: Any = _DEFAULT):
    """Use real subscription dispatch with only the native boundary replaced."""
    captured = []
    native = SimpleNamespace(
        data=raw,
        attributes={"source": "test"},
        id="message-id",
        delivery_attempt=2,
        publish_time=datetime(2026, 1, 1, tzinfo=timezone.utc),
        ordering_key=None,
        span_context=None,
        tracestate="",
    )
    with pytest.MonkeyPatch.context() as patch:
        patch.setattr(pubsub, "_subscriptions", [])
        patch.setattr(pubsub._native, "PubSubSubscriptionConfig", SimpleNamespace)
        patch.setattr(
            pubsub,
            "runtime",
            lambda: SimpleNamespace(
                pubsub_subscription=lambda config: captured.append(config)
            ),
        )
        constructor = (
            pubsub.Subscription
            if payload_type is _DEFAULT
            else pubsub.Subscription[payload_type]
        )
        subscription = constructor(pubsub.Topic("orders"), "process", handler=handler)
        subscription._resolve()
        asyncio.run(captured[0].handler(native))


def decode(tp: Any, value: Any = None, *, raw: Optional[bytes] = None):
    received = []

    async def handler(message):
        assert message.attributes == {"source": "test"}
        assert message.id == "message-id"
        assert message.delivery_attempt == 2
        assert message.publish_time == datetime(2026, 1, 1, tzinfo=timezone.utc)
        received.append(message.data)

    dispatch(json.dumps(value).encode() if raw is None else raw, handler, tp)
    return received[0]


def test_sensitive_annotation_does_not_change_pydantic_wire_payload():
    class Message(BaseModel):
        token: Annotated[str, Sensitive()] = Field(
            validation_alias="input-token", serialization_alias="output-token"
        )

    value = Message.model_validate({"input-token": "original"})
    assert json.loads(pubsub._serialize_payload(value)) == {"token": "original"}


def test_sensitive_annotations_do_not_change_json_decoding():
    data = {"account": ["original"]}
    assert decode(dict[str, list[Annotated[str, Sensitive()]]], data) == data


def test_sensitive_annotation_does_not_change_top_level_model_decoding():
    assert decode(Annotated[Item, Sensitive()], {"name": "apple", "quantity": 2}) == (
        Item(name="apple", quantity=2)
    )


@given(order=orders)
def test_pydantic_round_trip_delegates_nested_validation(order):
    received = []

    async def handler(message: pubsub.Message[Order]):
        received.append(message.data)

    dispatch(pubsub._serialize_payload(order), handler, Order)
    assert received == [order]
    assert all(isinstance(item, Item) for item in received[0].items)


def test_a_model_with_aliases_decodes_what_it_publishes():
    class Line(BaseModel):
        model_config = ConfigDict(alias_generator=to_camel)
        product_id: str

    class Placed(BaseModel):
        model_config = ConfigDict(alias_generator=to_camel)
        order_id: str
        first_line: Line
        note: str = Field(alias="memo")

    placed = Placed.model_validate(
        {"orderId": "o-1", "firstLine": {"productId": "p-1"}, "memo": "gift"}
    )
    raw = pubsub._serialize_payload(placed)
    # Published by field name, as the parser describes the message.
    assert json.loads(raw) == {
        "order_id": "o-1",
        "first_line": {"product_id": "p-1"},
        "note": "gift",
    }
    assert decode(Placed, raw=raw) == placed


def test_a_model_overriding_model_validate_json_decodes_through_it():
    class Placed(BaseModel):
        order_id: str

        @classmethod
        def model_validate_json(cls, json_data):  # ty: ignore[invalid-method-override]
            # An override from before ``by_name``, which takes no keywords.
            return super().model_validate_json(json_data.replace(b"o-", b"x-"))

    assert decode(Placed, {"order_id": "o-1"}) == Placed(order_id="x-1")


@pytest.mark.parametrize("pydantic_available", [True, False])
@given(value=json_values)
def test_json_round_trip(value, pydantic_available):
    with pytest.MonkeyPatch.context() as patch:
        if not pydantic_available:
            patch.setattr(pubsub, "BaseModel", None)
        assert decode(pubsub.JSON, raw=pubsub._serialize_payload(value)) == value


@given(raw=st.binary())
def test_bytes_round_trip(raw):
    assert decode(bytes, raw=pubsub._serialize_payload(raw)) == raw


@pytest.mark.parametrize(
    "tp",
    [
        Unsupported,
        complex,
        list[Item],
        Union[Item, str],
        list[bytes],
        dict[int, str],
        dict[str, Item],
        tuple[int, ...],
        "Order",
        ForwardRef("Order"),
        ForwardRef("JSON"),
    ],
)
def test_unsupported_types_are_rejected_at_startup(tp):
    with pytest.raises(TypeError, match="Unsupported Pub/Sub payload type") as caught:
        # Invalid wire data must not be reached: reject the type at startup.
        decode(tp, raw=b"not json")
    assert "Subscription[bytes]" in str(caught.value)


@pytest.mark.parametrize(
    "value",
    [
        Unsupported("order"),
        [Unsupported("order")],
        [Item(name="order", quantity=1)],
        {"data": b"raw"},
    ],
)
def test_unsupported_publish_values_are_rejected(value):
    with pytest.raises(TypeError, match="Cannot publish Pub/Sub message"):
        pubsub._serialize_payload(value)


@pytest.mark.parametrize(
    "value", [float("nan"), {"ratio": float("inf")}, [1.0, float("-inf")]]
)
def test_nan_and_infinity_are_not_published(value):
    # JSON has no form for them, and the other languages' subscribers reject
    # the NaN and Infinity Python's json would write.
    with pytest.raises(TypeError, match="Cannot publish Pub/Sub message.*NaN"):
        pubsub._serialize_payload(value)


@given(
    quantity=st.text()
    .filter(lambda value: not value.isdigit())
    .map(lambda value: "invalid:" + value)
)
def test_pydantic_errors_preserve_nested_field_details(quantity):
    with pytest.raises(
        ValueError, match="Cannot decode Pub/Sub message as Order"
    ) as caught:
        decode(Order, {"items": [{"name": "order", "quantity": quantity}]})
    assert "items.0.quantity" in str(caught.value)
    assert caught.value.__cause__ is not None


@pytest.mark.parametrize("raw", [b"{", b"\xff", b""])
def test_invalid_json_and_encoding_raise(raw):
    with pytest.raises(ValueError, match="Cannot decode Pub/Sub message") as caught:
        decode(pubsub.JSON, raw=raw)
    assert "Subscription[bytes]" in str(caught.value)
    assert isinstance(
        caught.value.__cause__, (json.JSONDecodeError, UnicodeDecodeError)
    )


@pytest.mark.parametrize(
    "kind", ["plain", "unannotated", "bound", "callable", "partial"]
)
def test_handler_forms(kind):
    received = []

    async def plain(message: pubsub.Message):
        received.append(message.data)

    async def unannotated(message):
        received.append(message.data)

    class Handler:
        async def __call__(self, message: pubsub.Message[pubsub.JSON]):
            received.append(message.data)

    async def prefixed(prefix, message: pubsub.Message[pubsub.JSON]):
        assert prefix == "prefix"
        received.append(message.data)

    obj = Handler()
    handler = {
        "plain": plain,
        "unannotated": unannotated,
        "bound": obj.__call__,
        "callable": obj,
        "partial": functools.partial(prefixed, "prefix"),
    }[kind]
    dispatch(b"[1, 2]", handler)
    assert received == [[1, 2]]


@given(value=json_values)
def test_omitted_type_defaults_to_json(value):
    received = []

    async def handler(message):
        received.append(message.data)

    dispatch(json.dumps(value).encode(), handler)
    assert received == [value]


@pytest.mark.parametrize(
    "annotation", [pubsub.Message[Order], "pubsub.Message[MissingOrder]"]
)
def test_handler_annotations_do_not_select_the_decoder(annotation):
    received = []

    async def handler(message):
        received.append(message.data)

    handler.__annotations__["message"] = annotation
    dispatch(b'{"items": []}', handler)
    assert received == [{"items": []}]


@pytest.mark.parametrize(
    "tp, value",
    [
        (Any, {"key": [1, None]}),
        (str, "text"),
        (int, 1),
        (float, 1.5),
        (bool, True),
        (type(None), None),
        (list, [1]),
        (dict, {"key": 1}),
        (List, [1]),
        (Dict, {"key": 1}),
        (list[Optional[int]], [1, None]),
        (dict[str, list[Union[str, int]]], {"key": ["a", 1]}),
        (dict[str, pubsub.JSON], {"key": {"nested": [None]}}),
    ],
)
def test_supported_json_types(tp, value):
    assert decode(tp, value) == value


def test_json_annotations_do_not_validate_wire_values():
    assert decode(list[int], ["unchanged"]) == ["unchanged"]


@pytest.mark.parametrize("ordering_key", ["customer-123", "", None])
def test_message_preserves_native_ordering_key(ordering_key):
    native = SimpleNamespace(
        data=b"{}",
        attributes={"customer_id": "other"},
        ordering_key=ordering_key,
        id="message-id",
        delivery_attempt=1,
        publish_time=datetime(2026, 1, 1, tzinfo=timezone.utc),
    )
    message = pubsub.Message._from_native(
        cast(pubsub._native.PubSubMessage, native), {}
    )
    assert message.ordering_key == ordering_key
    assert message.attributes == native.attributes
