"""The packed encoder against the fixture shared with the other hosts.

Inputs as documented in ``sdk/ts/infra/internal/otel/encode.test.ts``.
"""

from __future__ import annotations

import struct
from pathlib import Path

from opentelemetry.trace import Link, SpanContext, TraceFlags, TraceState

from encore.tracing._encode import (
    ATTR_LEN,
    HEADER_LEN,
    MAX_COUNT,
    TYPE_BOOL,
    TYPE_BOOL_ARRAY,
    TYPE_F64,
    TYPE_F64_ARRAY,
    TYPE_I64,
    TYPE_I64_ARRAY,
    TYPE_STR,
    TYPE_STR_ARRAY,
    Event,
    Scope,
    Value,
    encode_end,
    encode_start,
    to_value,
)
from fake_tracing import decode_span

GOLDEN = (
    Path(__file__).resolve().parents[4]
    / "crates/encore_telemetry/src/testdata/golden.hex"
)

LINK = Link(
    SpanContext(
        trace_id=0x3132333435363738393A3B3C3D3E3F40,
        span_id=0x4142434445464748,
        is_remote=False,
        trace_flags=TraceFlags(1),
        trace_state=TraceState([("k", "v")]),
    ),
    {"l": 3},
)


def golden() -> bytes:
    return encode_end(
        scope=Scope("svc", "1.2.3"),
        name="svc.Op",
        kind=2,
        status_code=2,
        status_message="boom",
        tracestate="vendor=k:v,other=x",
        ctx=bytes.fromhex(
            "0102030405060708090a0b0c0d0e0f10" + "0a0b0c0d0e0f1011" + "01"
        ),
        parent_span_id=bytes.fromhex("1112131415161718"),
        start_unix_nanos=1_700_000_000_000_000_000,
        start_mono_nanos=42,
        end_unix_nanos=1_700_000_000_000_001_000,
        attributes={
            "s": "héllo",
            "b": True,
            "i": -7,
            "f": 1.5,
            "big": 9007199254740993,
            "sa": ["x", "y"],
            "ba": [True, False],
            "ia": [1, -2, 3],
            "fa": [1.5, 2],
        },
        events=[
            Event(
                "exception", 1_700_000_000_000_000_500, {"exception.message": "boom"}
            ),
            Event("retry", 1_700_000_000_000_000_700),
        ],
        links=[LINK],
    )


def test_matches_the_golden_fixture():
    assert golden().hex() == GOLDEN.read_text().strip()


def test_start_buffer_has_scope_attributes_and_links_and_a_zero_header():
    buf = encode_start(Scope("lib"), {"a": "x"}, [LINK])
    assert buf[0] == 1
    assert struct.unpack_from("<I", buf, 4)[0] == 1
    assert struct.unpack_from("<I", buf, 20)[0] == 1
    assert buf[48:104] == bytes(56)
    decoded = decode_span(buf)
    assert (decoded.scope_name, decoded.scope_version) == ("lib", "")


def test_counts_are_capped():
    attrs = {f"k{i}": i for i in range(MAX_COUNT + 5)}
    assert (
        struct.unpack_from("<I", encode_start(Scope("lib"), attrs, None), 4)[0]
        == MAX_COUNT
    )


def test_attribute_types():
    buf = golden()
    types = [buf[HEADER_LEN + i * ATTR_LEN + 8] for i in range(11)]
    assert types == [
        TYPE_STR,
        TYPE_BOOL,
        TYPE_I64,
        TYPE_F64,
        TYPE_I64,
        TYPE_STR_ARRAY,
        TYPE_BOOL_ARRAY,
        TYPE_I64_ARRAY,
        TYPE_F64_ARRAY,
        TYPE_STR,
        TYPE_I64,
    ]


def test_to_value():
    assert to_value(2) == Value(TYPE_I64, 2)
    assert to_value(2.0) == Value(TYPE_F64, 2.0)
    assert to_value(True) == Value(TYPE_BOOL, True)
    assert to_value(1 << 70) == Value(TYPE_I64, (1 << 63) - 1)
    assert to_value(-(1 << 70)) == Value(TYPE_I64, -(1 << 63))
    assert to_value(("a", 1, None, "b")) == Value(TYPE_STR_ARRAY, ["a", "b"])
    assert to_value([None, True, "x"]) == Value(TYPE_BOOL_ARRAY, [True])
    assert to_value([1, 2.5]) == Value(TYPE_F64_ARRAY, [1.0, 2.5])
    assert to_value([1, True, 2]) == Value(TYPE_I64_ARRAY, [1, 2])
    assert to_value([]) == Value(TYPE_STR_ARRAY, [])
    assert to_value(None) is None
    assert to_value({}) is None
    assert to_value([{}]) is None
    assert to_value(b"x") is None
