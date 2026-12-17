"""The generated clients' errors, in encore.clients, and the connections they share."""

from __future__ import annotations

import asyncio
import gc
import os
import socket
import subprocess
import sys
import textwrap
import threading
import weakref
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace
from typing import Any, cast

import pytest
from opentelemetry import context, trace
from opentelemetry.trace import (
    NonRecordingSpan,
    SpanContext,
    SpanKind,
    StatusCode,
    TraceFlags,
    TraceState,
)

from encore import clients as encore_clients
from encore import env
from encore.errs import ErrCode
from encore.internal import clients, reqfields, testscope
from encore.clients import _propagate

PREFIX = "x-encore-meta-ctx-"
TRACE_ID = 0x0AF7651916CD43DD8448EB211C80319C


class Recorder:
    """Two servers, the app's service and a third party, recording requests.

    They keep connections open, as a service's server does, so that a client
    pools them.
    """

    def __init__(self) -> None:
        self.requests: list[tuple[str, str, dict[str, str], list[str]]] = []
        recorder = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:
                server = "service" if self.server is recorder.service else "third-party"
                fields = {
                    k.lower()[len(PREFIX) :]: v
                    for k, v in self.headers.items()
                    if k.lower().startswith(PREFIX)
                }
                traceparents = self.headers.get_all("traceparent") or []
                recorder.requests.append((server, self.path, fields, traceparents))
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"ok")

            def log_message(self, format: str, *args: object) -> None:
                pass

        self.service = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.third_party = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.service_url = f"http://127.0.0.1:{self.service.server_port}/orders"
        self.third_party_url = f"http://127.0.0.1:{self.third_party.server_port}"
        for server in (self.service, self.third_party):
            threading.Thread(target=server.serve_forever, daemon=True).start()
        _propagate.register(self.service_url)

    def close(self) -> None:
        for server in (self.service, self.third_party):
            server.shutdown()
            server.server_close()


@pytest.fixture
def recorder() -> Iterator[Recorder]:
    r = Recorder()
    yield r
    r.close()


class H2Recorder:
    """As [Recorder], over HTTP/2 without TLS (h2c), as gRPC services serve.

    Two hypercorn servers, each on a thread of its own.
    """

    def __init__(self) -> None:
        from hypercorn.asyncio import serve
        from hypercorn.config import Config

        self.requests: list[tuple[str, str, dict[str, str], list[str]]] = []
        self.http_versions: list[str] = []
        self._stops: list[tuple[asyncio.AbstractEventLoop, asyncio.Event]] = []
        urls = []
        for server in ("service", "third-party"):
            sock = socket.socket()
            sock.bind(("127.0.0.1", 0))
            sock.listen()
            port = sock.getsockname()[1]
            config = Config()
            # The server's, which closes it: not this object's too.
            config.bind = [f"fd://{sock.detach()}"]
            config.accesslog = None
            config.loglevel = "WARNING"
            started = threading.Event()

            def run(
                server: str = server,
                config: Config = config,
                started: threading.Event = started,
            ) -> None:
                async def main() -> None:
                    stop = asyncio.Event()
                    self._stops.append((asyncio.get_running_loop(), stop))
                    started.set()
                    await serve(self._app(server), config, shutdown_trigger=stop.wait)

                asyncio.run(main())

            thread = threading.Thread(target=run, daemon=True)
            thread.start()
            started.wait(10)
            urls.append(f"http://127.0.0.1:{port}")
        self.service_url = f"{urls[0]}/orders"
        self.third_party_url = urls[1]
        _propagate.register(self.service_url)

    def _app(self, server: str) -> Any:
        async def app(scope: Any, receive: Any, send: Any) -> None:
            if scope["type"] != "http":
                return
            headers: dict[str, list[str]] = {}
            for k, v in scope["headers"]:
                headers.setdefault(k.decode().lower(), []).append(v.decode())
            fields = {
                k[len(PREFIX) :]: v[0]
                for k, v in headers.items()
                if k.startswith(PREFIX)
            }
            self.requests.append(
                (server, scope["path"], fields, headers.get("traceparent", []))
            )
            self.http_versions.append(scope["http_version"])
            start = {"type": "http.response.start", "status": 200, "headers": []}
            await send(start)
            await send({"type": "http.response.body", "body": b"ok"})

        return app

    def close(self) -> None:
        for loop, stop in self._stops:
            loop.call_soon_threadsafe(stop.set)


