"""Encore's ASGI and WSGI middleware, and living beside OpenTelemetry's own."""

from __future__ import annotations

import os
import subprocess
import sys
import textwrap
from pathlib import Path
from typing import Any, Optional

import pytest
from fake_tracing import FakeBackend
from opentelemetry import trace
from opentelemetry.instrumentation.asgi import OpenTelemetryMiddleware as OtelASGI
from opentelemetry.instrumentation.wsgi import OpenTelemetryMiddleware as OtelWSGI
from opentelemetry.trace import SpanKind, StatusCode

from encore import reqctx
from encore.internal import reqfields
from encore.server import _tracing, asgi, wsgi
from encore.tracing import tracer_provider

TRACE_ID = "0af7651916cd43dd8448eb211c80319c"
PARENT_ID = "b7ad6b7169203331"
TRACEPARENT = f"00-{TRACE_ID}-{PARENT_ID}-01"

user = reqctx.Field[str]("mw-user")


class Seen:
    """What a handler saw: its field, and the span it ran in."""

    user: Optional[str] = None
    span_id: Optional[int] = None
    trace_id: Optional[int] = None


class Route:
    def __init__(self, path_format: str) -> None:
        self.path_format = path_format


#: For an ASGI callable a test's app never calls.
_unused: Any = None


def http_scope(headers: list[tuple[bytes, bytes]]) -> dict[str, Any]:
    return {
        "type": "http",
        "asgi": {"version": "3.0"},
        "http_version": "1.1",
        "method": "GET",
        "scheme": "http",
        "path": "/orders/42",
        "raw_path": b"/orders/42",
        "root_path": "",
        "query_string": b"",
        "headers": headers,
        "server": ("svc.internal", 8080),
        "client": ("10.0.0.7", 51000),
    }


def asgi_app(seen: Seen, status: int = 200, raises: bool = False):
    async def app(scope, receive, send):
        assert scope["type"] in ("http", "websocket")
        seen.user = user.get()
        sc = trace.get_current_span().get_span_context()
        seen.span_id, seen.trace_id = sc.span_id, sc.trace_id
        if scope["type"] == "websocket":
            return
        # As FastAPI's router does: the matched route, in the scope.
        scope["route"] = Route("/orders/{id}")
        if raises:
            raise RuntimeError("boom")
        await send({"type": "http.response.start", "status": status, "headers": []})
        await send({"type": "http.response.body", "body": b"ok"})

    return app


async def call(app, scope: dict[str, Any]) -> list[dict[str, Any]]:
    sent: list[dict[str, Any]] = []

    async def receive():
        return {"type": "http.request", "body": b"", "more_body": False}

    async def send(message):
        sent.append(message)

    await app(scope, receive, send)
    return sent


def request_headers(*extra: tuple[bytes, bytes]) -> list[tuple[bytes, bytes]]:
    return [
        (b"host", b"orders.internal:9000"),
        (b"user-agent", b"tests/1"),
        (b"traceparent", TRACEPARENT.encode()),
        (b"x-encore-meta-ctx-mw-user", reqfields.encode("u1").encode()),
        *extra,
    ]


@pytest.mark.parametrize("has_raw_path", [True, False])
async def test_sensitive_path_is_not_exported(backend: FakeBackend, has_raw_path: bool):
    async def app(scope, receive, send):
        assert scope["path"] == "/private/synthetic-secret"
        assert (b"user-agent", b"tests/1") in scope["headers"]
        await send({"type": "http.response.start", "status": 200, "headers": []})
        await send({"type": "http.response.body", "body": b"ok"})

    scope = http_scope(request_headers())
    scope.update(
        path="/private/synthetic-secret",
        raw_path=b"/private/synthetic-secret",
        query_string=b"token=secret&view=short",
    )
    if not has_raw_path:
        del scope["raw_path"]
    await call(asgi.Middleware(app), scope)

    span = backend.only_span()
    if has_raw_path:
        assert span.attributes["url.path"] == "/private/REDACTED"
        assert span.name == "GET /private/{id}"
    else:
        assert "url.path" not in span.attributes
        assert "http.route" not in span.attributes
        assert span.name == "GET"
    assert span.attributes.get("url.query") == (
        "token=REDACTED&view=short" if has_raw_path else None
    )
    assert span.attributes.get("user_agent.original") == (
        "[REDACTED]" if has_raw_path else None
    )


