"""Encoding spans as packed buffers.

The decoder documents the layouts in crates/encore_telemetry/src/packed.rs.
"""

from __future__ import annotations

import struct
from typing import Any, Mapping, NamedTuple, Optional, Sequence

from opentelemetry.trace import Link, SpanContext

VERSION = 1
HEADER_LEN = 120
ATTR_LEN = 24
ITEM_LEN = 8
EVENT_LEN = 24
LINK_LEN = 48

#: Length of a span context buffer: trace id, span id, flags.
CTX_LEN = 25

#: Bounds the buffer; the runtime enforces the real limits.
MAX_COUNT = 128

TYPE_STR = 0
TYPE_BOOL = 1
TYPE_I64 = 2
TYPE_F64 = 3
TYPE_STR_ARRAY = 4
TYPE_BOOL_ARRAY = 5
TYPE_I64_ARRAY = 6
TYPE_F64_ARRAY = 7

_I64_MAX = (1 << 63) - 1
_I64_MIN = -(1 << 63)

_U32 = struct.Struct("<I")
_U64 = struct.Struct("<Q")
_I64 = struct.Struct("<q")
_F64 = struct.Struct("<d")

Attributes = Optional[Mapping[str, Any]]


class Scope(NamedTuple):
    """An instrumentation scope; an empty version is none."""

    name: str
    version: str = ""


class Value(NamedTuple):
    t: int
    v: Any


def _clamp(v: int) -> int:
    return _I64_MAX if v > _I64_MAX else _I64_MIN if v < _I64_MIN else v


def to_value(v: object) -> Value | None:
    """An attribute value as a packed value; ``None`` when unsupported."""
    if isinstance(v, str):
        return Value(TYPE_STR, v)
    if isinstance(v, bool):
        return Value(TYPE_BOOL, v)
    if isinstance(v, int):
        return Value(TYPE_I64, _clamp(v))
    if isinstance(v, float):
        return Value(TYPE_F64, v)
    if isinstance(v, (list, tuple)):
        return _array_value(v)
    return None


def _array_value(arr: Sequence[object]) -> Value | None:
    """Typed by the first non-None item; items of other types are dropped."""
    first = next((x for x in arr if x is not None), None)
    if first is None or isinstance(first, str):
        return Value(TYPE_STR_ARRAY, [x for x in arr if isinstance(x, str)])
    if isinstance(first, bool):
        return Value(TYPE_BOOL_ARRAY, [x for x in arr if isinstance(x, bool)])
    if isinstance(first, (int, float)):
        nums = [
            x for x in arr if isinstance(x, (int, float)) and not isinstance(x, bool)
        ]
        if all(isinstance(x, int) for x in nums):
            return Value(TYPE_I64_ARRAY, [_clamp(int(x)) for x in nums])
        return Value(TYPE_F64_ARRAY, [float(x) for x in nums])
    return None


class _Event(NamedTuple):
    name: str
    time_unix_nanos: int
    first: int
    count: int


class _Link(NamedTuple):
    ctx: bytes
    tracestate: str
    first: int
    count: int


class PackedWriter:
    """A builder for one packed span buffer.

    Write span attributes first, then events and links in any order, and
    finally call finish().
    """

    def __init__(self) -> None:
        self._attrs: list[tuple[str, Value]] = []
        self._span_attr_count = 0
        self._events: list[_Event] = []
        self._links: list[_Link] = []

    def span_attrs(self, attrs: Attributes) -> PackedWriter:
        if self._attrs or self._events or self._links:
            raise ValueError("span attributes must be written first")
        self._push_attrs(attrs)
        self._span_attr_count = len(self._attrs)
        return self

    def event(
        self, name: str, time_unix_nanos: int, attrs: Attributes = None
    ) -> PackedWriter:
        if len(self._events) >= MAX_COUNT:
            return self
        first, count = self._push_attrs(attrs)
        self._events.append(_Event(name, time_unix_nanos, first, count))
        return self

    def link(
        self, ctx: bytes, tracestate: str, attrs: Attributes = None
    ) -> PackedWriter:
        """``ctx``: 25 bytes."""
        if len(self._links) >= MAX_COUNT:
            return self
        first, count = self._push_attrs(attrs)
        self._links.append(_Link(ctx, tracestate, first, count))
        return self

    def _push_attrs(self, attrs: Attributes) -> tuple[int, int]:
        first = len(self._attrs)
        if attrs:
            n = 0
            for key, raw in attrs.items():
                if n >= MAX_COUNT:
                    break
                value = to_value(raw)
                if value is None:
                    continue
                self._attrs.append((key, value))
                n += 1
        return first, len(self._attrs) - first

    def finish(
        self,
        *,
        scope: Scope,
        name: str,
        kind: int,
        status_code: int,
        status_message: str = "",
        tracestate: str = "",
        ctx: bytes | None = None,
        parent_span_id: bytes | None = None,
        start_unix_nanos: int = 0,
        start_mono_nanos: int = 0,
        end_unix_nanos: int = 0,
    ) -> bytes:
        attrs = self._attrs
        attrs_off = HEADER_LEN
        items_off = attrs_off + len(attrs) * ATTR_LEN
        events_off = items_off + _item_count(attrs) * ITEM_LEN
        links_off = events_off + len(self._events) * EVENT_LEN
        t = _Buffer(links_off + len(self._links) * LINK_LEN)
        fixed = t.fixed

        fixed[0] = VERSION
        fixed[1] = kind
        fixed[2] = status_code
        fixed[3] = ctx[24] if ctx else 0
        _U32.pack_into(fixed, 4, self._span_attr_count)
        _U32.pack_into(fixed, 8, len(attrs))
        _U32.pack_into(fixed, 12, _item_count(attrs))
        _U32.pack_into(fixed, 16, len(self._events))
        _U32.pack_into(fixed, 20, len(self._links))
        t.ref(24, name)
        t.ref(32, status_message)
        t.ref(40, tracestate)
        t.ref(104, scope.name)
        t.ref(112, scope.version)
        if ctx:
            fixed[48:72] = ctx[:24]
        if parent_span_id:
            fixed[72:80] = parent_span_id[:8]
        _U64.pack_into(fixed, 80, start_unix_nanos)
        _U64.pack_into(fixed, 88, start_mono_nanos)
        _U64.pack_into(fixed, 96, end_unix_nanos)

        t.attrs(attrs, attrs_off, items_off)

        for i, e in enumerate(self._events):
            off = events_off + i * EVENT_LEN
            t.ref(off, e.name)
            _U64.pack_into(fixed, off + 8, e.time_unix_nanos)
            _U32.pack_into(fixed, off + 16, e.first)
            _U32.pack_into(fixed, off + 20, e.count)

        for i, link in enumerate(self._links):
            off = links_off + i * LINK_LEN
            fixed[off : off + CTX_LEN] = link.ctx[:CTX_LEN]
            t.ref(off + 28, link.tracestate)
            _U32.pack_into(fixed, off + 36, link.first)
            _U32.pack_into(fixed, off + 40, link.count)

        return t.finish()