@pytest.fixture
def h2_recorder() -> Iterator[H2Recorder]:
    pytest.importorskip("hypercorn")
    r = H2Recorder()
    yield r
    r.close()


def test_call_error() -> None:
    error = encore_clients.CallError(ErrCode.NOT_FOUND, "no such product")
    assert (error.code, error.message, error.status) == (
        ErrCode.NOT_FOUND,
        "no such product",
        404,
    )
    assert str(error) == "not_found: no such product"
    # An error status the answer had wins over the code's.
    assert encore_clients.CallError(ErrCode.UNKNOWN, "bad gateway", 502).status == 502
    with pytest.raises(TypeError):
        encore_clients.CallError("not_found", "no such product")  # ty: ignore[invalid-argument-type]

    errors = [{"message": "denied", "extensions": {"code": "PERMISSION_DENIED"}}]
    graphql = encore_clients.GraphQLRequestError(
        ErrCode.PERMISSION_DENIED, "denied", errors
    )
    assert isinstance(graphql, encore_clients.CallError)
    assert (graphql.errors, graphql.status) == (errors, 403)


def test_parameters_are_sent_as_the_other_languages_send_them() -> None:
    class Generated:
        def to_json(self) -> dict[str, object]:
            return {"a": 1}

    assert clients.param_text(True) == "true"
    assert clients.param_text(False) == "false"
    assert clients.param_text("x y") == "x y"
    assert clients.param_text(7) == "7"
    assert clients.param_text(Generated()) == '{"a": 1}'
    assert clients.param_text({"b": [Generated()]}) == '{"b": [{"a": 1}]}'
    assert clients.query_value([True, "x"]) == ["true", "x"]
    # OpenAPI's byte format is base64.
    assert clients.param_text(b"hi") == "aGk="
    assert clients.query_value([b"hi"]) == ["aGk="]
    with pytest.raises(encore_clients.CallError) as raised:
        clients.param_text({"a": object()})
    assert raised.value.code is ErrCode.INVALID_ARGUMENT


@pytest.mark.parametrize("value", [float("nan"), float("inf"), float("-inf")])
def test_a_float_parameter_is_sent_without_nan_or_infinity(value: float) -> None:
    # JSON has no form for them: the other languages' servers reject the nan
    # and inf str() would write.
    assert clients.param_text(1.5) == "1.5"
    for encode in (clients.param_text, clients.query_value):
        with pytest.raises(encore_clients.CallError) as raised:
            encode(value)
        assert raised.value.code is ErrCode.INVALID_ARGUMENT
    with pytest.raises(encore_clients.CallError):
        clients.query_value([1.5, value])


def test_a_json_body_of_none_is_null() -> None:
    assert clients.json_body(None) == b"null"
    assert clients.json_body({"a": [1]}) == b'{"a": [1]}'
    with pytest.raises(encore_clients.CallError) as raised:
        clients.json_body({"a": object()})
    assert raised.value.code is ErrCode.INVALID_ARGUMENT


@pytest.mark.parametrize("value", [float("nan"), float("inf"), float("-inf")])
def test_json_is_sent_without_nan_or_infinity(value: float) -> None:
    # JSON has no form for them: the other languages' servers reject the NaN
    # and Infinity Python's json would write.
    for encode in (clients.json_body, clients.param_text):
        with pytest.raises(encore_clients.CallError) as raised:
            encode({"ratio": value})
        assert raised.value.code is ErrCode.INVALID_ARGUMENT


