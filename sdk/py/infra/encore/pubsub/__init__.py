"""Pub/Sub topics and subscriptions.

Typical usage example::

    from encore import pubsub

    orders = pubsub.Topic(
        "orders",
        exactly_once=True,
    )

    async def place_order(order):
        await orders.publish({"id": order.id})

    ordered = pubsub.OrderedTopic(
        "ordered-orders",
        exactly_once=True,
    )

    async def place_order_in_sequence(order):
        await ordered.publish({"id": order.id}, ordering_key=str(order.id))

Use ``ref()`` to create a scoped reference for code that should only publish to
a topic::

    publisher = orders.ref(pubsub.Publisher)

    async def notify(publisher: pubsub.Publisher[Order]) -> None:
        await publisher.publish_batch([pubsub.BatchMessage(order) for order in batch])
"""

from __future__ import annotations

import asyncio
from dataclasses import dataclass
from datetime import datetime
import functools
import inspect
import json
import types
from typing import (
    Annotated,
    Any,
    Awaitable,
    Callable,
    Generic,
    ForwardRef,
    Mapping,
    Protocol,
    Sequence,
    TYPE_CHECKING,
    TypeVar,
    Union,
    cast,
    get_args,
    get_origin,
)

from typing_extensions import TypeForm, is_protocol
from typing_extensions import TypeVar as TypeVarDefault

from opentelemetry import context as context_api
from opentelemetry import trace
from opentelemetry.trace import NonRecordingSpan

from ..internal import reqfields, testscope
from ..internal.lazy import Lazy
from ..internal.runtime import EncoreError, _native, runtime
from ..tracing._context import active_ctx_bytes, span_context_from_bytes

try:
    from pydantic import BaseModel
except ImportError:
    BaseModel = None

#: A model's message is published by field name, and validated by name too,
#: whatever aliases its fields have: from pydantic 2.11, which takes
#: ``by_name``. Before it, a model takes field names only where it has no
#: aliases, or sets ``populate_by_name``.
_BY_NAME: dict[str, Any] = (
    {"by_name": True}
    if BaseModel is not None
    and "by_name" in inspect.signature(BaseModel.model_validate_json).parameters
    else {}
)


@functools.lru_cache(maxsize=None)
def _by_name(model: Any) -> dict[str, Any]:
    """Return ``_BY_NAME`` if ``model.model_validate_json`` accepts ``by_name``."""
    if not _BY_NAME:
        return _BY_NAME
    try:
        params = inspect.signature(model.model_validate_json).parameters.values()
    except (TypeError, ValueError):
        return {}
    if any(p.name == "by_name" or p.kind is p.VAR_KEYWORD for p in params):
        return _BY_NAME
    return {}


_UNION_ORIGINS = (Union, getattr(types, "UnionType", Union))
_json_ref = ForwardRef("JSON", module=__name__)
# Union syntax keeps these aliases compatible with Python 3.9.

if TYPE_CHECKING:
    JSON = Union[dict[str, "JSON"], list["JSON"], str, int, float, bool, None]

    from pydantic import BaseModel as _PydanticBaseModel

    Payload = Union[_PydanticBaseModel, JSON, bytes]
else:
    # Resolve the recursive alias in this module, even when a handler imports
    # pubsub under an alias or imports Message without importing JSON directly.
    JSON = Union[dict[str, _json_ref], list[_json_ref], str, int, float, bool, None]
    Payload = (
        Union[BaseModel, JSON, bytes] if BaseModel is not None else Union[JSON, bytes]
    )

_T = TypeVar("_T", bound=Payload)
# Unbounded: a JSON literal such as {"id": 1} infers as dict[str, int], which
# is not a JSON, when no topic gives the expected type.
_T_co = TypeVar("_T_co", covariant=True)
# Defaulted, so that a bare ``Publisher`` passed to ``ref`` is a complete type:
# mypy's --disallow-any-generics otherwise reads it as an abstract class.
_T_contra = TypeVarDefault("_T_contra", bound=Payload, contravariant=True, default=Any)


def _without_annotations(tp: Any) -> Any:
    while get_origin(tp) is Annotated:
        tp = get_args(tp)[0]
    return tp


