"""Wire-format Request Context storage in OpenTelemetry context.

Request Context fields (ADR 0009) travel with the active request context as
unpadded base64url-encoded JSON keyed by field name. Storing values in wire
form makes propagation zero-cost; values are decoded only when read. Every
incoming field is preserved and forwarded — including fields this service does
not declare — so intermediate services pass fields through transparently.

``encore.reqctx`` reads and sets fields; ``encore.clients`` forwards them to
app services; ``encore.server`` and :class:`Propagator` extract them from
incoming requests; and ``encore.pubsub`` passes all fields to the runtime,
which forwards those declared with ``pubsub=True``.

Field options come from the app-wide declaration in runtime config
(:func:`config_of`).
"""

from __future__ import annotations

import base64
import functools
import json
import re
import threading
from dataclasses import dataclass
from typing import Any, Iterable, Mapping, Optional, Set, Tuple, Union

from opentelemetry import context as context_api
from opentelemetry.propagators import textmap

#: Header prefix for Request Context fields on HTTP requests.
HEADER_PREFIX = "x-encore-meta-ctx-"
#: Attribute prefix for Request Context fields on Pub/Sub messages.
ATTRIBUTE_PREFIX = "encore_ctx_"
#: Span attribute prefix for traced Request Context fields.
SPAN_ATTRIBUTE_PREFIX = "encore.ctx."

#: Internal Request Context field identifying the active test under ``encore test``.
TEST_FIELD = "encore-test"
#: Span attribute name for the active test ID.
TEST_ID_ATTRIBUTE = "encore.test.id"

#: Maximum encoded size of a single field, in bytes.
MAX_VALUE_SIZE = 4096
#: Maximum encoded size of a field with ``pubsub=True`` (GCP Pub/Sub limit), in bytes.
MAX_PUBSUB_VALUE_SIZE = 1024
#: Maximum combined encoded size of all fields on a request, in bytes.
MAX_SIZE = 8192

_KEY = context_api.create_key("encore-request-context")

_NAME = re.compile(r"[a-z](?:[a-z0-9-]{0,61}[a-z0-9])?")


@dataclass(frozen=True)
class Config:
    """Propagation options for a declared Request Context field."""

    #: Whether the field is propagated on Pub/Sub messages.
    pubsub: bool = False
    #: Whether the field is recorded on request spans.
    trace: bool = False


_configs: dict[str, Config] = {}
_configs_lock = threading.Lock()


def valid_name(name: str) -> bool:
    """Return whether ``name`` is a valid kebab-case Request Context field name.

    Valid names are 1 to 63 lowercase letters, digits, and hyphens, starting
    with a letter and ending with a letter or digit.
    """
    return _NAME.fullmatch(name) is not None


def declare(name: str, config: Config) -> None:
    """Record the local propagation config for field ``name``."""
    with _configs_lock:
        _configs[name] = config


def config_of(name: str) -> Config:
    """Return the propagation config for field ``name``.

    Reads from the app-wide runtime config when available so fields referenced
    by name inherit their declared options, falling back to local declarations.
    """
    declared = _declared(name)
    return declared if declared is not None else _configs.get(name, Config())


@functools.cache
def _declared(name: str) -> Optional[Config]:
    """Return the runtime config entry for field ``name``, if any."""
    from .runtime import runtime

    declared = runtime().reqctx_field(name)
    if declared is None:
        return None
    pubsub, trace = declared
    return Config(pubsub=pubsub, trace=trace)


def encode(data: Any) -> str:
    """Encode a JSON value to unpadded base64url wire form.

    Raises:
        ValueError: If ``data`` contains ``NaN`` or infinite floats.
    """
    raw = json.dumps(
        data, separators=(",", ":"), ensure_ascii=False, allow_nan=False
    ).encode()
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode("ascii")


