"""ASGI middleware for apps served outside ``encore.run``.

``encore.run`` provides Request Context propagation and request tracing
automatically. If you serve your ASGI app with another server (such as
Uvicorn), add this middleware instead::

    from encore.server import asgi

    app = FastAPI()
    app.add_middleware(asgi.Middleware)

For each request, the middleware:

- Extracts incoming Request Context fields (see ``encore.reqctx``) so handlers
  can read them and ``encore.clients`` clients propagate them downstream.
- When ``tracing=True`` (the default), continues the incoming trace with a
  ``SERVER`` span named after the deployed route when available, recorded
  through Encore's tracer provider. FastAPI's own request spans are turned
  off for the request, as under ``encore.run``, so it has one server span;
  pass ``tracing=False`` to leave the request's spans to FastAPI.

The middleware registers no OpenTelemetry global; ``encore.start()`` registers
Encore's tracer provider as the global one and adds Request Context extraction
to the global propagator.

Coexists with OpenTelemetry's own ASGI middleware (such as
``FastAPIInstrumentor``): when wrapped inside it, the outer middleware owns the
request span and Encore only attaches Request Context fields; when wrapped
outside it, Encore records the ``SERVER`` span and the inner middleware records
a child span beneath it.
"""

from __future__ import annotations

from typing import Any, Awaitable, Callable, MutableMapping, Optional

from opentelemetry import context as context_api
from opentelemetry import trace

from . import _tracing

Scope = MutableMapping[str, Any]
Message = MutableMapping[str, Any]
Receive = Callable[[], Awaitable[Message]]
Send = Callable[[Message], Awaitable[None]]
ASGIApp = Callable[[Scope, Receive, Send], Awaitable[None]]

__all__ = ["Middleware"]


class Middleware:
    """ASGI middleware that attaches Request Context and records request spans."""

    def __init__(self, app: ASGIApp, *, tracing: bool = True) -> None:
        """Wrap an ASGI application.

        Args:
            app: The ASGI application to wrap.
            tracing: Whether to record a ``SERVER`` span for each HTTP request
                using Encore's tracer provider.
        """
        self.app = app
        self.tracing = tracing

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        """Handle an ASGI connection."""
        kind = scope.get("type")
        if kind not in ("http", "websocket"):
            await self.app(scope, receive, send)
            return
        headers = scope.get("headers") or []

        if not self.tracing or _tracing.has_active_span():
            token = context_api.attach(_tracing.fields_context(headers))
            try:
                await self.app(scope, receive, send)
            finally:
                context_api.detach(token)
            return

        ctx = _tracing.incoming_context(headers)
        if kind == "websocket":
            # Propagate the incoming trace context without creating a connection-long span.
            token = context_api.attach(ctx)
            try:
                await self.app(scope, receive, send)
            finally:
                context_api.detach(token)
            return

        await self._traced(scope, receive, send, ctx)

    async def _traced(
        self, scope: Scope, receive: Receive, send: Send, ctx: context_api.Context
    ) -> None:
        method = str(scope.get("method", "GET"))
        header = _header_reader(scope)
        host, port = _tracing.split_host(header("host"))
        server = scope.get("server")
        if host is None and server:
            host, port = server[0], server[1]
        client = scope.get("client")
        route, safe_path, query, agent = _tracing.trace_metadata(
            method,
            scope.get("raw_path"),
            scope.get("query_string"),
            header("user-agent"),
        )
        span = _tracing.start_request_span(
            ctx,
            method=method,
            path=safe_path,
            route=route,
            query=query,
            user_agent=agent,
            scheme=str(scope.get("scheme", "http")),
            host=host,
            port=port,
            protocol_version=scope.get("http_version"),
            client_address=client[0] if client else None,
        )
        ctx = trace.set_span_in_context(span, ctx)

        # Rewrite trace headers so inner OpenTelemetry middleware starts child
        # spans rather than siblings of this request span.
        inner = dict(scope)
        traced = _tracing.trace_headers(ctx)
        inner["headers"] = [
            (k, v)
            for k, v in scope.get("headers") or []
            if bytes(k).lower() not in (b"traceparent", b"tracestate")
        ] + [(k.encode(), v.encode()) for k, v in traced.items()]
        # Tell FastAPI the request's telemetry is handled: with Encore's
        # tracer provider OpenTelemetry's global one, its own spans would
        # otherwise repeat this one, as under ``encore.run``.
        inner["fastapi.telemetry"] = None

        status: Optional[int] = None

        async def send_status(message: Message) -> None:
            nonlocal status
            if message.get("type") == "http.response.start":
                status = int(message.get("status", 200))
            await send(message)

        error: Optional[BaseException] = None
        token = context_api.attach(ctx)
        try:
            await self.app(inner, receive, send_status)
        except Exception as e:
            # Record handler exceptions (ignoring cancellations such as client disconnects).
            error = e
            raise
        finally:
            _tracing.finish_request_span(
                span,
                status=status,
                error=error,
            )
            context_api.detach(token)


def _header_reader(scope: Scope) -> Callable[[str], Optional[str]]:
    headers = scope.get("headers") or []

    def get(name: str) -> Optional[str]:
        key = name.encode()
        for k, v in headers:
            if bytes(k).lower() == key:
                return bytes(v).decode("latin-1")
        return None

    return get