def _validate_payload_type(payload_type: Any) -> None:
    """Check decoder support, without validating individual JSON values."""
    payload_type = _without_annotations(payload_type)
    if payload_type is bytes or (
        BaseModel is not None
        and isinstance(payload_type, type)
        and issubclass(payload_type, BaseModel)
    ):
        return

    pending = [payload_type]
    seen: set[int] = set()
    while pending:
        current = _without_annotations(pending.pop())
        if id(current) in seen:
            continue
        seen.add(id(current))
        if current in (Any, str, int, float, bool, type(None), None, list, dict):
            continue
        # Only our recursive JSON alias is supported, not arbitrary forward refs.
        if current is _json_ref:
            continue
        origin, args = get_origin(current), get_args(current)
        if origin in _UNION_ORIGINS or origin is list:
            pending.extend(args)
        elif origin is dict and (not args or args[0] in (str, Any)):
            pending.extend(args[1:])
        else:
            raise TypeError(
                f"Unsupported Pub/Sub payload type {payload_type!r}. Use JSON "
                "types, bytes, or a top-level Pydantic v2 model. "
                "Use Subscription[bytes] for custom decoding. "
                "Pass types directly rather than as string forward references."
            )


def _decode_message_data(payload_type: Any, data: bytes) -> Payload:
    """Decode using the subscription's validated type argument.

    Bytes pass through unchanged. Pydantic v2 models validate their own JSON.
    Other supported annotations use ordinary JSON decoding; nested annotations
    do not coerce or validate JSON values. Use a model for field validation.
    """
    payload_type = _without_annotations(payload_type)
    if payload_type is bytes:
        return data

    if (
        BaseModel is not None
        and isinstance(payload_type, type)
        and issubclass(payload_type, BaseModel)
    ):
        try:
            return payload_type.model_validate_json(data, **_by_name(payload_type))
        except ValueError as error:
            raise ValueError(
                f"Cannot decode Pub/Sub message as {payload_type.__name__}. "
                f"Update the published payload or the model fields. {error}"
            ) from error

    try:
        value = json.loads(data)
    except json.JSONDecodeError as error:
        raise ValueError(
            f"Cannot decode Pub/Sub message as JSON at line {error.lineno}, "
            f"column {error.colno}: {error.msg}. Publish valid JSON or use "
            "Subscription[bytes] to handle the raw payload."
        ) from error
    except UnicodeDecodeError as error:
        raise ValueError(
            "Cannot decode Pub/Sub message: invalid text encoding. "
            "Publish JSON encoded as UTF-8, UTF-16, or UTF-32, or use "
            "Subscription[bytes] to handle the raw payload."
        ) from error

    return value


@dataclass(frozen=True)
class Message(Generic[_T]):
    """A delivered message with its decoded payload and provider metadata.

    Attributes:
        data: The payload decoded according to the subscription's type argument.
        raw_data: The original payload bytes.
        attributes: Message attributes supplied alongside the payload.
        id: The provider-assigned message identifier.
        delivery_attempt: The delivery attempt number, starting at 1. On GCP,
            it counts the message's failed deliveries plus one, so a message
            redelivered because an earlier one with its ordering key failed may
            keep its number.
        publish_time: The publication time as a UTC datetime.
        ordering_key: The ordering key, if supplied.
    """

    data: _T
    raw_data: bytes
    attributes: dict[str, str]
    id: str
    delivery_attempt: int
    publish_time: datetime
    ordering_key: str | None

    @classmethod
    def _from_native(cls, message: _native.PubSubMessage, data: _T) -> Message:
        return cls(
            data=data,
            raw_data=message.data,
            # The attributes carrying Request Context are Encore's: the
            # handler reads the fields from its context.
            attributes={
                k: v
                for k, v in message.attributes.items()
                if not reqfields.is_attribute(k)
            },
            id=message.id,
            delivery_attempt=message.delivery_attempt,
            publish_time=message.publish_time,
            ordering_key=message.ordering_key,
        )


#: The message attribute each published message carries its payload's format
#: in: ``"application/json"``, or ``"application/octet-stream"`` for a
#: ``bytes`` payload. It tells a subscriber that reads ``raw_data`` how to
#: read the bytes. A publisher that sets it in ``attributes`` keeps its own
#: value, to name the format of a ``bytes`` payload, say.
CONTENT_TYPE_ATTRIBUTE = "encore_content_type"


