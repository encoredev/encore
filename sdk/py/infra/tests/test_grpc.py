"""How the generated gRPC clients call services: encore.internal.grpc.

Against connectrpc's ASGI app, served over h2c by hypercorn and by the server
``encore.run`` serves with, and raw listeners that send controlled wire replies.
Messages use protobuf-py, as generated modules do.

Cancellation and request-iterator errors pin connectrpc 0.13's behavior.
"""

from __future__ import annotations

import asyncio
import contextlib
import socket
import struct
import subprocess
import sys
import threading
from collections.abc import AsyncIterator, Iterator
from pathlib import Path
from typing import Any

from types import SimpleNamespace

import pytest
from opentelemetry import trace

if sys.version_info < (3, 11):
    pytest.skip("the gRPC clients need Python 3.11", allow_module_level=True)
pytest.importorskip("connectrpc")
pytest.importorskip("hypercorn")

from connectrpc.code import Code  # noqa: E402
from connectrpc.errors import ConnectError  # noqa: E402
from connectrpc.method import IdempotencyLevel, MethodInfo, StreamType  # noqa: E402
from connectrpc.server import ConnectASGIApplication, Endpoint  # noqa: E402
from protobuf.wkt import Any as AnyMessage  # noqa: E402
from protobuf.wkt import FileDescriptorProto, FileDescriptorSet  # noqa: E402
from protobuf.wkt.google.protobuf.descriptor_pb import (  # noqa: E402
    DescriptorProto,
    FieldDescriptorProto,
)

from encore import env
from encore.errs import ErrCode  # noqa: E402
from encore.internal import grpc  # noqa: E402
from encore.clients import CallError, ResponseInfo, _propagate  # noqa: E402

F = FieldDescriptorProto


def _field(name: str, number: int, type: F.Type) -> F:
    return F(
        name=name, number=number, type=type, label=F.Label.OPTIONAL, json_name=name
    )


REGISTRY = FileDescriptorSet(
    file=[
        FileDescriptorProto(
            name="t/v1/t.proto",
            package="t.v1",
            syntax="proto3",
            message_type=[
                DescriptorProto(
                    name="Item",
                    field=[
                        _field("n", 1, F.Type.INT64),
                        _field("pause_ms", 2, F.Type.INT64),
                    ],
                ),
                DescriptorProto(name="Note", field=[_field("text", 1, F.Type.STRING)]),
            ],
        )
    ]
).to_registry()


def _type(name: str) -> Any:
    desc = REGISTRY.message(name)
    assert desc is not None
    return desc.type


Item = _type("t.v1.Item")
Note = _type("t.v1.Note")


def method(name: str, stream_type: StreamType) -> MethodInfo:
    return MethodInfo(
        name=name,
        service_name="t.v1.S",
        input=Item,
        output=Item,
        idempotency_level=IdempotencyLevel.UNKNOWN,
        stream_type=stream_type,
    )


GET = method("Get", StreamType.UNARY)
COUNT = method("Count", StreamType.SERVER_STREAM)
SUM = method("Sum", StreamType.CLIENT_STREAM)
CHAT = method("Chat", StreamType.BIDI_STREAM)


class Service:
    seen: list[tuple[str | None, str | None]]

    def __init__(self) -> None:
        self.seen = []

    def _record(self, ctx: Any) -> None:
        self.seen.append(
            tuple(ctx.request_headers.get(k) for k in ("traceparent", "tracestate"))
        )

    async def get(self, request: Any, ctx: Any) -> Any:
        self._record(ctx)
        if request.n < 0:
            ctx.response_headers["x-err-hdr"] = "eh1"
            ctx.response_trailers["x-err-trl"] = "et1"
            elsewhere = AnyMessage(type_url="type.googleapis.com/x.Y", value=b"\n\x01x")
            raise ConnectError(
                Code.FAILED_PRECONDITION,
                "not now",
                details=[Note(text="why"), elsewhere],
            )
        ctx.response_headers["x-unary-hdr"] = "uh1"
        ctx.response_trailers["x-unary-trl"] = "ut1"
        await asyncio.sleep(request.pause_ms / 1000)
        return Item(n=request.n)

    async def count(self, request: Any, ctx: Any) -> Any:
        self._record(ctx)
        ctx.response_headers["x-stream-hdr"] = "sh1"
        ctx.response_trailers["x-stream-trl"] = "st1"
        for n in range(1, request.n + 1):
            if n > 1:
                await asyncio.sleep(request.pause_ms / 1000)
            yield Item(n=n)

    async def sum(self, requests: Any, ctx: Any) -> Any:
        ctx.response_headers["x-cs-hdr"] = "ch1"
        ctx.response_trailers["x-cs-trl"] = "ct1"
        total = 0
        async for request in requests:
            total += request.n
        return Item(n=total)

    async def chat(self, requests: Any, ctx: Any) -> Any:
        ctx.response_headers["x-bidi-hdr"] = "bh1"
        ctx.response_trailers["x-bidi-trl"] = "bt1"
        async for request in requests:
            yield Item(n=request.n * 2)