def _item_count(attrs: Sequence[tuple[str, Value]]) -> int:
    return sum(len(v.v) for _, v in attrs if v.t >= TYPE_STR_ARRAY)


class _Buffer:
    """The fixed sections of a buffer, then its data table."""

    def __init__(self, fixed_len: int) -> None:
        self.fixed = bytearray(fixed_len)
        self._table: list[bytes] = []
        self._table_len = 0

    def ref(self, off: int, data: str) -> None:
        """Write a string reference and append its data to the table."""
        b = data.encode("utf-8")
        _U32.pack_into(self.fixed, off, self._table_len)
        _U32.pack_into(self.fixed, off + 4, len(b))
        if b:
            self._table.append(b)
            self._table_len += len(b)

    def attrs(
        self, attrs: Sequence[tuple[str, Value]], attrs_off: int, items_off: int
    ) -> None:
        fixed = self.fixed
        item = 0
        for i, (key, value) in enumerate(attrs):
            off = attrs_off + i * ATTR_LEN
            self.ref(off, key)
            fixed[off + 8] = value.t
            v = off + 16
            t = value.t
            if t == TYPE_STR:
                self.ref(v, value.v)
            elif t == TYPE_BOOL:
                fixed[v] = 1 if value.v else 0
            elif t == TYPE_I64:
                _I64.pack_into(fixed, v, value.v)
            elif t == TYPE_F64:
                _F64.pack_into(fixed, v, value.v)
            else:
                _U32.pack_into(fixed, v, item)
                _U32.pack_into(fixed, v + 4, len(value.v))
                for x in value.v:
                    o = items_off + item * ITEM_LEN
                    item += 1
                    if t == TYPE_STR_ARRAY:
                        self.ref(o, x)
                    elif t == TYPE_BOOL_ARRAY:
                        fixed[o] = 1 if x else 0
                    elif t == TYPE_I64_ARRAY:
                        _I64.pack_into(fixed, o, x)
                    else:
                        _F64.pack_into(fixed, o, x)

    def finish(self) -> bytes:
        return bytes(self.fixed) + b"".join(self._table)


def ctx_bytes(sc: SpanContext) -> bytes:
    """The 25-byte buffer of a span context."""
    return (
        sc.trace_id.to_bytes(16, "big")
        + sc.span_id.to_bytes(8, "big")
        + bytes([sc.trace_flags & 0xFF])
    )


def _write_links(w: PackedWriter, links: Sequence[Link] | None) -> None:
    for link in links or ():
        w.link(
            ctx_bytes(link.context),
            link.context.trace_state.to_header(),
            link.attributes,
        )


def encode_start(
    scope: Scope, attrs: Attributes, links: Sequence[Link] | None
) -> bytes:
    """The start buffer: scope, attributes, and links; other fields zero."""
    w = PackedWriter().span_attrs(attrs)
    _write_links(w, links)
    return w.finish(scope=scope, name="", kind=0, status_code=0)


class Event(NamedTuple):
    name: str
    time_unix_nanos: int
    attributes: Attributes = None


def encode_end(
    *,
    scope: Scope,
    name: str,
    kind: int,
    status_code: int,
    status_message: str,
    tracestate: str,
    ctx: bytes,
    parent_span_id: bytes | None,
    start_unix_nanos: int,
    start_mono_nanos: int,
    end_unix_nanos: int,
    attributes: Attributes,
    events: Sequence[Event],
    links: Sequence[Link],
) -> bytes:
    """The end buffer of a finished span."""
    w = PackedWriter().span_attrs(attributes)
    for e in events:
        w.event(e.name, e.time_unix_nanos, e.attributes)
    _write_links(w, links)
    return w.finish(
        scope=scope,
        name=name,
        kind=kind,
        status_code=status_code,
        status_message=status_message,
        tracestate=tracestate,
        ctx=ctx,
        parent_span_id=parent_span_id,
        start_unix_nanos=start_unix_nanos,
        start_mono_nanos=start_mono_nanos,
        end_unix_nanos=end_unix_nanos,
    )