async def test_a_request_continues_its_trace_in_a_server_span(backend: FakeBackend):
    seen = Seen()
    await call(asgi.Middleware(asgi_app(seen)), http_scope(request_headers()))

    span = backend.only_span()
    assert span.kind == SpanKind.SERVER.value
    assert span.name == "GET /orders/{id}"
    assert span.trace_id == TRACE_ID
    assert span.parent_span_id == PARENT_ID
    assert span.attributes == {
        "http.request.method": "GET",
        "url.path": "/orders/42",
        "user_agent.original": "tests/1",
        "url.scheme": "http",
        "server.address": "orders.internal",
        "server.port": 9000,
        "network.protocol.version": "1.1",
        "client.address": "10.0.0.7",
        "http.route": "/orders/{id}",
        "http.response.status_code": 200,
    }
    # The handler ran in the span, with the request's fields.
    assert seen.user == "u1"
    assert f"{seen.span_id:016x}" == span.span_id


async def test_failures_are_errors(backend: FakeBackend):
    await call(
        asgi.Middleware(asgi_app(Seen(), status=503)), http_scope(request_headers())
    )
    failed = backend.only_span()
    assert failed.status_code == StatusCode.ERROR.value
    assert failed.attributes["error.type"] == "503"

    backend.ends.clear()
    await call(
        asgi.Middleware(asgi_app(Seen(), status=404)), http_scope(request_headers())
    )
    assert backend.only_span().status_code == StatusCode.UNSET.value

    backend.ends.clear()
    with pytest.raises(RuntimeError, match="boom"):
        await call(
            asgi.Middleware(asgi_app(Seen(), raises=True)),
            http_scope(request_headers()),
        )
    raised = backend.only_span()
    assert raised.status_code == StatusCode.ERROR.value
    assert raised.attributes["error.type"] == "RuntimeError"
    assert raised.attributes["http.response.status_code"] == 500
    assert "exception" in raised.events


async def test_without_tracing_only_the_fields_are_taken(backend: FakeBackend):
    seen = Seen()
    await call(
        asgi.Middleware(asgi_app(seen), tracing=False), http_scope(request_headers())
    )
    assert backend.ends == []
    assert seen.user == "u1"
    assert seen.span_id == 0


async def test_a_request_without_fields_has_none_of_an_outer_context(
    backend: FakeBackend,
):
    seen = Seen()
    with user.set("leaked"):
        await call(asgi.Middleware(asgi_app(seen), tracing=False), http_scope([]))
    assert seen.user is None


async def test_inside_opentelemetry_s_middleware_its_span_is_the_request_s(
    backend: FakeBackend,
):
    seen = Seen()
    app = OtelASGI(asgi.Middleware(asgi_app(seen)), tracer_provider=tracer_provider())
    await call(app, http_scope(request_headers()))

    servers = [s for s in backend.spans() if s.kind == SpanKind.SERVER.value]
    assert len(servers) == 1
    assert servers[0].scope_name != _tracing.SCOPE
    assert servers[0].trace_id == TRACE_ID
    assert seen.user == "u1"
    assert f"{seen.span_id:016x}" == servers[0].span_id


async def test_outside_opentelemetry_s_middleware_its_span_nests_under_encore_s(
    backend: FakeBackend,
):
    seen = Seen()
    app = asgi.Middleware(OtelASGI(asgi_app(seen), tracer_provider=tracer_provider()))
    await call(app, http_scope(request_headers()))

    # Seeing a span active, OpenTelemetry's starts an internal one under it:
    # the request has one server span.
    (ours,) = [s for s in backend.spans() if s.kind == SpanKind.SERVER.value]
    assert ours.scope_name == _tracing.SCOPE
    assert ours.parent_span_id == PARENT_ID
    # Its request span; it also records one for each message sent.
    (theirs,) = [
        s
        for s in backend.spans()
        if s.scope_name != _tracing.SCOPE and not s.name.endswith("http send")
    ]
    assert theirs.kind == SpanKind.INTERNAL.value
    assert theirs.parent_span_id == ours.span_id
    assert theirs.trace_id == ours.trace_id == TRACE_ID
    # Their extract starts afresh, and the global propagator gives the fields back.
    assert seen.user == "u1"