class App(ConnectASGIApplication):
    @property
    def path(self) -> str:
        return "/t.v1.S"


def serve_with_hypercorn(app: Any) -> tuple[str, Any]:
    """Serve ``app`` over h2c on a thread; returns its URL and how to stop it."""
    from hypercorn.asyncio import serve
    from hypercorn.config import Config

    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    sock.listen()
    port = sock.getsockname()[1]
    config = Config()
    config.bind = [f"fd://{sock.detach()}"]
    config.accesslog = None
    config.loglevel = "WARNING"
    started = threading.Event()
    held: list[tuple[asyncio.AbstractEventLoop, asyncio.Event]] = []

    def run() -> None:
        async def main() -> None:
            stop = asyncio.Event()
            held.append((asyncio.get_running_loop(), stop))
            started.set()
            await serve(app, config, shutdown_trigger=stop.wait)

        asyncio.run(main())

    threading.Thread(target=run, daemon=True).start()
    started.wait(10)

    def stop() -> None:
        loop, event = held[0]
        loop.call_soon_threadsafe(event.set)

    return f"http://127.0.0.1:{port}", stop


def serve_with_encore(app: Any) -> tuple[str, Any]:
    """Serve ``app`` with ``encore.run``'s server, on a thread.

    Returns its URL and how to stop it.
    """
    from encore.server._serve import Server, _new_loop

    started = threading.Event()
    held: list[tuple[asyncio.AbstractEventLoop, asyncio.Event, str]] = []

    def run() -> None:
        async def main() -> None:
            server = Server(
                app,
                host="127.0.0.1",
                port=0,
                threads=1,
                tracing=False,
                server_spans=False,
                max_concurrency=None,
                read_timeout=30,
            )
            assert await server.start()
            server.listen()
            host, port = server.address
            stop = asyncio.Event()
            held.append((asyncio.get_running_loop(), stop, f"http://{host}:{port}"))
            started.set()
            await stop.wait()
            server.shutdown()
            await server.stop()

        # The loop encore.run serves on: on Windows, not asyncio's default,
        # which cannot watch the server's socket.
        loop = _new_loop()
        try:
            loop.run_until_complete(main())
        finally:
            loop.close()

    threading.Thread(target=run, daemon=True).start()
    assert started.wait(10), "encore.run's server did not start"
    loop, event, base = held[0]
    return base, lambda: loop.call_soon_threadsafe(event.set)


@pytest.fixture(scope="module", params=["hypercorn", "encore.run"])
def service_server(request: pytest.FixtureRequest) -> Iterator[tuple[str, Service]]:
    serve = serve_with_hypercorn if request.param == "hypercorn" else serve_with_encore
    service = Service()
    app = App(
        service=service,
        endpoints=lambda svc: {
            "/t.v1.S/Get": Endpoint.unary(GET, svc.get),
            "/t.v1.S/Count": Endpoint.server_stream(COUNT, svc.count),
            "/t.v1.S/Sum": Endpoint.client_stream(SUM, svc.sum),
            "/t.v1.S/Chat": Endpoint.bidi_stream(CHAT, svc.chat),
        },
    )
    base, stop = serve(app)
    yield base, service
    stop()


@pytest.fixture
def url(service_server: tuple[str, Service]) -> str:
    return service_server[0]


def call(base: str, timeout: float | None = None) -> grpc.Call:
    connect = grpc.connect_client(base)
    return grpc.Call(lambda: connect, timeout, {}, REGISTRY)


async def numbers(*ns: int, after: float = 0) -> AsyncIterator[Any]:
    await asyncio.sleep(after)
    for n in ns:
        yield Item(n=n)