def _with_content_type(
    attributes: Mapping[str, str] | None, value: Any
) -> dict[str, str]:
    """Return a copy of ``attributes`` naming ``value``'s content type.

    Attributes that name one already keep it.
    """
    out = dict(attributes or {})
    out.setdefault(
        CONTENT_TYPE_ATTRIBUTE,
        "application/octet-stream" if isinstance(value, bytes) else "application/json",
    )
    return out


def _serialize_payload(value: Any) -> bytes:
    if isinstance(value, bytes):
        return value

    if BaseModel is not None and isinstance(value, BaseModel):
        return value.model_dump_json().encode("utf-8")

    try:
        # Not the NaN and Infinity JSON has no form for, which the other
        # languages' subscribers reject.
        return json.dumps(value, allow_nan=False).encode("utf-8")
    except (TypeError, ValueError) as error:
        raise TypeError(
            f"Cannot publish Pub/Sub message: {error}. Use JSON values (without "
            "NaN or Infinity), bytes, or a top-level Pydantic v2 model. "
            "Dataclasses and models nested in plain JSON containers are not supported."
        ) from error


#: Maximum number of messages accepted by a single ``publish_batch`` call.
MAX_BATCH_SIZE = 1000


@dataclass(frozen=True)
class BatchMessage(Generic[_T_co]):
    """A message to publish to a :class:`Topic` via ``publish_batch``.

    Attributes:
        data: A JSON value, bytes, or a top-level Pydantic v2 model.
        attributes: Optional string metadata sent alongside the payload.
    """

    data: _T_co
    attributes: Mapping[str, str] | None = None


@dataclass(frozen=True)
class OrderedBatchMessage(Generic[_T_co]):
    """A message to publish to an :class:`OrderedTopic` via ``publish_batch``.

    Attributes:
        data: A JSON value, bytes, or a top-level Pydantic v2 model.
        ordering_key: The key grouping messages for ordered delivery.
        attributes: Optional string metadata sent alongside the payload.
    """

    data: _T_co
    ordering_key: str
    attributes: Mapping[str, str] | None = None


class PublishBatchError(EncoreError):
    """Raised when one or more messages in a batch failed to publish.

    Attributes:
        results: Per-message outcomes in input order: either the published
            message ID (``str``) or the exception describing why that message
            failed.
    """

    results: list[str | Exception]

    def __init__(self, results: list[str | Exception]) -> None:
        """Create an error summarizing the failed entries in ``results``."""
        failed = [r for r in results if isinstance(r, Exception)]
        first = f": {failed[0]}" if failed else ""
        super().__init__(
            f"{len(failed)} of {len(results)} messages failed to publish{first}"
        )
        self.results = results


class Publisher(Protocol[_T_contra]):
    """Permission protocol for publishing to a :class:`Topic`.

    ``topic.ref(pubsub.Publisher)`` returns a scoped reference that can only
    publish to the topic. :class:`Topic` also satisfies this protocol, so code
    annotated with ``Publisher[T]`` accepts either.
    """

    @property
    def name(self) -> str:
        """The topic's name."""
        ...

    async def publish(
        self, message: _T_contra, attributes: dict[str, str] | None = None
    ) -> str:
        """Publish a message and return its provider-assigned identifier."""
        ...

    async def publish_batch(
        self, messages: Sequence[BatchMessage[_T_contra]]
    ) -> list[str]:
        """Publish messages and return their identifiers in input order."""
        ...


class OrderedPublisher(Protocol[_T_contra]):
    """Permission protocol for publishing to an :class:`OrderedTopic`.

    ``topic.ref(pubsub.OrderedPublisher)`` returns a scoped reference that can
    only publish to the topic. :class:`OrderedTopic` also satisfies this
    protocol, so code annotated with ``OrderedPublisher[T]`` accepts either.
    """

    @property
    def name(self) -> str:
        """The topic's name."""
        ...

    async def publish(
        self,
        message: _T_contra,
        ordering_key: str,
        attributes: dict[str, str] | None = None,
    ) -> str:
        """Publish a message and return its provider-assigned identifier."""
        ...

    async def publish_batch(
        self, messages: Sequence[OrderedBatchMessage[_T_contra]]
    ) -> list[str]:
        """Publish messages and return their identifiers in input order."""
        ...