def test_unless_not_found() -> None:
    async def answer() -> str:
        return "product"

    async def fail(code: ErrCode) -> str:
        raise encore_clients.CallError(code, "x")

    async def main() -> None:
        assert await encore_clients.unless_not_found(answer()) == "product"
        assert await encore_clients.unless_not_found(fail(ErrCode.NOT_FOUND)) is None
        with pytest.raises(encore_clients.CallError) as raised:
            await encore_clients.unless_not_found(fail(ErrCode.UNAVAILABLE))
        assert raised.value.code is ErrCode.UNAVAILABLE

    asyncio.run(main())


def test_one_httpx_client_per_loop_across_asyncio_runs(recorder: Recorder) -> None:
    made = []

    async def call() -> None:
        client = clients.httpx_client()
        # Every generated client on a loop shares its one.
        assert clients.httpx_client() is client
        made.append(client)
        for _ in range(2):
            response = await client.get(f"{recorder.service_url}/items")
            assert response.status_code == 200

    # As tests do, each call on a loop of its own: a connection works only on
    # the loop that opened it.
    for _ in range(3):
        asyncio.run(call())
    assert len(set(map(id, made))) == 3
    # Each closed when its loop finished, and forgotten.
    assert all(client.is_closed for client in made)
    assert not clients._httpx_clients


def test_finishing_a_loop_closes_its_client() -> None:
    loop = asyncio.new_event_loop()
    try:

        async def get():
            return clients.httpx_client()

        client = loop.run_until_complete(get())
        assert not client.is_closed
        # What asyncio.run, encore.run and its workers do before closing one.
        loop.run_until_complete(loop.shutdown_asyncgens())
        assert client.is_closed
        assert loop not in clients._httpx_clients
    finally:
        loop.close()


@pytest.mark.filterwarnings("error::pytest.PytestUnraisableExceptionWarning")
def test_a_loop_closed_without_finishing_is_let_go(recorder: Recorder) -> None:
    async def call() -> None:
        response = await clients.httpx_client().get(f"{recorder.service_url}/x")
        assert response.status_code == 200

    loop = asyncio.new_event_loop()
    loop.run_until_complete(call())
    # Closed without shutdown_asyncgens: its pooled connection still refers
    # to it, which keeps it alive while its client is kept.
    loop.close()
    closed = weakref.ref(loop)
    del loop
    gc.collect()
    assert closed() is not None

    # The next lookup, on any loop, lets it go.
    asyncio.run(call())
    gc.collect()
    assert closed() is None


@pytest.mark.filterwarnings("error::pytest.PytestUnraisableExceptionWarning")
def test_an_async_transport_lets_finished_loops_go(recorder: Recorder) -> None:
    import httpx

    from encore.clients.httpx import AsyncTransport

    # As an app's module-scope client, used by one test after another.
    transport = AsyncTransport()
    client = httpx.AsyncClient(transport=transport)
    loops: list[weakref.ref[asyncio.AbstractEventLoop]] = []
    own: list[Any] = []

    async def call() -> None:
        loops.append(weakref.ref(asyncio.get_running_loop()))
        response = await client.get(f"{recorder.service_url}/x")
        assert response.status_code == 200
        own.append(transport._transport())

    for _ in range(3):
        asyncio.run(call())
    # Each loop's transport closed when the loop finished.
    assert all(not t._pool.connections for t in own)

    # And one closed without finishing, by the next use, on any loop.
    loop = asyncio.new_event_loop()
    loop.run_until_complete(call())
    loop.close()
    del loop
    asyncio.run(call())

    # The loops go with what they had, which the test keeps no more.
    own.clear()
    gc.collect()
    assert [ref() for ref in loops] == [None] * 5