def decode(value: str) -> Any:
    """Decode a wire-format field value back into a JSON value.

    Raises:
        ValueError: If ``value`` is not valid unpadded base64url or valid JSON.
    """
    try:
        raw = base64.urlsafe_b64decode(value + "=" * (-len(value) % 4))
    except (ValueError, TypeError):
        raise ValueError("not valid unpadded base64url") from None
    try:
        return json.loads(raw)
    except ValueError as error:
        # Say where the JSON is wrong, never what it holds: a field may hold
        # who a request is made for.
        pos = getattr(error, "pos", None)
        where = f" (error at byte {pos})" if pos is not None else ""
        raise ValueError(f"not valid JSON{where}") from None


def current(context: Optional[context_api.Context] = None) -> Mapping[str, str]:
    """Return the wire-format fields stored in ``context`` (or the current context)."""
    fields = context_api.get_value(_KEY, context)
    return fields if isinstance(fields, Mapping) else {}


def with_fields(
    fields: Mapping[str, str], context: Optional[context_api.Context] = None
) -> context_api.Context:
    """Return a copy of ``context`` containing a snapshot of ``fields``."""
    return context_api.set_value(_KEY, dict(fields), context)


def with_live_fields(
    fields: dict, context: Optional[context_api.Context] = None
) -> context_api.Context:
    """Return a copy of ``context`` referencing the mutable ``fields`` dict directly.

    Gateway middleware hooks run with a live mapping so outbound calls reflect
    fields set earlier in the same hook.
    """
    return context_api.set_value(_KEY, fields, context)


def with_value(
    name: str, value: str, context: Optional[context_api.Context] = None
) -> context_api.Context:
    """Return a copy of ``context`` with field ``name`` set to wire value ``value``.

    Raises:
        ValueError: If ``value`` exceeds the per-field limit or total request
            fields exceed the combined size limit.
    """
    if len(value) > MAX_VALUE_SIZE:
        raise ValueError(
            f"encodes to {len(value)} bytes, exceeding the {MAX_VALUE_SIZE}-byte per-field limit"
        )
    if config_of(name).pubsub and len(value) > MAX_PUBSUB_VALUE_SIZE:
        raise ValueError(
            f"encodes to {len(value)} bytes, exceeding the {MAX_PUBSUB_VALUE_SIZE}-byte "
            "limit for Pub/Sub fields"
        )
    fields = dict(current(context))
    fields[name] = value
    size = sum(len(v) for v in fields.values())
    if size > MAX_SIZE:
        raise ValueError(
            f"brings total encoded request fields to {size} bytes, exceeding the "
            f"{MAX_SIZE}-byte limit"
        )
    return with_fields(fields, context)


def without(
    name: str, context: Optional[context_api.Context] = None
) -> context_api.Context:
    """Return a copy of ``context`` with field ``name`` removed."""
    fields = current(context)
    if name not in fields:
        return context if context is not None else context_api.get_current()
    return with_fields({k: v for k, v in fields.items() if k != name}, context)


def _text(value: Union[str, bytes]) -> str:
    return value.decode("latin-1") if isinstance(value, bytes) else value


def header_field(name: Union[str, bytes]) -> Optional[str]:
    """Return the field name carried by HTTP header ``name``, or ``None``."""
    lowered = _text(name).lower()
    if not lowered.startswith(HEADER_PREFIX):
        return None
    field = lowered[len(HEADER_PREFIX) :]
    return field if valid_name(field) else None


def from_headers(
    headers: Iterable[Tuple[Union[str, bytes], Union[str, bytes]]],
) -> dict:
    """Extract wire-format Request Context fields from HTTP headers (first value wins).

    Accepts case-insensitive ``str`` or ``bytes`` names and values (such as
    ASGI header tuples).
    """
    fields: dict = {}
    for name, value in headers:
        field = header_field(name)
        if field is not None and field not in fields:
            fields[field] = _text(value)
    return fields