async def test_a_websocket_continues_its_trace_without_a_span(backend: FakeBackend):
    seen = Seen()
    scope = http_scope(request_headers())
    scope["type"] = "websocket"
    await asgi.Middleware(asgi_app(seen))(scope, _unused, _unused)
    assert backend.ends == []
    assert seen.user == "u1"
    assert f"{seen.trace_id:032x}" == TRACE_ID


async def test_lifespan_passes_through(backend: FakeBackend):
    calls = []

    async def app(scope, receive, send):
        calls.append(scope["type"])

    await asgi.Middleware(app)({"type": "lifespan"}, _unused, _unused)
    assert calls == ["lifespan"]


def wsgi_environ(**extra: str) -> dict[str, Any]:
    return {
        "REQUEST_METHOD": "POST",
        "PATH_INFO": "/orders",
        "SERVER_NAME": "svc.internal",
        "SERVER_PORT": "8080",
        "SERVER_PROTOCOL": "HTTP/1.1",
        "REMOTE_ADDR": "10.0.0.7",
        "HTTP_HOST": "orders.internal",
        "HTTP_TRACEPARENT": TRACEPARENT,
        "HTTP_X_ENCORE_META_CTX_MW_USER": reqfields.encode("u1"),
        "wsgi.url_scheme": "http",
        "wsgi.input": None,
        "wsgi.errors": sys.stderr,
        **extra,
    }


def wsgi_app(seen: Seen, status: str = "201 Created"):
    def app(environ, start_response):
        seen.user = user.get()
        start_response(status, [("content-type", "text/plain")])

        def body():
            # The body is produced as the server iterates, in the request's context.
            sc = trace.get_current_span().get_span_context()
            seen.span_id = sc.span_id
            yield b"ok"

        return body()

    return app


def run_wsgi(app, environ: dict[str, Any]) -> tuple[list[str], bytes]:
    statuses: list[str] = []
    result = app(
        environ, lambda status, headers, exc_info=None: statuses.append(status)
    )
    try:
        body = b"".join(result)
    finally:
        close = getattr(result, "close", None)
        if close:
            close()
    return statuses, body


@pytest.mark.parametrize("raw_key", ["RAW_URI", "REQUEST_URI", None])
def test_wsgi_sensitive_path_is_not_exported(backend: FakeBackend, raw_key):
    def app(environ, start_response):
        assert environ["PATH_INFO"] == "/private/synthetic-secret"
        assert environ["HTTP_USER_AGENT"] == "synthetic-agent"
        start_response("200 OK", [])
        return [b"ok"]

    env = wsgi_environ(
        REQUEST_METHOD="GET",
        PATH_INFO="/private/synthetic-secret",
        HTTP_USER_AGENT="synthetic-agent",
    )
    if raw_key is not None:
        env[raw_key] = "/private/synthetic-secret?token=secret&view=short"
    run_wsgi(wsgi.Middleware(app), env)
    span = backend.only_span()
    if raw_key is None:
        assert "url.path" not in span.attributes
        assert "http.route" not in span.attributes
        assert span.name == "GET"
    else:
        assert span.attributes["url.path"] == "/private/REDACTED"
        assert span.name == "GET /private/{id}"
    assert span.attributes.get("url.query") == (
        "token=REDACTED&view=short" if raw_key else None
    )
    assert span.attributes.get("user_agent.original") == (
        "[REDACTED]" if raw_key else None
    )