def run_with_context(calls, *, flags: int = 1) -> None:
    async def main() -> None:
        span = SpanContext(
            trace_id=TRACE_ID,
            span_id=0xB7AD6B7169203331,
            is_remote=True,
            trace_flags=TraceFlags(flags),
        )
        ctx = trace.set_span_in_context(NonRecordingSpan(span))
        token = context.attach(reqfields.with_fields({"user": "eyJpZCI6MX0"}, ctx))
        try:
            await calls()
        finally:
            context.detach(token)

    asyncio.run(main())


FORGED = {f"{PREFIX}user": "forged", f"{PREFIX}admin": "true"}


def assert_context_only_to_services(
    recorder: Recorder | H2Recorder, *, flags: int = 1
) -> None:
    user = {"user": "eyJpZCI6MX0"}
    # The trace once: pyqwest sends it itself, to any URL, as httpx does not.
    traced = [f"00-{TRACE_ID:032x}-b7ad6b7169203331-{flags:02x}"]
    assert [r[:3] for r in recorder.requests] == [
        ("service", "/orders/items", user),
        # The context's fields, in place of those the request had.
        ("service", "/orders/forged", user),
        # A third party gets none, not even those set by hand.
        ("third-party", "/elsewhere", {}),
    ]
    assert [r[3] for r in recorder.requests[:2]] == [traced, traced]


def test_httpx_client_sends_request_context_only_to_services(
    recorder: Recorder,
) -> None:
    async def calls() -> None:
        client = clients.httpx_client()
        await client.get(f"{recorder.service_url}/items")
        await client.get(f"{recorder.service_url}/forged", headers=FORGED)
        await client.get(f"{recorder.third_party_url}/elsewhere", headers=FORGED)

    run_with_context(calls, flags=0)
    assert_context_only_to_services(recorder, flags=0)


def test_pyqwest_client_sends_request_context_only_to_services(
    h2_recorder: H2Recorder,
) -> None:
    pytest.importorskip("pyqwest")
    recorder = h2_recorder

    async def calls() -> None:
        client = clients.pyqwest_client()
        await client.get(f"{recorder.service_url}/items")
        await client.get(f"{recorder.service_url}/forged", headers=FORGED)
        await client.get(f"{recorder.third_party_url}/elsewhere", headers=FORGED)

    run_with_context(calls)
    assert_context_only_to_services(recorder)
    # HTTP/2 with prior knowledge, as gRPC services speak it.
    assert recorder.http_versions == ["2", "2", "2"]


class _Carrying:
    """The runtime's half of a system test's scope: what its calls carry."""

    def carried(self) -> tuple[str, tuple[bytes, str]]:
        span = TRACE_ID.to_bytes(16, "big") + bytes([2]) * 8 + b"\x01"
        return reqfields.encode("0123456789abcdef"), (span, "encore=rc")


def run_in_a_system_test(monkeypatch: pytest.MonkeyPatch, calls) -> None:
    monkeypatch.setattr(testscope, "_testing", True)
    monkeypatch.setattr(testscope, "_system", True)
    scope = testscope.Scope("a system test", native=cast(Any, _Carrying()))

    async def main() -> None:
        with scope:
            await calls()

    asyncio.run(main())


def assert_the_test_only_to_services(recorder: Recorder | H2Recorder) -> None:
    assert recorder.requests == [
        (
            "service",
            "/orders/items",
            {"encore-test": reqfields.encode("0123456789abcdef")},
            # The test's span, where no span is current.
            [f"00-{TRACE_ID:032x}-0202020202020202-01"],
        ),
        ("third-party", "/elsewhere", {}, []),
    ]


def test_httpx_client_carries_a_system_test(
    recorder: Recorder, monkeypatch: pytest.MonkeyPatch
) -> None:
    async def calls() -> None:
        client = clients.httpx_client()
        await client.get(f"{recorder.service_url}/items")
        await client.get(f"{recorder.third_party_url}/elsewhere")

    run_in_a_system_test(monkeypatch, calls)
    assert_the_test_only_to_services(recorder)