#: The attributes each permission grants a reference to a topic.
_PERMISSIONS: dict[type, tuple[str, ...]] = {
    Publisher: ("name", "publish", "publish_batch"),
    OrderedPublisher: ("name", "publish", "publish_batch"),
}


class Topic(Generic[_T]):
    """A Pub/Sub topic declared at module scope."""

    def __init__(
        self,
        name: str,
        *,
        exactly_once: bool = False,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare a Pub/Sub topic.

        Args:
            name: The topic's resource name.
            exactly_once: Whether to request exactly-once delivery instead of
                the default at-least-once delivery.
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).
        """
        self._name = name
        self._exactly_once = exactly_once
        self._handle = Lazy(lambda: runtime().pubsub_topic(name))

    @property
    def _impl(self) -> _native.PubSubTopic:
        return self._handle.get()

    @property
    def name(self) -> str:
        """The topic's declared name."""
        return self._name

    @classmethod
    def named(cls, name: str) -> Topic[_T]:
        """Reference an existing topic declared by another service.

        The declaring service may be written in another language. Construct
        ``Topic`` directly to declare a new topic.

        Args:
            name: The topic name as a string literal for static resolution.

        Returns:
            A reference to the configured topic.
        """
        return cls(name)

    def ref(self, perms: TypeForm[Publisher[Any]], /) -> Publisher[_T]:
        """Return a scoped reference granting only the specified permission.

        Use this to pass a topic to code that should only publish to it. The
        reference shares the topic's underlying connection and is inexpensive
        to create.

        Args:
            perms: ``pubsub.Publisher``, or a ``Protocol`` subclassing it.

        Returns:
            A reference exposing only the methods granted by ``perms``.
            Accessing any other attribute raises ``AttributeError``.

        Raises:
            TypeError: If ``perms`` is not a valid permission for ``Topic``.
        """
        return cast("Publisher[_T]", _TopicRef(self, _granted(self, perms, Publisher)))

    async def publish(
        self, message: _T, attributes: dict[str, str] | None = None
    ) -> str:
        """Publish a message and return its provider-assigned identifier.

        Args:
            message: A JSON value, bytes, or a top-level Pydantic v2 model.
            attributes: Optional string metadata sent alongside the payload.

        Returns:
            The published message identifier.

        Raises:
            TypeError: If the payload cannot be serialized as a supported type.
        """
        payload = _serialize_payload(message)
        context = testscope.outgoing()
        attrs = _with_request_context(
            _with_content_type(attributes, message),
            reqfields.message_attributes(context),
        )
        if (test := _test(self)) is not None:
            return test._core().record_published(self._name, payload, attrs)
        return await self._impl.publish(
            payload, attrs, source=active_ctx_bytes(context)
        )

    async def publish_batch(self, messages: Sequence[BatchMessage[_T]]) -> list[str]:
        """Publish up to ``MAX_BATCH_SIZE`` messages and return their identifiers.

        Batch publishing is not atomic: individual messages may fail while
        others succeed.

        Args:
            messages: Sequence of :class:`BatchMessage` items to publish.

        Returns:
            Published message identifiers in input order. Returns ``[]`` if
            ``messages`` is empty.

        Raises:
            TypeError: If any item is not a ``BatchMessage`` or its payload
                cannot be serialized. No messages are published.
            PublishBatchError: If one or more messages failed to publish.
                Inspect ``err.results`` for per-message outcomes.
            EncoreError: If the batch itself is rejected (for example, exceeding
                ``MAX_BATCH_SIZE``). No messages are published.
        """
        _check_batch_size(messages)
        entries = []
        for message in messages:
            if not isinstance(message, BatchMessage):
                raise TypeError(
                    f"Topic.publish_batch expects BatchMessage values, not "
                    f"{type(message).__name__}: pass "
                    "pubsub.BatchMessage(data, attributes)."
                )
            entries.append(
                (
                    _serialize_payload(message.data),
                    _with_content_type(message.attributes, message.data),
                    None,
                )
            )
        return await _publish_batch(self, entries)


