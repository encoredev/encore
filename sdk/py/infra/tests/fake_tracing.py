"""A fake runtime pipeline and a decoder for the packed spans it receives."""

from __future__ import annotations

import struct
from dataclasses import dataclass, field
from typing import Any, Optional

from encore.tracing._encode import (
    ATTR_LEN,
    EVENT_LEN,
    HEADER_LEN,
    ITEM_LEN,
    LINK_LEN,
    TYPE_BOOL,
    TYPE_F64,
    TYPE_I64,
    TYPE_STR,
    TYPE_STR_ARRAY,
)


@dataclass
class StartCall:
    name: str
    kind: int
    parent: Optional[bytes]
    tracestate: Optional[str]
    start_unix_nanos: Optional[int]
    packed: bytes


@dataclass
class DecodedSpan:
    scope_name: str
    scope_version: str
    name: str
    kind: int
    status_code: int
    status_message: str
    trace_id: str
    span_id: str
    #: Empty for a root.
    parent_span_id: str
    #: Scalar span attributes.
    attributes: dict[str, Any]
    events: list[str]
    end_unix_nanos: int


def _table_off(buf: bytes) -> int:
    u32 = lambda off: struct.unpack_from("<I", buf, off)[0]  # noqa: E731
    return (
        HEADER_LEN
        + u32(8) * ATTR_LEN
        + u32(12) * ITEM_LEN
        + u32(16) * EVENT_LEN
        + u32(20) * LINK_LEN
    )


def _str(buf: bytes, off: int) -> str:
    start, n = struct.unpack_from("<II", buf, off)
    start += _table_off(buf)
    return buf[start : start + n].decode()


def _attrs(buf: bytes, attrs_off: int, count: int, items_off: int) -> dict[str, Any]:
    """Scalar and string array attributes."""
    attrs: dict[str, Any] = {}
    for i in range(count):
        off = attrs_off + i * ATTR_LEN
        v = off + 16
        t = buf[off + 8]
        key = _str(buf, off)
        if t == TYPE_STR:
            attrs[key] = _str(buf, v)
        elif t == TYPE_BOOL:
            attrs[key] = buf[v] == 1
        elif t == TYPE_I64:
            attrs[key] = struct.unpack_from("<q", buf, v)[0]
        elif t == TYPE_F64:
            attrs[key] = struct.unpack_from("<d", buf, v)[0]
        elif t == TYPE_STR_ARRAY:
            first, n = struct.unpack_from("<II", buf, v)
            attrs[key] = [
                _str(buf, items_off + (first + j) * ITEM_LEN) for j in range(n)
            ]
    return attrs


def decode_span(buf: bytes) -> DecodedSpan:
    n_attrs, n_items, n_events = struct.unpack_from("<III", buf, 8)
    attrs = _attrs(
        buf,
        HEADER_LEN,
        struct.unpack_from("<I", buf, 4)[0],
        HEADER_LEN + n_attrs * ATTR_LEN,
    )
    events_off = HEADER_LEN + n_attrs * ATTR_LEN + n_items * ITEM_LEN
    events = [_str(buf, events_off + i * EVENT_LEN) for i in range(n_events)]
    parent = buf[72:80]
    return DecodedSpan(
        scope_name=_str(buf, 104),
        scope_version=_str(buf, 112),
        name=_str(buf, 24),
        kind=buf[1],
        status_code=buf[2],
        status_message=_str(buf, 32),
        trace_id=buf[48:64].hex(),
        span_id=buf[64:72].hex(),
        parent_span_id="" if parent == bytes(8) else parent.hex(),
        attributes=attrs,
        events=events,
        end_unix_nanos=struct.unpack_from("<Q", buf, 96)[0],
    )


@dataclass
class FakeBackend:
    """A tracing backend with deterministic span and trace identifiers.

    Span n has identifier 00..0n; a root trace repeats n. A child keeps its
    parent's flags, while a root gets root_flags.
    """

    n: int = 0
    root_flags: int = 1
    starts: list[StartCall] = field(default_factory=list)
    ends: list[bytes] = field(default_factory=list)

    def start_span(
        self,
        name: str,
        kind: int,
        parent: Optional[bytes],
        tracestate: Optional[str],
        start_unix_nanos: Optional[int],
        packed: bytes,
    ) -> tuple[bytes, str, int, int]:
        self.starts.append(
            StartCall(name, kind, parent, tracestate, start_unix_nanos, packed)
        )
        self.n += 1
        trace_id = parent[:16] if parent else bytes([self.n]) * 16
        flags = parent[24] if parent else self.root_flags
        ctx = trace_id + bytes(7) + bytes([self.n, flags])
        return ctx, tracestate or "", start_unix_nanos or 1000, 7

    def end_span(self, packed: bytes) -> None:
        self.ends.append(packed)

    def spans(self) -> list[DecodedSpan]:
        return [decode_span(b) for b in self.ends]

    def only_span(self) -> DecodedSpan:
        spans = self.spans()
        assert len(spans) == 1, f"expected 1 span, got {len(spans)}"
        return spans[0]
