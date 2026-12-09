"""The Python driver of the conformance suite for generated gRPC clients.

Calls the reference server at ``$CONFORMANCE_URL``, the base URL service
discovery gives the service ``conformance``, with the client Encore generates
in ``encore_gen``, and prints the transcript of ``$CONFORMANCE_TARGET`` as
the suite's README says: one line per case, and nothing else, on stdout.
"""

from __future__ import annotations

import asyncio
import base64
import json
import math
import os
import struct
import sys
import time
import traceback
from collections.abc import AsyncIterator, Awaitable, Callable
from pathlib import Path
from typing import Any

#: The targets that are reference servers; the others get one case.
SERVERS = [
    f"{stack} {transport}"
    for stack in ("grpc-go", "connect-go", "tonic")
    for transport in ("h2c", "tls")
]

#: How long a call with a deadline may take to return.
PROMPT = 2.0

#: The runtime's config, which service discovery reads, is made with the
#: SDK's test helper.
SDK_TESTS = Path(__file__).resolve().parents[4] / "sdk/py/infra/tests"


def configure() -> None:
    """Make ``$CONFORMANCE_URL`` the base URL of the service ``conformance``."""
    sys.path.insert(0, str(SDK_TESTS))
    from runtime_config import runtime_config

    url = os.environ["CONFORMANCE_URL"]
    os.environ["ENCORE_RUNTIME_CONFIG"] = runtime_config(services={"conformance": url})
    ca = os.environ.get("CONFORMANCE_CA")
    if ca and not os.environ.get("SSL_CERT_FILE"):
        os.environ["SSL_CERT_FILE"] = ca


configure()

from encore import reqctx, tracing  # noqa: E402
from encore.errs import ErrCode  # noqa: E402
from encore.clients import CallError  # noqa: E402
from encore_gen.clients.conformance import grpc  # noqa: E402
from protobuf import (  # noqa: E402
    DescField,
    DescFieldValueEnum,
    DescFieldValueList,
    DescFieldValueMap,
    DescFieldValueMessage,
    DescFieldValueScalar,
    Message,
    Oneof,
    Registry,
    ScalarType,
    message_to_json_value,
)
from protobuf.wkt import (  # noqa: E402
    Any as AnyMessage,
    BoolValue,
    BytesValue,
    DoubleValue,
    Duration,
    FieldMask,
    Int64Value,
    ListValue,
    StringValue,
    Struct,
    Timestamp,
    Value,
)

plan = reqctx.Field[str].named("plan")

conformance = grpc.conformance

#: The types the client knows, which an Any is resolved with.
registry = Registry(grpc.Values.desc().file)


# --- The transcript's JSON --------------------------------------------------


class Raw:
    """A JSON number, as it is written."""

    def __init__(self, text: str) -> None:
        self.text = text


def dumps(value: Any) -> str:
    """``value`` as JSON: keys sorted by code point, no whitespace."""
    if isinstance(value, Raw):
        return value.text
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, float):
        return dumps(number(value))
    if isinstance(value, str):
        return json.dumps(value, ensure_ascii=False)
    if isinstance(value, list):
        return "[" + ",".join(dumps(v) for v in value) + "]"
    if isinstance(value, dict):
        items = sorted(value.items())
        return "{" + ",".join(f"{dumps(k)}:{dumps(v)}" for k, v in items) + "}"
    raise TypeError(f"no JSON for {value!r}")


def number(value: float, *, bits: int = 64) -> Any:
    """A float as protojson writes it, which protobuf-py does otherwise.

    NaN and the infinities as strings, a whole number without its ``.0``,
    and a float32 as the shortest decimal that is the same float32, where
    protobuf-py writes a double's digits.
    """
    if math.isnan(value):
        return "NaN"
    if math.isinf(value):
        return "Infinity" if value > 0 else "-Infinity"
    if value == int(value) and abs(value) < 1e21:
        return Raw(str(int(value)))
    if bits == 32:
        for digits in range(1, 10):
            text = f"{value:.{digits}g}"
            if struct.unpack("f", struct.pack("f", float(text)))[0] == value:
                return Raw(text)
    return Raw(repr(value))