def test_calls_of_every_kind(url: str) -> None:
    async def calls() -> None:
        got = await call(url).unary(GET, Item(n=7))
        assert got.n == 7
        stream = call(url).server_stream(COUNT, Item(n=3))
        assert [i.n async for i in stream] == [1, 2, 3]
        got = await call(url).client_stream(SUM, numbers(1, 2, 3))
        assert got.n == 6
        stream = call(url).bidi_stream(CHAT, numbers(1, 2))
        assert [i.n async for i in stream] == [2, 4]

    asyncio.run(calls())


def test_a_status_is_a_call_error_with_its_details(url: str) -> None:
    async def calls() -> None:
        with pytest.raises(CallError) as raised:
            await call(url).unary(GET, Item(n=-1))
        error = raised.value
        assert (error.code, error.message, error.status) == (
            ErrCode.FAILED_PRECONDITION,
            "not now",
            400,
        )
        # Decoded with the module's types; of a type they lack, the Any.
        note, elsewhere = error.details
        assert note == Note(text="why")
        assert isinstance(elsewhere, AnyMessage)
        assert (elsewhere.type_url, elsewhere.value) == (
            "type.googleapis.com/x.Y",
            b"\n\x01x",
        )

    asyncio.run(calls())


def test_a_cancelled_tasks_call_fails_with_canceled(url: str) -> None:
    """A cancelled task's call fails with CANCELED, as connectrpc 0.13 has it.

    It is a CallError, which a timeout around the call does not take for its
    own.
    """
    slow = Item(n=1, pause_ms=2000)

    async def calls() -> None:
        for make in [
            lambda: call(url).unary(GET, slow),
            lambda: call(url).client_stream(SUM, numbers(1, after=2)),
        ]:
            calling = asyncio.create_task(make())
            await asyncio.sleep(0.1)
            calling.cancel()
            with pytest.raises(CallError) as raised:
                await calling
            assert (raised.value.code, raised.value.status) == (ErrCode.CANCELED, 0)
            assert isinstance(raised.value.__cause__, asyncio.CancelledError)

            with pytest.raises(CallError) as raised:
                async with asyncio.timeout(0.2):
                    await make()
            assert raised.value.code is ErrCode.CANCELED

    asyncio.run(calls())


def test_a_deadline_is_connectrpcs(url: str) -> None:
    async def read(stream: AsyncIterator[Any], work: float = 0) -> list[Any]:
        got: list[Any] = []
        try:
            async for item in stream:
                got.append(item.n)
                await asyncio.sleep(work)
        except CallError as error:
            got.append((error.code, error.status))
        return got

    deadline = (ErrCode.DEADLINE_EXCEEDED, 0)

    async def calls() -> None:
        task = asyncio.current_task()
        assert task is not None
        loop = asyncio.get_running_loop()
        start = loop.time()
        with pytest.raises(CallError) as raised:
            await call(url, 0.3).unary(GET, Item(n=1, pause_ms=2000))
        assert (raised.value.code, raised.value.status) == deadline
        # The service stalls between messages.
        stalled = call(url, 0.3).server_stream(COUNT, Item(n=3, pause_ms=2000))
        assert await read(stalled) == [1, deadline]
        # A bidi stream waiting for its first answer.
        waiting = call(url, 0.3).bidi_stream(CHAT, numbers(1, after=2))
        assert await read(waiting) == [deadline]
        assert loop.time() - start < 3
        assert task.cancelling() == 0

    asyncio.run(calls())


def test_a_raising_request_iterator_fails_with_unavailable(url: str) -> None:
    """A client stream whose requests raise fails as connectrpc 0.13 has it.

    With UNAVAILABLE, the exception the requests raised its cause.
    """

    class Boom(Exception):
        pass

    async def failing() -> AsyncIterator[Any]:
        yield Item(n=1)
        raise Boom("the caller's")

    async def drain(stream: AsyncIterator[Any]) -> None:
        async for _ in stream:
            pass

    async def calls() -> None:
        for make in [
            lambda: call(url).client_stream(SUM, failing()),
            lambda: drain(call(url).bidi_stream(CHAT, failing())),
        ]:
            with pytest.raises(CallError) as raised:
                await make()
            assert (raised.value.code, raised.value.status) == (ErrCode.UNAVAILABLE, 0)
            assert isinstance(raised.value.__cause__, Boom)

    asyncio.run(calls())


