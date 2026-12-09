"""WSGI middleware for synchronous apps such as Flask and Django.

Wrap your WSGI application::

    from encore.server import wsgi

    app = wsgi.Middleware(flask_app)

For each request, the middleware:

- Extracts incoming Request Context fields (see ``encore.reqctx``) so handlers
  can read them and ``encore.clients`` clients propagate them downstream.
- When ``tracing=True`` (the default), continues the incoming trace with a
  ``SERVER`` span recorded through Encore's tracer provider without modifying
  global OpenTelemetry providers.

Without a deployed route, the span is named after the HTTP method alone.

Coexists with OpenTelemetry's own WSGI middleware: when wrapped inside it, the
outer middleware owns the request span and Encore only attaches Request Context
fields; when wrapped outside it, Encore records the ``SERVER`` span and the
inner middleware records a child span beneath it.
"""

from __future__ import annotations

from typing import Any, Callable, Iterable, Iterator, List, Optional, Tuple

from opentelemetry import context as context_api
from opentelemetry import trace

from . import _tracing

Environ = dict
StartResponse = Callable[..., Any]
WSGIApp = Callable[[Environ, StartResponse], Iterable[bytes]]

__all__ = ["Middleware"]


def _headers(environ: Environ) -> List[Tuple[str, str]]:
    """Extract lowercase HTTP headers from WSGI ``environ`` keys."""
    out = [
        (key[5:].replace("_", "-").lower(), str(value))
        for key, value in environ.items()
        if key.startswith("HTTP_")
    ]
    for key, name in (
        ("CONTENT_TYPE", "content-type"),
        ("CONTENT_LENGTH", "content-length"),
    ):
        if environ.get(key):
            out.append((name, str(environ[key])))
    return out


class Middleware:
    """WSGI middleware that attaches Request Context and records request spans."""

    def __init__(self, app: WSGIApp, *, tracing: bool = True) -> None:
        """Wrap a WSGI application.

        Args:
            app: The WSGI application to wrap.
            tracing: Whether to record a ``SERVER`` span for each request using
                Encore's tracer provider (leaving global providers unchanged).
        """
        self.app = app
        self.tracing = tracing

    def __call__(
        self, environ: Environ, start_response: StartResponse
    ) -> Iterable[bytes]:
        """Handle a single WSGI request."""
        # A header spelled with ``_`` for ``-`` has the same environ key as
        # Encore's, which this cannot tell apart. Encore's gateways remove
        # every such spelling of an ``x-encore-`` header, so what is here under
        # one is Encore's.
        headers = _headers(environ)
        if not self.tracing or _tracing.has_active_span():
            return _run(
                self.app, environ, start_response, _tracing.fields_context(headers)
            )

        ctx = _tracing.incoming_context(headers)
        method = str(environ.get("REQUEST_METHOD", "GET"))
        host, port = _tracing.split_host(environ.get("HTTP_HOST"))
        if host is None:
            host = environ.get("SERVER_NAME")
            server_port = str(environ.get("SERVER_PORT", ""))
            port = int(server_port) if server_port.isdigit() else None
        protocol = str(environ.get("SERVER_PROTOCOL", ""))
        # These server extensions preserve the original escaped request target.
        target = environ.get("RAW_URI") or environ.get("REQUEST_URI")
        raw_path, _, raw_query = (
            target.partition("?") if isinstance(target, str) else (None, "", None)
        )
        agent = environ.get("HTTP_USER_AGENT")
        route, safe_path, query, agent = _tracing.trace_metadata(
            method, raw_path, raw_query, agent if isinstance(agent, str) else None
        )
        span = _tracing.start_request_span(
            ctx,
            method=method,
            path=safe_path,
            route=route,
            query=query,
            user_agent=agent,
            scheme=str(environ.get("wsgi.url_scheme", "http")),
            host=host,
            port=port,
            protocol_version=protocol.partition("/")[2] or None,
            client_address=environ.get("REMOTE_ADDR"),
        )
        ctx = trace.set_span_in_context(span, ctx)

        # Rewrite trace headers so inner OpenTelemetry middleware starts child
        # spans rather than siblings of this request span.
        inner = {
            k: v
            for k, v in environ.items()
            if k not in ("HTTP_TRACEPARENT", "HTTP_TRACESTATE")
        }
        for name, value in _tracing.trace_headers(ctx).items():
            inner["HTTP_" + name.upper().replace("-", "_")] = value

        status: List[int] = []

        def start(status_line: str, response_headers: Any, exc_info: Any = None) -> Any:
            code = status_line.split(" ", 1)[0]
            if code.isdigit():
                status[:] = [int(code)]
            if exc_info is None:
                return start_response(status_line, response_headers)
            return start_response(status_line, response_headers, exc_info)

        def finish(error: Optional[BaseException]) -> None:
            _tracing.finish_request_span(
                span,
                status=status[0] if status else None,
                error=error,
            )

        return _run(self.app, inner, start, ctx, finish)


def _run(
    app: WSGIApp,
    environ: Environ,
    start_response: StartResponse,
    ctx: context_api.Context,
    finish: Optional[Callable[[Optional[BaseException]], None]] = None,
) -> Iterable[bytes]:
    """Invoke ``app`` inside ``ctx`` and keep ``ctx`` active while iterating the response body."""
    token = context_api.attach(ctx)
    try:
        result = app(environ, start_response)
    except Exception as error:
        if finish is not None:
            finish(error)
        raise
    finally:
        context_api.detach(token)
    return _Body(result, ctx, finish)


class _Body:
    """Wrapper that iterates and closes a WSGI response inside its request context."""

    def __init__(
        self,
        result: Iterable[bytes],
        ctx: context_api.Context,
        finish: Optional[Callable[[Optional[BaseException]], None]],
    ) -> None:
        self._result = result
        self._iter: Optional[Iterator[bytes]] = None
        self._ctx = ctx
        self._finish = finish
        self._error: Optional[BaseException] = None

    def __iter__(self) -> Iterator[bytes]:
        return self

    def __next__(self) -> bytes:
        token = context_api.attach(self._ctx)
        try:
            if self._iter is None:
                self._iter = iter(self._result)
            return next(self._iter)
        except StopIteration:
            raise
        except Exception as error:
            self._error = error
            raise
        finally:
            context_api.detach(token)

    def close(self) -> None:
        token = context_api.attach(self._ctx)
        try:
            close = getattr(self._result, "close", None)
            if close is not None:
                close()
        finally:
            context_api.detach(token)
            finish, self._finish = self._finish, None
            if finish is not None:
                finish(self._error)