class OrderedTopic(Generic[_T]):
    """An ordered Pub/Sub topic declared at module scope.

    Messages sharing an ordering key are delivered in publish order: one that
    fails is retried before later messages with its key are delivered. On GCP,
    later messages already received when one fails can be handled before its
    retry, and are then delivered again after it, so handlers must be
    idempotent.
    """

    def __init__(
        self,
        name: str,
        *,
        exactly_once: bool = False,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare an ordered Pub/Sub topic.

        Args:
            name: The topic's resource name.
            exactly_once: Whether to request exactly-once delivery instead of
                the default at-least-once delivery.
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).
        """
        self._name = name
        self._exactly_once = exactly_once
        self._handle = Lazy(lambda: runtime().pubsub_topic(name))

    @property
    def _impl(self) -> _native.PubSubTopic:
        return self._handle.get()

    @property
    def name(self) -> str:
        """The topic's declared name."""
        return self._name

    @classmethod
    def named(cls, name: str) -> OrderedTopic[_T]:
        """Reference an existing ordered topic declared by another service.

        The declaring service may be written in another language. Construct
        ``OrderedTopic`` directly to declare a new topic.

        Args:
            name: The topic name as a string literal for static resolution.

        Returns:
            A reference to the configured topic.
        """
        return cls(name)

    def ref(self, perms: TypeForm[OrderedPublisher[Any]], /) -> OrderedPublisher[_T]:
        """Return a scoped reference granting only the specified permission.

        Use this to pass a topic to code that should only publish to it. The
        reference shares the topic's underlying connection and is inexpensive
        to create.

        Args:
            perms: ``pubsub.OrderedPublisher``, or a ``Protocol`` subclassing it.

        Returns:
            A reference exposing only the methods granted by ``perms``.
            Accessing any other attribute raises ``AttributeError``.

        Raises:
            TypeError: If ``perms`` is not a valid permission for
                ``OrderedTopic``.
        """
        return cast(
            "OrderedPublisher[_T]",
            _TopicRef(self, _granted(self, perms, OrderedPublisher)),
        )

    async def publish(
        self, message: _T, ordering_key: str, attributes: dict[str, str] | None = None
    ) -> str:
        """Publish a message and return its provider-assigned identifier.

        Args:
            message: A JSON value, bytes, or a top-level Pydantic v2 model.
            ordering_key: The key grouping messages for ordered delivery.
            attributes: Optional string metadata sent alongside the payload.

        Returns:
            The published message identifier.

        Raises:
            TypeError: If the payload cannot be serialized as a supported type.
        """
        payload = _serialize_payload(message)
        context = testscope.outgoing()
        attrs = _with_request_context(
            _with_content_type(attributes, message),
            reqfields.message_attributes(context),
        )
        if (test := _test(self)) is not None:
            return test._core().record_published(
                self._name, payload, attrs, ordering_key
            )
        return await self._impl.publish(
            payload,
            attrs,
            source=active_ctx_bytes(context),
            ordering_key=ordering_key,
        )

    async def publish_batch(
        self, messages: Sequence[OrderedBatchMessage[_T]]
    ) -> list[str]:
        """Publish up to ``MAX_BATCH_SIZE`` messages and return their identifiers.

        Batch publishing is not atomic: individual messages may fail while
        others succeed. Messages sharing an ordering key are published in input
        order, and if one fails, subsequent messages with the same ordering key
        are not published.

        Args:
            messages: Sequence of :class:`OrderedBatchMessage` items to publish.

        Returns:
            Published message identifiers in input order. Returns ``[]`` if
            ``messages`` is empty.

        Raises:
            TypeError: If any item is not an ``OrderedBatchMessage`` or its
                payload cannot be serialized. No messages are published.
            ValueError: If any message has an empty ordering key. No messages
                are published.
            PublishBatchError: If one or more messages failed to publish.
                Inspect ``err.results`` for per-message outcomes.
            EncoreError: If the batch itself is rejected (for example, exceeding
                ``MAX_BATCH_SIZE``). No messages are published.
        """
        _check_batch_size(messages)
        entries = []
        for index, message in enumerate(messages):
            if not isinstance(message, OrderedBatchMessage):
                raise TypeError(
                    f"OrderedTopic.publish_batch expects OrderedBatchMessage values, "
                    f"not {type(message).__name__}: pass "
                    "pubsub.OrderedBatchMessage(data, ordering_key, attributes)."
                )
            # Refused before anything is sent, as the other SDKs do: the
            # core would refuse only this message.
            if not message.ordering_key:
                raise ValueError(
                    f"message {index} of the batch has an empty ordering key: "
                    "messages on an ordered topic require a non-empty ordering key"
                )
            entries.append(
                (
                    _serialize_payload(message.data),
                    _with_content_type(message.attributes, message.data),
                    message.ordering_key,
                )
            )
        return await _publish_batch(self, entries)