# Makes a call and exits at once. pyqwest's thread hands the loop each
# answer with call_soon_threadsafe, and here stays in Python, without the
# GIL, after its wakeup of the loop, as it can when the scheduler takes it
# off the CPU there: the program is done before the thread is, and the
# interpreter is still finalizing, collecting a SlowToGo, when the thread
# takes the GIL back.
EXITS_AFTER_A_CALL = """
import asyncio, sys, threading, time

sys.path.insert(0, {tests!r})
from test_grpc import GET, Item, call

main = threading.get_ident()
loop = asyncio.new_event_loop()
wake = loop._write_to_self


def wake_and_linger():
    wake()
    if threading.get_ident() != main:
        time.sleep(0.2)


loop._write_to_self = wake_and_linger


async def calls():
    assert (await call({url!r}).unary(GET, Item(n=1))).n == 1


loop.run_until_complete(calls())
loop.close()


class SlowToGo:
    def __del__(self, sleep=time.sleep):
        sleep(1)


going = SlowToGo()
going.cycle = going
del going
"""


def test_a_process_exits_cleanly_after_a_call(url: str) -> None:
    """A thread of pyqwest's still in Python as the interpreter finalizes aborted it.

    On Linux, before Python 3.14, which ends such a thread by unwinding its
    Rust frames.
    """
    script = EXITS_AFTER_A_CALL.format(tests=str(Path(__file__).parent), url=url)
    result = subprocess.run(
        [sys.executable, "-c", script], capture_output=True, text=True, timeout=60
    )
    assert (result.returncode, result.stderr) == (0, "")