def doubles(value: Any) -> Any:
    """The JSON value of a Struct, Value or ListValue, whose numbers are doubles."""
    if isinstance(value, float):
        return number(value)
    if isinstance(value, list):
        return [doubles(v) for v in value]
    if isinstance(value, dict):
        return {k: doubles(v) for k, v in value.items()}
    return value


_INT64 = {
    ScalarType.INT64,
    ScalarType.UINT64,
    ScalarType.SINT64,
    ScalarType.FIXED64,
    ScalarType.SFIXED64,
}


def scalar(kind: Any, value: Any) -> Any:
    """The protojson of a value of ``kind``: a ScalarType, an enum or a message."""
    if isinstance(kind, ScalarType):
        if kind in _INT64:
            return str(value)
        if kind == ScalarType.DOUBLE:
            return number(value)
        if kind == ScalarType.FLOAT:
            return number(value, bits=32)
        if kind == ScalarType.BYTES:
            return base64.b64encode(value).decode("ascii")
        return value
    if isinstance(value, Message):
        return message_json(value)
    # An enum's value: its name, or its number, which the enum lacks.
    named = {v.number: v.name for v in kind.values}
    return named.get(int(value), int(value))


def field_kind(value: Any) -> Any:
    """What a singular or list field holds: a ScalarType, a DescEnum, a DescMessage."""
    match value:
        case DescFieldValueScalar(scalar=kind) | DescFieldValueList(element=kind):
            return kind
        case DescFieldValueEnum(enum=kind) | DescFieldValueMessage(message=kind):
            return kind
    raise TypeError(f"no kind for {value!r}")


#: The well-known types whose JSON is a string or a JSON value of its own.
STRINGS = {f"google.protobuf.{n}" for n in ("Timestamp", "Duration", "FieldMask")}
JSON = {f"google.protobuf.{n}" for n in ("Struct", "Value", "ListValue")}
WRAPPERS = {
    f"google.protobuf.{t}Value"
    for t in ("Bool", "Bytes", "Double", "Float", "String")
    + ("Int32", "Int64", "UInt32", "UInt64")
}
#: The well-known types whose JSON is not an object of their fields.
SPECIAL = STRINGS | JSON | WRAPPERS | {"google.protobuf.Any"}


def message_json(msg: Message) -> Any:
    """The protojson of protobuf-py message ``msg``."""
    desc = msg.desc()
    name = desc.type_name
    if name in STRINGS:
        return message_to_json_value(msg)
    if name in JSON:
        return doubles(message_to_json_value(msg))
    if name in WRAPPERS:
        field = desc.fields[0]
        return scalar(field_kind(field.value), msg[field])
    if name == "google.protobuf.Any":
        return any_json(msg)
    out = {}
    for field in desc.fields:
        if field not in msg:
            continue
        out[field.json_name] = field_json(field, msg[field])
    return out


def field_json(field: DescField, value: Any) -> Any:
    match field.value:
        case DescFieldValueMap(key=key, value=kind):
            return {map_key(key, k): scalar(kind, v) for k, v in value.items()}
        case DescFieldValueList():
            return [scalar(field_kind(field.value), v) for v in value]
    return scalar(field_kind(field.value), value)


def map_key(kind: ScalarType, key: Any) -> str:
    if kind == ScalarType.BOOL:
        return "true" if key else "false"
    return str(key)


def any_json(msg: Any) -> Any:
    """An ``Any``'s protojson, or its bytes for a type the client cannot resolve."""
    type_url = msg.type_url
    desc = registry.message(type_url.rpartition("/")[2])
    if desc is None:
        return {"@type": type_url, "value": base64.b64encode(msg.value).decode("ascii")}
    body = message_json(msg.unpack(desc))
    if desc.type_name in SPECIAL:
        return {"@type": type_url, "value": body}
    return {"@type": type_url, **body}