def _test(topic: Topic[Any] | OrderedTopic[Any]) -> testscope.Scope | None:
    """The test publishing to ``topic``, which records what it publishes.

    None when the process runs no tests: then it is sent. So it is in a
    system test, where the subscriptions handle it in the services that
    declare them: it carries the test, which ``testscope.outgoing`` adds to
    the context it is published in.
    """
    if testscope.testing() and testscope.system():
        return None
    return testscope.scope_for(f"topic {topic._name!r}")


def _check_batch_size(messages: Sequence[object]) -> None:
    """Refuse a batch with more than ``MAX_BATCH_SIZE`` messages before serialization."""
    if len(messages) > MAX_BATCH_SIZE:
        raise EncoreError(
            f"a batch can contain at most {MAX_BATCH_SIZE} messages, "
            f"and this one has {len(messages)}"
        )


async def _publish_batch(
    topic: Topic[Any] | OrderedTopic[Any],
    messages: list[tuple[bytes, Mapping[str, str] | None, str | None]],
) -> list[str]:
    """Publish ``messages`` as ``(payload, attributes, ordering_key)`` tuples."""
    if not messages:
        return []
    context = testscope.outgoing()
    fields = reqfields.message_attributes(context)
    entries = [
        (payload, _with_request_context(attributes, fields), key)
        for payload, attributes, key in messages
    ]
    if (test := _test(topic)) is not None:
        core = test._core()
        return [
            core.record_published(topic._name, payload, attrs, key)
            for payload, attrs, key in entries
        ]
    answers = await topic._impl.publish_batch(entries, source=active_ctx_bytes(context))
    results: list[str | Exception] = [
        id if id is not None else EncoreError(error or "message failed to publish")
        for id, error in answers
    ]
    if any(isinstance(r, Exception) for r in results):
        raise PublishBatchError(results)
    return [r for r in results if isinstance(r, str)]


def _granted(
    topic: Topic[Any] | OrderedTopic[Any], perms: object, kind: type
) -> dict[type, tuple[str, ...]]:
    """Validate and resolve the permissions requested for ``topic``."""
    cls = get_origin(perms) or perms
    if not (isinstance(cls, type) and is_protocol(cls)):
        raise TypeError(
            f"{type(topic).__name__}.ref takes a permission, such as "
            f"pubsub.{kind.__name__}, not {perms!r}"
        )
    found = [base for base in cls.__mro__ if base in _PERMISSIONS]
    if not found:
        raise TypeError(
            f"{cls.__name__} is not a permission on a topic: pass "
            f"pubsub.{kind.__name__}, or a Protocol that subclasses it"
        )
    for perm in found:
        if perm is not kind:
            raise TypeError(
                f"{type(topic).__name__} {topic.name!r} cannot grant "
                f"{perm.__name__}: pass pubsub.{kind.__name__}"
            )
    return {perm: _PERMISSIONS[perm] for perm in found}