def test_pyqwest_client_carries_a_system_test(
    h2_recorder: H2Recorder, monkeypatch: pytest.MonkeyPatch
) -> None:
    pytest.importorskip("pyqwest")
    recorder = h2_recorder

    async def calls() -> None:
        client = clients.pyqwest_client()
        await client.get(f"{recorder.service_url}/items")
        await client.get(f"{recorder.third_party_url}/elsewhere")

    run_in_a_system_test(monkeypatch, calls)
    assert_the_test_only_to_services(recorder)


def test_pyqwest_client_is_one_for_the_process_and_any_loop(
    h2_recorder: H2Recorder,
) -> None:
    pyqwest = pytest.importorskip("pyqwest")
    recorder = h2_recorder
    client = clients.pyqwest_client()
    assert isinstance(client, pyqwest.Client)

    async def call() -> None:
        assert clients.pyqwest_client() is client
        response = await client.get(f"{recorder.service_url}/items")
        assert response.status == 200

    for _ in range(3):
        asyncio.run(call())


def test_imports_without_httpx_or_pyqwest() -> None:
    script = textwrap.dedent("""
        import asyncio, sys

        class Missing:
            def find_spec(self, name, path=None, target=None):
                if name.split(".")[0] in ("httpx", "pyqwest"):
                    raise ModuleNotFoundError(f"No module named {name!r}", name=name)

        sys.meta_path.insert(0, Missing())
        from encore.internal import clients

        assert not {"httpx", "pyqwest"} & set(sys.modules), sys.modules.keys()

        async def main():
            try:
                clients.httpx_client()
            except ImportError as error:
                assert "pip install 'encore-dev[httpx]'" in str(error), error
            else:
                raise AssertionError("httpx_client did not raise")

        asyncio.run(main())
        try:
            clients.pyqwest_client()
        except ImportError as error:
            assert "pip install 'encore-dev[grpc]'" in str(error), error
        else:
            raise AssertionError("pyqwest_client did not raise")
        """)
    result = subprocess.run(
        [sys.executable, "-c", script],
        env=os.environ.copy(),
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_pyqwest_client_trusts_the_ca_files_openssl_reads(
    tmp_path: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    pem = b"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"
    (tmp_path / "file.pem").write_bytes(pem.replace(b"MIIB", b"FILE"))
    certs = tmp_path / "certs"
    certs.mkdir()
    (certs / "a.0").write_bytes(pem.replace(b"MIIB", b"DIRA"))
    (certs / "notes.txt").write_bytes(b"not a certificate")
    monkeypatch.setenv("SSL_CERT_FILE", str(tmp_path / "file.pem"))
    monkeypatch.setenv("SSL_CERT_DIR", f"{certs}{os.pathsep}{tmp_path / 'missing'}")
    found = clients._ca_certificates()
    assert found is not None
    assert [line for line in found.split(b"\n") if line in (b"FILE", b"DIRA")] == [
        b"FILE",
        b"DIRA",
    ]
    monkeypatch.delenv("SSL_CERT_FILE")
    monkeypatch.delenv("SSL_CERT_DIR")
    assert clients._ca_certificates() is None


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("first_flags", [0, 1])
@pytest.mark.parametrize("redirect", [False, True])
async def test_httpx_reused_request_uses_current_parent(
    asynchronous, first_flags, redirect, backend, monkeypatch
) -> None:
    import httpx
    from encore.clients import httpx as service_httpx

    base = "http://internal.test/orders"
    monkeypatch.setattr(
        env, "runtime", lambda: SimpleNamespace(service_base_url=lambda _: base)
    )
    seen = []

    def reply(request: httpx.Request) -> httpx.Response:
        seen.append((request.headers["traceparent"], request.headers.get("tracestate")))
        if redirect and request.url.path.endswith("/items"):
            return httpx.Response(302, headers={"Location": "/orders/landed"})
        return httpx.Response(200)

    parents = [
        SpanContext(
            TRACE_ID, 123, True, TraceFlags(first_flags), TraceState([("a", "b")])
        ),
        SpanContext(TRACE_ID + 1, 456, True, TraceFlags(1)),
    ]
    base_transport = httpx.MockTransport(reply)
    if asynchronous:
        async with service_httpx.service_client(
            "orders", transport=base_transport
        ) as client:
            request = client.build_request("GET", "/items")
            for parent in parents:
                with trace.use_span(NonRecordingSpan(parent)):
                    response = await client.send(request, follow_redirects=True)
                    assert response.status_code == 200
                    request = response.request
    else:
        with service_httpx.sync_service_client(
            "orders", transport=base_transport
        ) as sync_client:
            request = sync_client.build_request("GET", "/items")
            for parent in parents:
                with trace.use_span(NonRecordingSpan(parent)):
                    response = sync_client.send(request, follow_redirects=True)
                    assert response.status_code == 200
                    request = response.request

    assert len(backend.spans()) == 1 + first_flags
    span = backend.spans()[-1]
    assert span.parent_span_id == f"{parents[1].span_id:016x}"
    assert seen[-1] == (f"00-{parents[1].trace_id:032x}-{span.span_id}-01", None)


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("basic", [False, True])
async def test_httpx_401_span_ends_before_response_hook(
    asynchronous, basic, backend, monkeypatch
) -> None:
    import httpx

    from encore.clients import httpx as service_httpx

    base = "http://internal.test/orders"
    monkeypatch.setattr(
        env, "runtime", lambda: SimpleNamespace(service_base_url=lambda _: base)
    )
    seen = []

    def reply(request: httpx.Request) -> httpx.Response:
        return httpx.Response(
            401,
            headers={"WWW-Authenticate": 'Digest realm="test", nonce="n", qop="auth"'},
        )

    def on_response(response: httpx.Response) -> None:
        span = backend.only_span()
        seen.append(
            (response.status_code, span.attributes["http.response.status_code"])
        )
        assert span.status_code == StatusCode.ERROR.value

    async def on_async_response(response: httpx.Response) -> None:
        on_response(response)

    transport = httpx.MockTransport(reply)
    auth = httpx.BasicAuth("u", "p") if basic else None
    parent = SpanContext(TRACE_ID, 123, True, TraceFlags(1))
    with trace.use_span(NonRecordingSpan(parent)):
        if asynchronous:
            async with service_httpx.service_client(
                "orders",
                transport=transport,
                auth=auth,
                event_hooks={"response": [on_async_response]},
            ) as client:
                assert (await client.get("/items")).status_code == 401
        else:
            with service_httpx.sync_service_client(
                "orders",
                transport=transport,
                auth=auth,
                event_hooks={"response": [on_response]},
            ) as client:
                assert client.get("/items").status_code == 401

    assert seen == [(401, 401)]


@pytest.mark.parametrize("asynchronous", [False, True])
async def test_httpx_digest_replay_keeps_one_span(asynchronous, backend, monkeypatch):
    import httpx

    from encore.clients import httpx as service_httpx

    base = "http://internal.test/orders"
    monkeypatch.setattr(
        env, "runtime", lambda: SimpleNamespace(service_base_url=lambda _: base)
    )
    seen = []

    def reply(request: httpx.Request) -> httpx.Response:
        auth = request.headers.get("authorization")
        seen.append((auth, request.headers["traceparent"]))
        if auth is None:
            return httpx.Response(
                401,
                headers={
                    "WWW-Authenticate": 'Digest realm="test", nonce="n", qop="auth"'
                },
            )
        return httpx.Response(200)

    parents = [
        SpanContext(TRACE_ID, 123, True, TraceFlags(1)),
        SpanContext(TRACE_ID + 1, 456, True, TraceFlags(1)),
    ]
    transport = httpx.MockTransport(reply)
    if asynchronous:
        async with service_httpx.service_client(
            "orders", transport=transport
        ) as client:
            request = client.build_request("GET", "/items")
            for parent in parents:
                request.headers.pop("authorization", None)
                with trace.use_span(NonRecordingSpan(parent)):
                    response = await client.send(
                        request, auth=httpx.DigestAuth("u", "p")
                    )
                assert response.status_code == 200
    else:
        with service_httpx.sync_service_client(
            "orders", transport=transport
        ) as sync_client:
            request = sync_client.build_request("GET", "/items")
            for parent in parents:
                request.headers.pop("authorization", None)
                with trace.use_span(NonRecordingSpan(parent)):
                    response = sync_client.send(
                        request, auth=httpx.DigestAuth("u", "p")
                    )
                assert response.status_code == 200

    assert len(backend.spans()) == 2
    for i, (span, parent) in enumerate(zip(backend.spans(), parents)):
        assert span.parent_span_id == f"{parent.span_id:016x}"
        assert span.attributes["http.response.status_code"] == 200
        assert span.status_code == StatusCode.UNSET.value
        challenge, replay = seen[2 * i : 2 * i + 2]
        header = f"00-{parent.trace_id:032x}-{span.span_id}-01"
        assert challenge == (None, header)
        assert replay[0].startswith("Digest ") and replay[1] == header


@pytest.mark.parametrize("generated", [False, True])
async def test_http_client_span(generated, backend, monkeypatch) -> None:
    import httpx
    from encore.clients import httpx as service_httpx

    base = "http://internal.test/orders"
    monkeypatch.setattr(
        env, "runtime", lambda: SimpleNamespace(service_base_url=lambda _: base)
    )
    if generated:
        base = env.service("orders").url
    sent = []

    async def send(request: httpx.Request) -> httpx.Response:
        sent.append(dict(request.headers))
        if request.url.path.endswith("/fail"):
            raise httpx.ConnectError("private URL/parameter")
        if request.url.path.endswith("/redirect"):
            return httpx.Response(
                302, headers={"Location": "http://external.test/landing"}
            )
        return httpx.Response(404)

    # The generated OpenAPI/GraphQL helper can be wrapped again by a caller.
    transport = service_httpx.AsyncTransport(httpx.MockTransport(send))
    client = (
        clients.httpx_client_over(transport)
        if generated
        else service_httpx.service_client("orders", transport=transport)
    )
    parent = SpanContext(
        TRACE_ID, 123, True, TraceFlags(1), TraceState([("vendor", "state")])
    )
    explicit = {"TraceParent": "explicit", "TraceState": "vendor=explicit"}
    target = base + "/private?token=secret"
    async with client:
        with trace.use_span(NonRecordingSpan(parent)):
            assert (await client.request("QUERY", target)).status_code == 404
            assert (await client.get(target, headers=explicit)).status_code == 404
            assert (await client.get("http://external.test/private")).status_code == 404
            assert (
                await client.get(base + "/redirect", follow_redirects=True)
            ).status_code == 404
            with pytest.raises(httpx.ConnectError, match="private URL/parameter"):
                await client.get(base + "/fail")
            await client.post(
                target, headers={"Content-Type": "application/grpc+proto"}
            )
        await client.get(target)
        with trace.use_span(
            NonRecordingSpan(SpanContext(TRACE_ID, 123, True, TraceFlags(0)))
        ):
            await client.get(target)

    span, redirect, failure = backend.spans()
    assert len(backend.starts) == 3
    for exported, request in [(span, sent[0]), (redirect, sent[3]), (failure, sent[5])]:
        assert exported.scope_name == "encore.sdk"
        assert exported.kind == SpanKind.CLIENT.value
        assert exported.parent_span_id == f"{parent.span_id:016x}"
        assert exported.name == ("QUERY" if exported is span else "GET")
        assert (
            request["traceparent"] == f"00-{parent.trace_id:032x}-{exported.span_id}-01"
        )
        assert request["tracestate"] == "vendor=state"
    assert span.attributes == {
        "http.request.method": "QUERY",
        "http.response.status_code": 404,
    }
    assert span.status_code == StatusCode.ERROR.value
    assert failure.attributes == {
        "http.request.method": "GET",
    }
    assert failure.status_code == StatusCode.ERROR.value
    assert failure.status_message == "" and failure.events == []
    assert (
        sent[1]["traceparent"] == "explicit"
        and sent[1]["tracestate"] == "vendor=explicit"
    )
    assert "traceparent" not in sent[2]
    assert sent[4]["traceparent"] == f"00-{TRACE_ID:032x}-{parent.span_id:016x}-01"
    assert "traceparent" not in sent[-2]
    assert sent[-1]["traceparent"] == f"00-{TRACE_ID:032x}-{parent.span_id:016x}-00"


@pytest.mark.parametrize("override", [False, True])
async def test_http_client_span_on_shared_origin(
    override, backend, monkeypatch
) -> None:
    import httpx

    from encore.clients import httpx as service_httpx

    bases = {
        "orders": "http://shared.test/orders",
        "catalog": "http://shared.test/catalog",
    }
    monkeypatch.setattr(
        env, "runtime", lambda: SimpleNamespace(service_base_url=bases.get)
    )
    env.service("catalog")
    sent = []

    async def reply(request: httpx.Request) -> httpx.Response:
        sent.append(request.headers)
        return httpx.Response(200)

    parent = SpanContext(TRACE_ID, 123, True, TraceFlags(1))
    async with service_httpx.service_client(
        "orders", transport=httpx.MockTransport(reply)
    ) as client:
        with trace.use_span(NonRecordingSpan(parent)):
            headers = {"X-Encore-Service": "catalog"} if override else {}
            assert (await client.get("/items", headers=headers)).status_code == 200
    span = backend.only_span()
    assert sent[0].get("x-encore-service") == ("catalog" if override else None)
    assert sent[0]["traceparent"] == f"00-{TRACE_ID:032x}-{span.span_id}-01"
    assert span.name == "GET"
    assert span.kind == SpanKind.CLIENT.value
    assert span.attributes == {
        "http.request.method": "GET",
        "http.response.status_code": 200,
    }


def test_header_mapping_preserves_duplicates_and_original_pairs() -> None:
    pairs = [("X-Tag", "one"), ("Empty", ""), ("x-TAG", "two"), ("X-Last", "3")]
    headers = encore_clients.Headers(iter(pairs))
    expected = {"x-tag": "one, two", "empty": "", "x-last": "3"}

    for _ in range(2):
        assert len(headers) == 3
        assert headers["X-tAg"] == "one, two"
        assert headers["EMPTY"] == ""
        assert headers.get_list("missing") == []
        with pytest.raises(KeyError) as err:
            headers["Missing"]
        assert err.value.args == ("Missing",)
        values = headers.get_list("X-Tag")
        values.clear()
        assert headers.get_list("x-tag") == ["one", "two"]
        assert dict(headers) == expected
        assert list(headers.items()) == list(expected.items())
        assert headers.multi_items() == pairs


def test_response_info_and_headers() -> None:
    from encore.clients import Headers, ResponseInfo

    info = ResponseInfo()
    assert info.status == 0
    assert len(info.headers) == 0
    assert len(info.trailers) == 0

    info._set_headers(
        201,
        [
            ("X-Request-Id", "req-1"),
            ("Set-Cookie", "sid=abc; Path=/"),
            ("Set-Cookie", "theme=dark"),
        ],
    )
    info._set_trailers([("X-Cost", "42")])
    assert info.status == 201
    assert info.headers["x-request-id"] == "req-1"
    assert info.headers.get("X-REQUEST-ID") == "req-1"
    assert info.headers.get_list("set-cookie") == ["sid=abc; Path=/", "theme=dark"]
    assert info.headers["set-cookie"] == "sid=abc; Path=/, theme=dark"
    assert info.trailers.get("x-cost") == "42"
    assert isinstance(info.headers, Headers)

    info._reset()
    assert info.status == 0
    assert info.headers.get("x-request-id") is None
    assert info.trailers.get("x-cost") is None