def unknown_fields(msg: Message) -> list[int]:
    """The numbers of the fields ``msg`` holds that its schema lacks, from its encoding."""
    known = {f.number for f in msg.desc().fields}
    data = msg.to_binary()
    found = set()
    pos = 0

    def varint() -> int:
        nonlocal pos
        value = shift = 0
        while True:
            byte = data[pos]
            pos += 1
            value |= (byte & 0x7F) << shift
            shift += 7
            if not byte & 0x80:
                return value

    while pos < len(data):
        key = varint()
        number, wire = key >> 3, key & 7
        if wire == 0:
            varint()
        elif wire == 1:
            pos += 8
        elif wire == 2:
            length = varint()
            pos += length
        elif wire == 5:
            pos += 4
        else:
            raise ValueError(f"wire type {wire}")
        if number not in known:
            found.add(number)
    return sorted(found)


def answer(msg: Message) -> str:
    """A message as the transcript writes it."""
    text = dumps(message_json(msg))
    unknown = unknown_fields(msg)
    if unknown:
        text += f" unknown=[{','.join(map(str, unknown))}]"
    return text


def error(e: CallError) -> str:
    """A failed call's result."""
    name = "cancelled" if e.code is ErrCode.CANCELED else e.code.value
    return f"error {name}"


# --- The cases ----------------------------------------------------------------


async def echo(values: grpc.Values) -> str:
    return answer(await conformance.echo(values))


async def echo_presence() -> str:
    got = await conformance.echo(grpc.Values(defaults=grpc.Defaults(z=0)))
    assert got.defaults is not None
    return f"{answer(got)} n={got.defaults.n} s={got.defaults.s}"


async def newer_roundtrip() -> str:
    newer = await conformance.newer(grpc.Empty())
    return answer(await conformance.echo(newer))


async def inspect() -> str:
    with tracing.span("inspect"), plan.set("pro"):
        seen = await conformance.inspect(grpc.Empty(), headers={"x-conformance": "yes"})
    traced = "true" if seen.traceparent else "false"
    return f"traceparent={traced} plan={seen.plan} header={seen.header}"


async def fail() -> str:
    try:
        await conformance.fail(grpc.FailRequest(code=5, message="nope", reason="why"))
    except CallError as e:
        details = []
        for detail in e.details:
            if isinstance(detail, AnyMessage):
                value = base64.b64encode(detail.value).decode("ascii")
                details.append(f"{detail.type_url}{dumps({'value': value})}")
            else:
                type_url = f"type.googleapis.com/{detail.desc().type_name}"
                details.append(f"{type_url}{dumps(message_json(detail))}")
        return f"{error(e)} {dumps(e.message)} details=[{','.join(details)}]"
    return "no error"


async def stall() -> str:
    await conformance.stall(grpc.StallRequest(stall_ms=3000), timeout=0.3)
    return "no error"


async def items(stream: AsyncIterator[grpc.Item]) -> str:
    got = []
    try:
        async for item in stream:
            got.append(str(item.n))
    except CallError as e:
        got.append(error(e))
    else:
        got.append("end")
    return " ".join(got)


async def numbers(*ns: int) -> AsyncIterator[grpc.Item]:
    for n in ns:
        yield grpc.Item(n=n)


async def sum_() -> str:
    return str((await conformance.sum(numbers(1, 2, 3, 4))).n)


async def chat() -> str:
    answered: asyncio.Queue[None] = asyncio.Queue()

    async def requests() -> AsyncIterator[grpc.Item]:
        for n in (1, 2, 3):
            yield grpc.Item(n=n)
            await answered.get()

    got = []
    try:
        async for item in conformance.chat(requests()):
            got.append(str(item.n))
            answered.put_nowait(None)
    except CallError as e:
        got.append(error(e))
    else:
        got.append("end")
    return " ".join(got)


async def large() -> str:
    return str(len((await conformance.echo(grpc.Values(s="x" * 262144))).s))