class _TopicRef:
    """Scoped reference exposing only the methods granted by its permissions."""

    __slots__ = ("_topic", "_granted")

    def __init__(
        self,
        topic: Topic[Any] | OrderedTopic[Any],
        granted: dict[type, tuple[str, ...]],
    ) -> None:
        self._topic = topic
        self._granted = granted

    def __getattr__(self, attr: str) -> Any:
        # Unset, as on a copy being made: not looked up through itself.
        if attr in _TopicRef.__slots__:
            raise AttributeError(attr)
        for attrs in self._granted.values():
            if attr in attrs:
                return getattr(self._topic, attr)
        # A topic has one permission, so no other grants more: an attribute
        # is the permission's, or no reference's.
        has = ", ".join(perm.__name__ for perm in self._granted)
        grants = ", ".join(a for attrs in self._granted.values() for a in attrs)
        raise AttributeError(
            f"a reference to topic {self._topic.name!r} has no attribute "
            f"{attr!r}: its permission {has} grants only {grants}"
        )

    def __dir__(self) -> list[str]:
        return sorted({a for attrs in self._granted.values() for a in attrs})

    def __repr__(self) -> str:
        has = ", ".join(perm.__name__ for perm in self._granted)
        return f"<{has} reference to topic {self._topic.name!r}>"


_subscriptions: list[Subscription] = []


def _with_request_context(
    attributes: Mapping[str, str] | None, fields: Mapping[str, str] | None = None
) -> dict[str, str]:
    """Merge the current Request Context attributes into ``attributes``."""
    out = {k: v for k, v in (attributes or {}).items() if not reqfields.is_attribute(k)}
    out.update(reqfields.message_attributes() if fields is None else fields)
    return out


def _handler_context(message: _native.PubSubMessage) -> context_api.Context:
    """Build the OpenTelemetry and Request Context for a message delivery."""
    ctx = context_api.Context()
    raw = message.span_context
    span_ctx = span_context_from_bytes(raw, message.tracestate) if raw else None
    if span_ctx is not None:
        ctx = trace.set_span_in_context(NonRecordingSpan(span_ctx), ctx)
    fields = reqfields.from_message_attributes(message.attributes)
    return reqfields.with_fields(fields, ctx) if fields else ctx


class SubscriptionLoopError(RuntimeError):
    """Raised when starting a subscription that is already running on another open event loop."""


