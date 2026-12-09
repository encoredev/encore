"""``encore.clients`` adapter for ``httpx``.

Re-exports ``encore.clients`` so it can be used as a drop-in import::

    from encore.clients import httpx as clients

    billing = clients.service_client("billing")

    async def invoices():
        response = await billing.get("/invoices")
        return response.json()

Clients automatically propagate Request Context to the app's services (and
never to external hosts). To add the same behavior to your own ``httpx``
client, pass Encore's transport::

    client = httpx.AsyncClient(transport=clients.AsyncTransport())

Encore-created clients keep HTTP Digest authentication replays within one
client span. Standalone transports do not see the surrounding authentication
flow and trace each send separately.

Requires ``httpx``: ``pip install 'encore-dev[httpx]'``.
"""

from __future__ import annotations

import asyncio
import threading
import weakref
from contextlib import contextmanager
from contextvars import ContextVar
from types import TracebackType
from typing import Any, AsyncGenerator, Callable, Iterator, Optional

try:
    import httpx
except ImportError as error:  # pragma: no cover - exercised without httpx installed
    raise ImportError(
        "encore.clients.httpx requires httpx: pip install 'encore-dev[httpx]'"
    ) from error

from opentelemetry.trace import Span

from ..internal import testscope
from ..internal.clients import _step
from .. import env
from . import (
    CLIENT_DEFAULT,
    CallError,
    ClientDefault,
    GraphQLRequestError,
    Headers,
    ResponseInfo,
    _propagate,
    unless_not_found,
)

__all__ = [
    "CLIENT_DEFAULT",
    "CallError",
    "ClientDefault",
    "GraphQLRequestError",
    "Headers",
    "ResponseInfo",
    "unless_not_found",
    "service_client",
    "sync_service_client",
    "Transport",
    "AsyncTransport",
]


_TRACE = "encore.injected_trace"


class _AuthReplay:
    def __init__(self, request: httpx.Request) -> None:
        self.request = request
        self.url = request.url
        self.span: Optional[Span] = None


_replay: ContextVar[Optional[_AuthReplay]] = ContextVar(
    "encore_httpx_auth_replay", default=None
)


@contextmanager
def _auth_exchange(request: httpx.Request, auth: httpx.Auth) -> Iterator[None]:
    replay = _AuthReplay(request) if isinstance(auth, httpx.DigestAuth) else None
    token = _replay.set(replay)
    try:
        yield
    finally:
        _replay.reset(token)
        if replay is not None and replay.span is not None:
            span, replay.span = replay.span, None
            _propagate.finish_http(span, 401)


class _Client(httpx.Client):
    def _send_handling_auth(
        self,
        request: httpx.Request,
        auth: httpx.Auth,
        follow_redirects: bool,
        history: list[httpx.Response],
    ) -> httpx.Response:
        # Enclose auth replays, but not HTTPX's read of the final response body.
        with _auth_exchange(request, auth):
            return super()._send_handling_auth(request, auth, follow_redirects, history)


class _AsyncClient(httpx.AsyncClient):
    async def _send_handling_auth(
        self,
        request: httpx.Request,
        auth: httpx.Auth,
        follow_redirects: bool,
        history: list[httpx.Response],
    ) -> httpx.Response:
        with _auth_exchange(request, auth):
            return await super()._send_handling_auth(
                request, auth, follow_redirects, history
            )


@contextmanager
def _send(request: httpx.Request) -> Iterator[Callable[[int, bool], None]]:
    replay = _replay.get()
    if replay is not None and (
        replay.request is not request or replay.url != request.url
    ):
        replay = None
    span = None
    headers = request.headers
    previous = request.extensions.pop(_TRACE, None)
    inherited = None
    if previous is not None and headers.get("traceparent") == previous[1]:
        if previous[0]() is request:
            if replay is not None and replay.span is not None:
                span, replay.span = replay.span, None
                inherited = previous[1]
            else:
                _propagate.clear_trace(headers, previous[1])
        else:
            # Keep propagation on redirects, but track it for resends of this hop.
            inherited = previous[1]
    explicit = "traceparent" in headers

    def finish(span: Span, status: Optional[int], *, failed: bool) -> None:
        if replay is not None and status == 401:
            replay.span = span
        else:
            _propagate.finish_http(span, status, failed=failed)

    with _propagate.http_request(
        str(request.url), headers, request.method, span=span, finish=finish
    ) as received:
        injected = inherited if explicit else headers.get("traceparent")

        def record(code: int, redirect: bool) -> None:
            nonlocal injected
            owned = injected is not None and headers.get("traceparent") == injected
            received(code, redirect)
            if owned:
                injected = headers.get("traceparent")

        try:
            yield record
        finally:
            if injected is not None:
                request.extensions[_TRACE] = (weakref.ref(request), injected)


class Transport(httpx.BaseTransport):
    """Synchronous ``httpx`` transport that propagates Request Context to app services."""

    def __init__(self, base: Optional[httpx.BaseTransport] = None) -> None:
        """Wrap ``base``, or a default ``httpx.HTTPTransport`` if ``None``."""
        self._base = base if base is not None else httpx.HTTPTransport()

    def handle_request(self, request: httpx.Request) -> httpx.Response:
        """Send ``request`` through the wrapped transport with Request Context headers."""
        with _send(request) as received:
            response = self._base.handle_request(request)
            received(response.status_code, response.has_redirect_location)
            return response

    def __enter__(self) -> Transport:
        """Enter the wrapped transport's context manager."""
        self._base.__enter__()
        return self

    def __exit__(
        self,
        exc_type: Optional[type[BaseException]] = None,
        exc_value: Optional[BaseException] = None,
        traceback: Optional[TracebackType] = None,
    ) -> None:
        """Exit the wrapped transport's context manager."""
        self._base.__exit__(exc_type, exc_value, traceback)

    def close(self) -> None:
        """Close the wrapped transport."""
        self._base.close()