def server_cases() -> list[tuple[str, Callable[[], Awaitable[str]], bool]]:
    """Each case: its name, what it does, and whether it has a deadline."""
    Values = grpc.Values
    return [
        (
            "echo.scalars",
            lambda: echo(
                Values(
                    d=1.5,
                    f=-2.25,
                    i64=9007199254740993,
                    u64=18446744073709551615,
                    s64=-9007199254740993,
                    x64=18446744073709551614,
                    i32=-7,
                    b=True,
                    s="héllo ✓",
                    raw=b"\x00\xff\x10",
                    color=grpc.Color.GREEN,
                    opt=0,
                )
            ),
            False,
        ),
        (
            "echo.specials",
            lambda: echo(
                Values(
                    d=math.nan,
                    f=math.inf,
                    ds=[-math.inf, math.nan, 0.5],
                    by_flag={True: "t", False: "f"},
                    by_id={-1: "m", 9007199254740993: "big"},
                )
            ),
            False,
        ),
        (
            "echo.collections",
            lambda: echo(
                Values(
                    i64s=[1, -1, 9007199254740993],
                    colors=[grpc.Color.RED, grpc.Color.GREEN],
                    items=[grpc.Item(n=1), grpc.Item()],
                    by_name={"a": 1, "b": -2},
                    item_by_name={"x": grpc.Item(n=3)},
                )
            ),
            False,
        ),
        (
            "echo.oneof_empty",
            lambda: echo(Values(choice=Oneof("choice_raw", b""))),
            False,
        ),
        (
            "echo.wellknown",
            lambda: echo(
                Values(
                    at=Timestamp.from_json('"2026-01-02T03:04:05.5Z"'),
                    took=Duration(seconds=1, nanos=500_000_000),
                    doc=Struct.from_python(
                        {"a": [1, "x", None, True], "b": {"c": "d"}}
                    ),
                    any_value=Value.from_python("v"),
                    list=ListValue.from_python([1, "two"]),
                    packed=AnyMessage.pack(grpc.Packed(note="p")),
                    mask=FieldMask(paths=["a.b", "c"]),
                    maybe_text=StringValue(value=""),
                    maybe_i64=Int64Value(value=9007199254740993),
                    maybe_flag=BoolValue(value=False),
                    maybe_raw=BytesValue(value=b"hi"),
                    maybe_d=DoubleValue(value=0.5),
                )
            ),
            False,
        ),
        (
            "echo.names",
            lambda: echo(
                Values(
                    names=grpc.Names(
                        field="field",
                        classmethod="classmethod",
                        to_string="to_string",
                        constructor="constructor",
                        value_of="value_of",
                        type="type",
                        self_="self",
                        from_="from",
                        async_="async",
                        func="func",
                        default="default",
                        none="none",
                        string="string",
                        reset="reset",
                    )
                )
            ),
            False,
        ),
        ("echo.presence", echo_presence, False),
        ("newer", lambda: newer_answer(), False),
        ("newer.roundtrip", newer_roundtrip, False),
        ("inspect", inspect, False),
        ("fail", fail, False),
        ("stall", stall, True),
        ("count", lambda: items(conformance.count(grpc.CountRequest(n=3))), False),
        (
            "count.fail",
            lambda: items(
                conformance.count(grpc.CountRequest(n=2, fail_code=7), timeout=10)
            ),
            True,
        ),
        (
            "count.stall",
            lambda: items(
                conformance.count(grpc.CountRequest(n=3, stall_ms=3000), timeout=0.5)
            ),
            True,
        ),
        ("sum", sum_, False),
        ("chat", chat, False),
        ("large", large, False),
    ]


async def newer_answer() -> str:
    return answer(await conformance.newer(grpc.Empty()))


async def unreachable() -> str:
    await conformance.echo(grpc.Values(), timeout=0.3)
    return "no error"


async def run(name: str, case: Callable[[], Awaitable[str]], deadline: bool) -> str:
    start = time.monotonic()
    try:
        result = await case()
    except CallError as e:
        result = error(e)
    except Exception as e:
        traceback.print_exc()
        result = f"exception {type(e).__name__}: {e}"
    elapsed = time.monotonic() - start
    if deadline and elapsed > PROMPT:
        result = f"too slow ({round(elapsed * 1000)}ms)"
    return f"{name}: {result}"


async def main() -> None:
    target = os.environ["CONFORMANCE_TARGET"]
    if target in SERVERS:
        cases = server_cases()
    else:
        cases = [("echo", unreachable, True)]
    for name, case, deadline in cases:
        print(await run(name, case, deadline), flush=True)


if __name__ == "__main__":
    asyncio.run(main())