class Subscription(Generic[_T]):
    """A Pub/Sub subscription and async handler declared at module scope.

    Await ``encore.start()`` to start consuming messages on the application's
    asyncio event loop. The type argument selects payload decoding; omitting it
    uses ordinary JSON decoding.

    A subscription runs on one event loop at a time. Once that loop closes (for
    example, after a test client's lifespan finishes), calling
    ``encore.start()`` on a new loop moves the subscription to the new loop.
    """

    def __init__(
        self,
        topic: Topic[_T] | OrderedTopic[_T],
        name: str,
        *,
        handler: Callable[[Message[_T]], Awaitable[None]],
        ack_deadline: str | None = None,
        max_lease_duration: str | None = None,
        message_retention: str | None = None,
        min_backoff: str | None = None,
        max_backoff: str | None = None,
        max_attempts: int | None = None,
        max_concurrency: int | None = None,
        filter: str | None = None,
        worker: str | None = None,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare a subscription and register its handler for startup.

        Timing and retry options configure provisioning through Encore's parser.
        Passing ``None`` leaves an option at its platform default.

        Args:
            topic: The topic to subscribe to.
            name: The subscription name within the topic.
            handler: An async callable receiving each decoded :class:`Message`.
            ack_deadline: How long the broker waits for acknowledgment before it
                can redeliver a message, as a duration string (default 30 seconds).
                GCP pull uses this deadline for the initial lease and each renewal,
                rounded up to whole seconds and limited to 10–600 seconds. GCP push
                uses it directly.
            max_lease_duration: How long Encore renews a pulled message's lease
                from receipt, including time queued, as a duration string.
                Defaults to one hour or ``ack_deadline``, whichever is longer.
                Must be at least ``ack_deadline``. SQS caps this at 12 hours.
                When renewals stop, the handler keeps running and the broker
                may redeliver the message. Ignored for push subscriptions.
            message_retention: How long unacknowledged messages are retained,
                as a duration string.
            min_backoff: Minimum retry delay, as a duration string.
            max_backoff: Maximum retry delay, as a duration string.
            max_attempts: Maximum number of times a message is delivered,
                including the first delivery, before it is dead-lettered
                (defaults to 100). Must be between 1 (no retries) and 100,
                written as an integer literal so Encore's static analyzer can
                read it. On GCP, the minimum is 5, so lower values behave as 5.
            max_concurrency: Maximum number of concurrent handler calls in each
                service instance (defaults to 100). Must be at least 1, written
                as an integer literal. On an ordered topic, messages sharing an
                ordering key are handled one at a time. It has no effect on GCP
                Cloud Run for unordered topics, whose messages are pushed with a
                concurrency GCP adapts.
            filter: Optional attribute filter expression selecting which
                messages are delivered to this subscription (``None`` delivers
                all messages). Written in a portable subset of CEL
                (https://cel.dev), the language policies are written in, for
                example ``'attrs.region in ["eu-west-1", "eu-north-1"] &&
                !attrs.kind.startsWith("test-")'``. Supports ``==``, ``!=``,
                ``in [...]``, and ``.startsWith(...)`` on ``attrs.name`` (or
                ``attrs["iana.org-lang"]`` for names with characters outside
                letters, digits, and ``_``), ``has(attrs.name)`` (or
                ``"iana.org-lang" in attrs``) for presence checks, and
                ``&&``, ``||``, ``!``, and parentheses. An absent attribute
                reads as the empty string, so value checks evaluate to false
                when it is absent (and negated checks evaluate to true). Must
                be a string literal so Encore's static analyzer can validate
                it against cloud limits.
            worker: Optional name of a worker process (declared under
                ``workers`` in ``encore.service.json``) that should consume
                this subscription exclusively; other processes of the service
                will not consume it. When ``None``, the service's main process
                consumes it. Must be a string literal so Encore's static
                analyzer can read it.
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).

        Raises:
            TypeError: If ``handler`` is not callable.
        """
        if not callable(handler):
            raise TypeError(
                "Subscription handler must be callable. "
                "Pass an async function, for example handler=handle_order, "
                "rather than calling it with handler=handle_order()."
            )
        self._topic = topic
        self._name = name
        self._handler = handler
        self._handle = Lazy(self._resolve)
        self._consumer: asyncio.Future[None] | None = None
        _subscriptions.append(self)

    @property
    def name(self) -> str:
        """The subscription's declared name within its topic."""
        return self._name

    def _payload_type(self) -> Any:
        # Generic instance metadata is available after construction, at startup.
        args = get_args(getattr(self, "__orig_class__", None))
        tp = args[0] if args else JSON
        _validate_payload_type(tp)
        return tp

    async def _dispatch(self, tp: Any, message: _native.PubSubMessage) -> None:
        """Run the handler on a message, in the context its delivery gives it."""
        token = context_api.attach(_handler_context(message))
        try:
            data = _decode_message_data(tp, message.data)
            await self._handler(Message._from_native(message, data))
        finally:
            context_api.detach(token)

    def _resolve(self) -> _native.PubSubSubscription:
        tp = self._payload_type()

        async def dispatch(message: _native.PubSubMessage) -> None:
            await self._dispatch(tp, message)

        return runtime().pubsub_subscription(
            _native.PubSubSubscriptionConfig(
                topic_name=self._topic._name,
                subscription_name=self._name,
                handler=dispatch,
            )
        )

    def _check_loop(self) -> None:
        if self._consumer is not None:
            loop = self._consumer.get_loop()
            if loop is not asyncio.get_running_loop() and not loop.is_closed():
                raise SubscriptionLoopError(
                    "subscription already started on a different asyncio loop"
                )

    def _start(self) -> asyncio.Future[None]:
        self._check_loop()
        # Started anew where the loop it ran on has closed: the native
        # subscription moves its handler to this one.
        if self._consumer is None or self._consumer.get_loop().is_closed():
            self._consumer = asyncio.ensure_future(self._handle.get().subscribe())
            self._consumer.add_done_callback(self._consumer_done)
        return self._consumer

    def _consumer_done(self, consumer: asyncio.Future[None]) -> None:
        if not consumer.cancelled() and (error := consumer.exception()) is not None:
            consumer.get_loop().call_exception_handler(
                {
                    "message": f"Encore subscription {self._topic._name}/{self._name} failed",
                    "exception": error,
                    "future": consumer,
                }
            )