@contextlib.contextmanager
def listen(serve: Any) -> Iterator[str]:
    """A listener serving each connection with ``serve``, on a thread."""
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    sock.listen()
    conns: list[socket.socket] = []

    def accept() -> None:
        while True:
            try:
                conn, _ = sock.accept()
            except OSError:
                return
            conns.append(conn)
            threading.Thread(target=serve, args=(conn,), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()
    yield f"http://127.0.0.1:{sock.getsockname()[1]}"
    sock.close()
    for conn in conns:
        conn.close()


def _reset(conn: socket.socket) -> None:
    conn.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    conn.close()


def _http502(conn: socket.socket) -> None:
    conn.recv(65536)
    conn.sendall(
        b"HTTP/1.1 502 Bad Gateway\r\ncontent-type: text/plain\r\n"
        b"content-length: 11\r\n\r\nBad Gateway"
    )


def _silent(conn: socket.socket) -> None:
    while conn.recv(65536):
        pass


@pytest.mark.parametrize(
    ("serve", "code"),
    [
        (_reset, ErrCode.UNAVAILABLE),
        (_http502, ErrCode.UNAVAILABLE),
        (_silent, ErrCode.DEADLINE_EXCEEDED),
    ],
)
def test_no_answer(serve: Any, code: ErrCode) -> None:
    with listen(serve) as base:

        async def calls() -> None:
            loop = asyncio.get_running_loop()
            start = loop.time()
            with pytest.raises(CallError) as raised:
                await call(base, 0.3).unary(GET, Item(n=1))
            assert (raised.value.code, raised.value.status) == (code, 0)
            assert loop.time() - start < 1.5

        asyncio.run(calls())


def h2_reply(initial: list[tuple[str, str]], body: bytes = b"") -> Any:
    """Send gRPC metadata in a HEADERS frame, followed by optional DATA."""
    from h2.config import H2Configuration
    from h2.connection import H2Connection
    from h2.events import StreamEnded

    def reply(conn: socket.socket) -> None:
        h2 = H2Connection(H2Configuration(client_side=False))
        h2.initiate_connection()
        conn.sendall(h2.data_to_send())
        while data := conn.recv(65536):
            for event in h2.receive_data(data):
                if isinstance(event, StreamEnded):
                    h2.send_headers(event.stream_id, initial, end_stream=not body)
                    if body:
                        h2.send_data(event.stream_id, body, end_stream=True)
                    conn.sendall(h2.data_to_send())
                    return
            conn.sendall(h2.data_to_send())

    return reply


@pytest.mark.parametrize("client_streaming", [False, True])
async def test_grpc_extra_response_ends_span_before_call_error_is_handled(
    client_streaming, backend, monkeypatch
) -> None:
    # Two gRPC envelopes, each containing an empty protobuf message.
    reply = h2_reply(
        [(":status", "200"), ("content-type", "application/grpc")], bytes(10)
    )
    monkeypatch.setattr(_propagate, "_origins", set())
    parent = trace.SpanContext(51, 91, True, trace.TraceFlags(1))
    with listen(reply) as base, trace.use_span(trace.NonRecordingSpan(parent)):
        _propagate.register(base)
        client = call(base, 1)
        with pytest.raises(
            CallError, match="unary response has multiple messages"
        ) as raised:
            if client_streaming:
                await client.client_stream(SUM, numbers(1))
            else:
                await client.unary(GET, Item(n=1))
        assert raised.value.code is ErrCode.UNIMPLEMENTED
        span = backend.only_span()
        assert span.status_code == trace.StatusCode.ERROR.value
        assert "encore.grpc.status_code" not in span.attributes


@pytest.mark.parametrize("client_streaming", [False, True])
async def test_grpc_zero_response_marks_span_error_with_wire_ok(
    client_streaming, backend, monkeypatch
) -> None:
    reply = h2_reply(
        [(":status", "200"), ("content-type", "application/grpc"), ("grpc-status", "0")]
    )
    monkeypatch.setattr(_propagate, "_origins", set())
    parent = trace.SpanContext(51, 91, True, trace.TraceFlags(1))
    with listen(reply) as base, trace.use_span(trace.NonRecordingSpan(parent)):
        _propagate.register(base)
        client = call(base, 1)
        with pytest.raises(
            CallError, match="unary response has zero messages"
        ) as raised:
            if client_streaming:
                await client.client_stream(SUM, numbers(1))
            else:
                await client.unary(GET, Item(n=1))
        assert raised.value.code is ErrCode.UNIMPLEMENTED
        span = backend.only_span()
        assert span.attributes["encore.grpc.status_code"] == 0
        assert span.status_code == trace.StatusCode.ERROR.value


@pytest.mark.parametrize("body", [b"", bytes(5), bytes(1)])
async def test_grpc_initial_status_requires_a_trailers_only_reply(
    body, backend, monkeypatch
) -> None:
    reply = h2_reply(
        [
            (":status", "200"),
            ("content-type", "application/grpc"),
            ("grpc-status", "9"),
        ],
        body,
    )
    monkeypatch.setattr(_propagate, "_origins", set())
    parent = trace.SpanContext(51, 91, True, trace.TraceFlags(1))
    with listen(reply) as base, trace.use_span(trace.NonRecordingSpan(parent)):
        _propagate.register(base)
        with pytest.raises(CallError) as raised:
            await call(base, 1).unary(GET, Item(n=1))

    span = backend.only_span()
    assert span.status_code == trace.StatusCode.ERROR.value
    if body:
        assert "encore.grpc.status_code" not in span.attributes
    else:
        assert raised.value.code is ErrCode.FAILED_PRECONDITION
        assert span.attributes["encore.grpc.status_code"] == 9


async def test_grpc_client_span(service_server, backend, monkeypatch) -> None:
    base, service = service_server
    service.seen.clear()
    monkeypatch.setattr(_propagate, "_origins", set())
    parent = trace.SpanContext(
        51, 91, True, trace.TraceFlags(1), trace.TraceState([("vendor", "state")])
    )
    explicit = "00-" + "1" * 32 + "-" + "2" * 16 + "-01"
    with trace.use_span(trace.NonRecordingSpan(parent)):
        assert (await call(base).unary(GET, Item(n=1))).n == 1
        monkeypatch.setattr(
            env,
            "runtime",
            lambda: SimpleNamespace(service_base_url=lambda _: base),
        )
        env.service("orders")
        connect = grpc.connect_client(base)
        configured = grpc.Call(
            lambda: connect,
            None,
            {"TraceParent": explicit, "TraceState": "vendor=explicit"},
            REGISTRY,
        )
        assert (await configured.unary(GET, Item(n=1))).n == 1
        assert not backend.starts
        with pytest.raises(CallError) as raised:
            await call(base).unary(GET, Item(n=-1))
        assert raised.value.code is ErrCode.FAILED_PRECONDITION
        stream = call(base).server_stream(COUNT, Item(n=2))
        assert (await stream.__anext__()).n == 1
        assert len(backend.starts) == 2 and len(backend.ends) == 1
        assert [i.n async for i in stream] == [2]
        stream = call(base).server_stream(COUNT, Item(n=2, pause_ms=2000))
        assert (await stream.__anext__()).n == 1
        assert len(backend.ends) == 2
        await stream.aclose()
        assert len(backend.ends) == 3
        stream = call(base).server_stream(COUNT, Item(n=2, pause_ms=2000))
        assert (await stream.__anext__()).n == 1
        reading = asyncio.create_task(stream.__anext__())
        await asyncio.sleep(0)
        reading.cancel()
        with pytest.raises(CallError) as canceled:
            await reading
        assert canceled.value.code is ErrCode.CANCELED

    assert service.seen[1] == (explicit, "vendor=explicit")
    failed, completed, closed, canceled_span = backend.spans()
    for span, (traceparent, tracestate) in zip(
        backend.spans(), service.seen[2:], strict=True
    ):
        assert span.scope_name == "encore.sdk"
        assert span.kind == trace.SpanKind.CLIENT.value
        assert span.parent_span_id == f"{parent.span_id:016x}"
        assert traceparent == f"00-{parent.trace_id:032x}-{span.span_id}-01"
        assert tracestate == "vendor=state"
        assert span.status_message == "" and not span.events
    assert failed.name == "t.v1.S/Get"
    assert failed.attributes == {
        "encore.grpc.status_code": 9,
    }
    assert completed.name == "t.v1.S/Count"
    assert completed.attributes == {
        "encore.grpc.status_code": 0,
    }
    assert (
        failed.status_code
        == closed.status_code
        == canceled_span.status_code
        == trace.StatusCode.ERROR.value
    )
    assert completed.status_code == trace.StatusCode.UNSET.value
    assert closed.attributes == canceled_span.attributes == {}


async def test_grpc_routing_override_keeps_rpc_span(
    service_server, backend, monkeypatch
) -> None:
    base, service = service_server
    service.seen.clear()
    monkeypatch.setattr(
        env, "runtime", lambda: SimpleNamespace(service_base_url=lambda _: base)
    )
    connect = grpc.connect_client(env.service("orders").url)
    configured = grpc.Call(
        lambda: connect, None, {"X-Encore-Service": "catalog"}, REGISTRY
    )
    parent = trace.SpanContext(51, 91, True, trace.TraceFlags(1))
    with trace.use_span(trace.NonRecordingSpan(parent)):
        assert (await configured.unary(GET, Item(n=1))).n == 1
    span = backend.only_span()
    assert service.seen[-1][0] == f"00-{parent.trace_id:032x}-{span.span_id}-01"
    assert span.attributes == {"encore.grpc.status_code": 0}


def test_response_info_grpc(url: str) -> None:
    async def run() -> None:
        info = ResponseInfo()
        c = grpc.connect_client(url)

        # Unary success
        out = await grpc.Call(lambda: c, None, {}, REGISTRY, info).unary(GET, Item(n=7))
        assert out.n == 7
        assert info.status == 200
        assert info.headers.get("x-unary-hdr") == "uh1"
        assert info.trailers.get("x-unary-trl") == "ut1"

        # Unary wire error: still populates headers/trailers and resets old ones
        with pytest.raises(CallError) as raised:
            await grpc.Call(lambda: c, None, {}, REGISTRY, info).unary(GET, Item(n=-1))
        assert raised.value.code is ErrCode.FAILED_PRECONDITION
        assert info.status == 200
        assert info.headers.get("x-err-hdr") == "eh1"
        assert info.trailers.get("x-err-trl") == "et1"
        assert info.headers.get("x-unary-hdr") is None

        # Server stream: headers available during iteration, trailers after
        got = []
        async for item in grpc.Call(lambda: c, None, {}, REGISTRY, info).server_stream(
            COUNT, Item(n=2)
        ):
            assert info.status == 200
            assert info.headers.get("x-stream-hdr") == "sh1"
            got.append(item.n)
        assert got == [1, 2]
        assert info.trailers.get("x-stream-trl") == "st1"

        # Client stream
        async def reqs() -> AsyncIterator[Any]:
            yield Item(n=3)
            yield Item(n=4)

        total = await grpc.Call(lambda: c, None, {}, REGISTRY, info).client_stream(
            SUM, reqs()
        )
        assert total.n == 7
        assert info.status == 200
        assert info.headers.get("x-cs-hdr") == "ch1"
        assert info.trailers.get("x-cs-trl") == "ct1"

        # Bidi stream
        doubled = []
        async for item in grpc.Call(lambda: c, None, {}, REGISTRY, info).bidi_stream(
            CHAT, reqs()
        ):
            assert info.headers.get("x-bidi-hdr") == "bh1"
            doubled.append(item.n)
        assert doubled == [6, 8]
        assert info.trailers.get("x-bidi-trl") == "bt1"

    asyncio.run(run())