def test_wsgi_requests_continue_their_trace(backend: FakeBackend):
    seen = Seen()
    statuses, body = run_wsgi(wsgi.Middleware(wsgi_app(seen)), wsgi_environ())
    assert (statuses, body) == (["201 Created"], b"ok")

    span = backend.only_span()
    assert span.kind == SpanKind.SERVER.value
    assert span.name == "POST"
    assert span.trace_id == TRACE_ID
    assert span.parent_span_id == PARENT_ID
    assert span.attributes["http.response.status_code"] == 201
    assert span.attributes["server.address"] == "orders.internal"
    assert span.attributes["network.protocol.version"] == "1.1"
    assert seen.user == "u1"
    assert f"{seen.span_id:016x}" == span.span_id


def test_wsgi_without_tracing_and_beside_opentelemetry(backend: FakeBackend):
    seen = Seen()
    run_wsgi(wsgi.Middleware(wsgi_app(seen), tracing=False), wsgi_environ())
    assert backend.ends == [] and seen.user == "u1"

    seen = Seen()
    inside = OtelWSGI(
        wsgi.Middleware(wsgi_app(seen)), tracer_provider=tracer_provider()
    )
    run_wsgi(inside, wsgi_environ())
    (server,) = [s for s in backend.spans() if s.kind == SpanKind.SERVER.value]
    assert server.scope_name != _tracing.SCOPE
    assert seen.user == "u1"

    backend.ends.clear()
    seen = Seen()
    outside = wsgi.Middleware(
        OtelWSGI(wsgi_app(seen), tracer_provider=tracer_provider())
    )
    run_wsgi(outside, wsgi_environ())
    (ours,) = [s for s in backend.spans() if s.kind == SpanKind.SERVER.value]
    assert ours.scope_name == _tracing.SCOPE
    (theirs,) = [s for s in backend.spans() if s.scope_name != _tracing.SCOPE]
    assert theirs.parent_span_id == ours.span_id


@pytest.mark.parametrize("setup", ["asgi", "wsgi", "run"])
@pytest.mark.parametrize("globals", ["pristine", "external", "encore"])
def test_sdk_records_without_changing_global_providers(
    setup: str, globals: str
) -> None:
    _run(
        f"SETUP = {setup!r}\nGLOBALS = {globals!r}\n"
        + textwrap.dedent("""
        import asyncio
        import io
        import json
        import logging
        from opentelemetry import trace, metrics as otel_metrics, _logs

        if GLOBALS == "external":
            trace.set_tracer_provider(trace.NoOpTracerProvider())
            otel_metrics.set_meter_provider(otel_metrics.NoOpMeterProvider())
            _logs.set_logger_provider(_logs.NoOpLoggerProvider())
        before = (trace.get_tracer_provider(), otel_metrics.get_meter_provider(),
                  _logs.get_logger_provider())

        import encore
        from encore import logs, metrics, tracing
        from fake_tracing import FakeBackend
        from fake_metrics import FakeMeters
        from test_server_middleware import (
            Seen, asgi_app, call, http_scope, request_headers,
            wsgi_app, run_wsgi, wsgi_environ,
        )
        from encore.server import asgi, wsgi

        backend = FakeBackend()
        meters = FakeMeters()
        tracing.tracer_provider()._backend = backend
        metrics.meter_provider()._backend = meters
        if GLOBALS == "encore":
            trace.set_tracer_provider(tracing.tracer_provider())
            otel_metrics.set_meter_provider(metrics.meter_provider())
            before = (trace.get_tracer_provider(), otel_metrics.get_meter_provider(),
                      _logs.get_logger_provider())

        if SETUP == "asgi":
            asyncio.run(call(asgi.Middleware(asgi_app(Seen())),
                             http_scope(request_headers())))
            assert backend.only_span().name == "GET /orders/{id}"
        elif SETUP == "wsgi":
            run_wsgi(wsgi.Middleware(wsgi_app(Seen())), wsgi_environ())
            assert backend.only_span().name == "POST"
        else:
            async def app(scope, receive, send):
                assert scope["type"] == "lifespan"
                await receive()
                await send({"type": "lifespan.startup.failed", "message": "stop"})
            try:
                encore.run(app, host="127.0.0.1", port=0)
            except SystemExit as error:
                assert error.code == 1
            else:
                raise AssertionError("startup must fail")

        output = io.StringIO()
        handler = logs.StructuredLogHandler(output)
        logger = logging.getLogger("encore.logs")
        logger.setLevel(logging.INFO)
        logger.addHandler(handler)
        record = logging.LogRecord("app", logging.INFO, "", 0, "work", (), None)
        with tracing.span("sdk work") as span:
            assert span.is_recording()
            handler.handle(record)
            logs.info("sdk log", order_id=42)
            metrics.Counter("private_requests").increment()
        recorded = backend.spans()[-1]
        assert recorded.name == "sdk work"
        assert meters.instruments[-1].records[0][0] == 1
        logged = [json.loads(line) for line in output.getvalue().splitlines()]
        assert [line["message"] for line in logged] == ["work", "sdk log"]
        assert logged[-1]["order_id"] == 42
        for line in logged:
            assert line["trace_id"] == recorded.trace_id
            assert line["span_id"] == recorded.span_id

        if GLOBALS == "encore":
            with trace.get_tracer("caller").start_as_current_span("opt-in work"):
                pass
            otel_metrics.get_meter("caller").create_counter("opt_in_requests").add(2)
            assert backend.spans()[-1].name == "opt-in work"
            assert meters.instruments[-1].records[0][0] == 2
        after = (trace.get_tracer_provider(), otel_metrics.get_meter_provider(),
                 _logs.get_logger_provider())
        assert all(a is b for a, b in zip(after, before)), (after, before)
        """)
    )