class AsyncTransport(httpx.AsyncBaseTransport):
    """Async ``httpx`` transport that propagates Request Context to app services.

    When no ``base`` transport is supplied, maintains a separate default
    ``httpx.AsyncHTTPTransport`` per event loop so module-level clients can be
    safely reused across multiple event loops (such as in tests and fixtures).
    Each per-loop transport closes automatically when its event loop shuts down.
    """

    def __init__(self, base: Optional[httpx.AsyncBaseTransport] = None) -> None:
        """Wrap ``base``, or a per-loop ``httpx.AsyncHTTPTransport`` if ``None``."""
        self._base = base
        # Per-loop transports and the async generators that close them on loop shutdown.
        self._own: weakref.WeakKeyDictionary[
            asyncio.AbstractEventLoop,
            tuple[httpx.AsyncBaseTransport, AsyncGenerator[None, None]],
        ] = weakref.WeakKeyDictionary()
        # Reentrant because closing stale loops re-acquires this lock.
        self._lock = threading.RLock()

    def _transport(self) -> httpx.AsyncBaseTransport:
        """Return the wrapped transport or the active event loop's default transport."""
        if self._base is not None:
            return self._base
        loop = asyncio.get_running_loop()
        with self._lock:
            held = self._own.get(loop)
            if held is not None:
                return held[0]
            self._forget_closed_loops()
            own = httpx.AsyncHTTPTransport()
            closer = self._close_with_loop(loop, own)
            _step(closer.asend(None))
            self._own[loop] = (own, closer)
        return own

    async def _close_with_loop(
        self, loop: asyncio.AbstractEventLoop, own: httpx.AsyncBaseTransport
    ) -> AsyncGenerator[None, None]:
        """Keep ``own`` open until ``loop`` shuts down async generators, then close it."""
        try:
            yield
        finally:
            with self._lock:
                if self._own.get(loop, (None,))[0] is own:
                    del self._own[loop]
            if not loop.is_closed():
                await own.aclose()

    def _forget_closed_loops(self) -> None:
        """Discard transports belonging to loops that closed without shutting down asyncgens."""
        for loop in [loop for loop in self._own if loop.is_closed()]:
            _, closer = self._own.pop(loop)
            _step(closer.aclose())

    async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
        """Send ``request`` through the wrapped transport with Request Context headers."""
        with _send(request) as received:
            response = await self._transport().handle_async_request(request)
            received(response.status_code, response.has_redirect_location)
            return response

    async def __aenter__(self) -> AsyncTransport:
        """Enter the wrapped transport's async context manager."""
        await self._transport().__aenter__()
        return self

    async def __aexit__(
        self,
        exc_type: Optional[type[BaseException]] = None,
        exc_value: Optional[BaseException] = None,
        traceback: Optional[TracebackType] = None,
    ) -> None:
        """Exit the wrapped transport's async context manager."""
        await self._transport().__aexit__(exc_type, exc_value, traceback)

    async def aclose(self) -> None:
        """Close the wrapped transport (or the current event loop's default transport)."""
        if self._base is not None:
            await self._base.aclose()
            return
        # Avoid creating a new transport if the loop's transport was already closed.
        held = self._own.get(asyncio.get_running_loop())
        if held is not None:
            await held[0].aclose()


def _patient(kwargs: dict[str, Any]) -> None:
    """Default ``timeout=None`` in system tests so cold-starting services don't hit httpx's 5s timeout."""
    if "timeout" not in kwargs and testscope.testing() and testscope.system():
        kwargs["timeout"] = None


def sync_service_client(name: str, **kwargs: Any) -> httpx.Client:
    """Return a synchronous ``httpx.Client`` configured for calling the service ``name``.

    Relative URLs resolve against the service's URL (for example,
    ``sync_service_client("billing").get("/invoices")``). Like :func:`encore.env.service`,
    ``name`` must be a string literal called directly inside a service so
    Encore's static analyzer can detect the service dependency.

    Args:
        name: The name of the target service.
        **kwargs: Forwarded to ``httpx.Client``. Any caller-supplied
            ``transport`` is wrapped rather than replaced. In system tests,
            ``timeout`` defaults to ``None`` when omitted.

    Raises:
        RuntimeError: If this process has no URL for the service ``name``.
    """
    transport = Transport(kwargs.pop("transport", None))
    base = env.service(name).url
    _patient(kwargs)
    return _Client(base_url=base, transport=transport, **kwargs)


def service_client(name: str, **kwargs: Any) -> httpx.AsyncClient:
    """Return an ``httpx.AsyncClient`` configured for calling the service ``name``.

    Relative URLs resolve against the service's URL (for example,
    ``await service_client("billing").get("/invoices")``). Use ``sync_service_client`` for a
    synchronous ``httpx.Client``. Like :func:`encore.env.service`, ``name`` must be a
    string literal called directly inside a service so Encore's static analyzer
    can detect the service dependency.

    Args:
        name: The name of the target service.
        **kwargs: Forwarded to ``httpx.AsyncClient``. Any caller-supplied
            ``transport`` is wrapped rather than replaced. In system tests,
            ``timeout`` defaults to ``None`` when omitted so calls waiting on
            service startup do not hit httpx's 5-second default.

    Raises:
        RuntimeError: If this process has no URL for the service ``name``.
    """
    transport = AsyncTransport(kwargs.pop("transport", None))
    base = env.service(name).url
    _patient(kwargs)
    return _AsyncClient(base_url=base, transport=transport, **kwargs)