def message_attributes(context: Optional[context_api.Context] = None) -> dict:
    """Return Pub/Sub message attributes for all Request Context fields in ``context``.

    The runtime filters these to fields declared with ``pubsub=True`` when
    publishing.
    """
    return {ATTRIBUTE_PREFIX + name: value for name, value in current(context).items()}


def is_attribute(key: str) -> bool:
    """Return whether Pub/Sub attribute ``key`` carries a Request Context field."""
    return key.startswith(ATTRIBUTE_PREFIX)


def from_message_attributes(attributes: Mapping[str, str]) -> dict:
    """Extract Request Context fields from delivered Pub/Sub message attributes.

    Only valid field names within the Pub/Sub size limit are accepted. The
    runtime additionally restricts delivery to fields declared with
    ``pubsub=True``.
    """
    fields = {}
    for key, value in attributes.items():
        if not is_attribute(key):
            continue
        name = key[len(ATTRIBUTE_PREFIX) :]
        if valid_name(name) and len(value) <= MAX_PUBSUB_VALUE_SIZE:
            fields[name] = value
    return fields


def span_attributes(context: Optional[context_api.Context] = None) -> dict:
    """Return span attributes for all ``trace=True`` fields in ``context``.

    User fields are exported as ``encore.ctx.<name>`` with their JSON string
    value. The internal test field is exported as ``encore.test.id``.
    """
    out = {}
    for name, value in current(context).items():
        if not config_of(name).trace:
            continue
        try:
            raw = base64.urlsafe_b64decode(value + "=" * (-len(value) % 4))
            if name == TEST_FIELD:
                test_id = json.loads(raw)
                if isinstance(test_id, str):
                    out[TEST_ID_ATTRIBUTE] = test_id
                continue
            out[SPAN_ATTRIBUTE_PREFIX + name] = raw.decode()
        except (ValueError, TypeError):
            continue
    return out


class Propagator(textmap.TextMapPropagator):
    """Extract-only OpenTelemetry propagator for Request Context headers.

    Injection is intentionally a no-op so arbitrary instrumented HTTP clients
    never leak Request Context fields to external hosts; ``encore.clients``
    adapters inject fields exclusively for requests to app services.
    """

    def extract(
        self,
        carrier: textmap.CarrierT,
        context: Optional[context_api.Context] = None,
        getter: textmap.Getter[textmap.CarrierT] = textmap.default_getter,
    ) -> context_api.Context:
        """Return ``context`` with each Request Context field ``carrier`` holds set.

        A field replaces the value ``context`` had for it. Fields ``context``
        has and ``carrier`` does not hold are kept.
        """
        fields = {}
        for key in getter.keys(carrier):
            name = header_field(key)
            if name is None or name in fields:
                continue
            values = getter.get(carrier, key)
            if values:
                fields[name] = values[0]
        if context is None:
            context = context_api.Context()
        if not fields:
            return context
        return with_fields({**current(context), **fields}, context)

    def inject(
        self,
        carrier: textmap.CarrierT,
        context: Optional[context_api.Context] = None,
        setter: textmap.Setter[textmap.CarrierT] = textmap.default_setter,
    ) -> None:
        """No-op; see :class:`Propagator` for details."""

    @property
    def fields(self) -> Set[str]:
        """Empty set because :meth:`inject` sets no headers."""
        return set()


_installed = False
_install_lock = threading.Lock()


def install_propagator() -> None:
    """Add :class:`Propagator` to OpenTelemetry's global textmap propagator, once.

    Called by ``encore.start()`` and ``encore.run``, never on import. The
    propagator registered by then is kept: Encore's extraction is added to it.
    """
    global _installed
    with _install_lock:
        if _installed:
            return
        _installed = True
        from opentelemetry import propagate
        from opentelemetry.propagators.composite import CompositePropagator

        existing = propagate.get_global_textmap()
        propagate.set_global_textmap(CompositePropagator([existing, Propagator()]))