def _run(script: str) -> None:
    result = subprocess.run(
        [sys.executable, "-c", textwrap.dedent(script)],
        env={
            **os.environ,
            "PYTHONPATH": os.pathsep.join(
                [str(Path(__file__).parent), os.environ.get("PYTHONPATH", "")]
            ),
        },
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_service_calls_continue_the_current_trace(backend: FakeBackend):
    from encore.clients import _propagate

    _propagate.register("http://svc.example/orders")
    tracer = tracer_provider().get_tracer("test")
    with tracer.start_as_current_span("handler") as span:
        headers: dict[str, str] = {}
        _propagate.prepare("http://svc.example/orders/1", headers)
        sc = span.get_span_context()
        assert headers["traceparent"] == f"00-{sc.trace_id:032x}-{sc.span_id:016x}-01"

        # An instrumented client's own trace context is kept.
        theirs = {"Traceparent": TRACEPARENT}
        _propagate.prepare("http://svc.example/orders/1", theirs)
        assert theirs == {"Traceparent": TRACEPARENT}

        # A third party gets none from Encore.
        elsewhere: dict[str, str] = {}
        _propagate.prepare("http://elsewhere.example/", elsewhere)
        assert elsewhere == {}


async def test_third_party_starlette_span_is_not_rewritten(backend: FakeBackend):
    pytest.importorskip("starlette")
    from starlette.applications import Starlette
    from starlette.responses import PlainTextResponse
    from starlette.routing import Route as StarletteRoute

    async def handler(request):
        assert request.path_params["id"] == "synthetic-secret"
        assert request.headers["user-agent"] == "synthetic-agent"
        return PlainTextResponse("ok")

    app = OtelASGI(
        asgi.Middleware(Starlette(routes=[StarletteRoute("/private/{id}", handler)])),
        tracer_provider=tracer_provider(),
    )
    scope = http_scope([(b"user-agent", b"synthetic-agent")])
    scope.update(
        path="/private/synthetic-secret", raw_path=b"/private/synthetic-secret"
    )
    sent = await call(app, scope)
    assert sent[-1]["body"] == b"ok"
    (server,) = [s for s in backend.spans() if s.kind == SpanKind.SERVER.value]
    assert server.scope_name != _tracing.SCOPE
    # This is the documented third-party boundary, not Encore-owned metadata.
    assert server.attributes["url.path"] == "/private/synthetic-secret"
    assert "synthetic-secret" in server.name
    assert server.attributes["user_agent.original"] == "synthetic-agent"
