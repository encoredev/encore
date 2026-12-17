"""Clients for calling the app's services, and generated client error types.

To call another service manually, import the adapter for your HTTP client
library. Each adapter re-exports this module and provides ``service_client(service)``,
returning a client configured with the service's base URL and automatic
Request Context propagation::

    from encore.clients import httpx as clients

    billing = clients.service_client("billing")
    response = await billing.get("/invoices")

Available adapters: ``encore.clients.httpx``, ``encore.clients.requests``,
``encore.clients.aiohttp``, and ``encore.clients.niquests``. Install the
matching extra first (for example, ``pip install 'encore-dev[httpx]'``). To
look up a service's base URL instead, use :func:`encore.env.service`.

Under ``encore test``, other services are not running. Base URLs are still
available so module-level clients can be constructed normally, but calls fail
with ``501 Not Implemented`` identifying the service and path—mock the client
in unit tests instead.

Generated clients
-----------------

When a service lists another service under ``clients`` in
``encore.service.json``, Encore generates typed clients under
``encore_gen.clients.<service>`` (one module per declared API). Operations are
exposed as module-level async functions::

    from encore_gen.clients import catalog

    product = await catalog.openapi.get_product("xyz")

Failed calls raise [CallError] regardless of the underlying API protocol::

    from encore.errs import ErrCode
    from encore.clients import CallError

    try:
        product = await catalog.openapi.get_product("xyz")
    except CallError as error:
        if error.code is not ErrCode.NOT_FOUND:
            raise
        product = None

Use [unless_not_found] as a shorthand when a missing resource should return
``None``::

    product = await unless_not_found(catalog.openapi.get_product("xyz"))

Every call accepts per-call ``timeout`` (in seconds) and ``headers`` overrides::

    product = await catalog.openapi.get_product("xyz", timeout=2.0)

Generated clients share connection pools managed by the SDK, so creating a
client with custom defaults is lightweight. Connections bound to an event loop
are closed automatically when the loop shuts down (such as at the end of
``asyncio.run`` or ``encore.run``). OpenAPI and GraphQL clients require
``httpx`` (``pip install 'encore-dev[httpx]'``); gRPC clients require
``connectrpc`` and ``protobuf-py`` (``pip install 'encore-dev[grpc]'``).

Outbound tracing
----------------

The SDK creates a caller-side OpenTelemetry ``CLIENT`` span only for a
known service origin, with a valid sampled parent and no explicit
``traceparent`` on the outgoing request. The adapter sends the child context;
otherwise it preserves explicit trace headers and can still propagate the
parent without creating a span. It never starts a root span for these calls.

Generated OpenAPI and GraphQL clients, the ``httpx`` transports, the
``requests`` adapter, and Encore-created ``aiohttp`` sessions normally trace
through response headers or a send failure. Custom ``aiohttp`` ``raise_for_status``
callbacks run before completion, so their body reads can be part of the span.
HTTP instrumentation skips gRPC, WebSocket upgrades, and external calls.
Standalone ``aiohttp`` middleware and the ``niquests`` adapter only propagate
context. The SDK uses the origin to decide whether to trace or propagate;
it does not infer a destination service for spans.

Generated gRPC clients with the default transport instead trace through RPC
completion, failure, cancellation, or explicit stream closure. When you stop
reading a stream early, use ``aclose()`` or ``contextlib.aclosing()`` to close
it promptly. The span records ``encore.grpc.status_code`` for a valid wire
``grpc-status`` from trailers, or from initial metadata on a trailers-only
response. Local failures without a wire status omit the attribute. Caller-supplied gRPC HTTP
clients own their instrumentation.
"""

from __future__ import annotations

from collections.abc import Iterable, Iterator, Mapping
from typing import Any, Awaitable, Optional, TypeVar

from ..errs import ErrCode

__all__ = [
    "CLIENT_DEFAULT",
    "CallError",
    "ClientDefault",
    "GraphQLRequestError",
    "Headers",
    "ResponseInfo",
    "unless_not_found",
]

_T = TypeVar("_T")


class ClientDefault:
    """Sentinel type for [CLIENT_DEFAULT]."""

    def __repr__(self) -> str:
        """Return ``'CLIENT_DEFAULT'``."""
        return "CLIENT_DEFAULT"


#: Sentinel meaning "use the client's default timeout" (``None`` disables the timeout).
CLIENT_DEFAULT = ClientDefault()


class Headers(Mapping[str, str]):
    """Case-insensitive multi-value HTTP/gRPC response headers or trailers."""

    def __init__(self, items: Iterable[tuple[str, str]] = ()) -> None:
        """Initialize ``Headers`` from an iterable of ``(name, value)`` pairs."""
        self._items: list[tuple[str, str]] = [(str(k), str(v)) for k, v in items]
        self._by_name: Optional[dict[str, list[str]]] = None

    def get_list(self, key: str) -> list[str]:
        """Return all values for header ``key`` (case-insensitive)."""
        target = key.lower()
        if self._by_name is not None:
            values = self._by_name.get(target)
            return values.copy() if values else []
        return [v for k, v in self._items if k.lower() == target]

    def __getitem__(self, key: str) -> str:
        """Return the comma-joined value(s) for header ``key`` (case-insensitive)."""
        values = self.get_list(key)
        if not values:
            raise KeyError(key)
        return ", ".join(values)

    def __iter__(self) -> Iterator[str]:
        """Yield distinct lowercase header names in insertion order."""
        # Mapping.items() and dict(headers) look up every name we yield.
        # Index on iteration so single lookups still need only one scan.
        if self._by_name is None:
            by_name: dict[str, list[str]] = {}
            for name, value in self._items:
                by_name.setdefault(name.lower(), []).append(value)
            self._by_name = by_name
        return iter(self._by_name)

    def __len__(self) -> int:
        """Return the number of distinct case-insensitive header names."""
        if self._by_name is not None:
            return len(self._by_name)
        return len({k.lower() for k, _ in self._items})

    def multi_items(self) -> list[tuple[str, str]]:
        """Return all ``(name, value)`` header pairs, preserving duplicates."""
        return list(self._items)

    def __repr__(self) -> str:
        """Return a developer-readable representation of these headers."""
        return f"Headers({self._items!r})"

    def __eq__(self, other: object) -> bool:
        """Compare header pairs case-insensitively by header name."""
        if isinstance(other, Headers):
            return [(k.lower(), v) for k, v in self._items] == [
                (k.lower(), v) for k, v in other._items
            ]
        return super().__eq__(other)


class ResponseInfo:
    """Response metadata captured from a service call via ``response_info=...``.

    A ``ResponseInfo`` instance is mutated in place for a single call and must
    not be shared concurrently across in-flight calls; create a fresh instance
    per concurrent call.

    Attributes:
        status: HTTP status code of the response, or ``0`` if no response was received.
        headers: Response headers (initial metadata for gRPC calls).
        trailers: Response trailers (trailing metadata for gRPC calls; empty for HTTP/GraphQL calls).
    """

    def __init__(self) -> None:
        """Initialize an empty ``ResponseInfo`` with status ``0``."""
        self.status: int = 0
        self.headers: Headers = Headers()
        self.trailers: Headers = Headers()

    def _reset(self) -> None:
        self.status = 0
        self.headers = Headers()
        self.trailers = Headers()

    def _set_headers(self, status: int, headers: Iterable[tuple[str, str]]) -> None:
        self.status = status
        self.headers = Headers(headers)

    def _set_trailers(self, trailers: Iterable[tuple[str, str]]) -> None:
        self.trailers = Headers(trailers)

    def __repr__(self) -> str:
        """Return a developer-readable representation of this response metadata."""
        return (
            f"ResponseInfo(status={self.status!r}, "
            f"headers={self.headers!r}, trailers={self.trailers!r})"
        )


class CallError(Exception):
    """Raised when a service call fails or receives an error response.

    Attributes:
        code: The Encore error code—from the service's Encore error body or
            gRPC status, ``UNAVAILABLE`` if no response was received,
            ``DEADLINE_EXCEEDED`` if the timeout expired, or mapped from the
            HTTP status code (for example, 404 -> ``NOT_FOUND``). For gRPC
            calls, task cancellation produces ``CANCELED``, and an exception
            from a client request stream produces ``UNAVAILABLE`` with the
            exception chained as ``__cause__``.
        message: Human-readable error message from the service or client.
        status: HTTP status code of the response, or Encore's default HTTP
            status for ``code`` (for gRPC/GraphQL errors). ``0`` when no
            response was received or the call failed before sending.
        details: Decoded protobuf error details attached to a gRPC status
            (falling back to ``protobuf.wkt.Any`` for unknown types). Empty
            for non-gRPC errors.
    """

    def __init__(
        self,
        code: ErrCode,
        message: str,
        status: Optional[int] = None,
        details: Optional[list[Any]] = None,
    ) -> None:
        """Initialize a ``CallError``.

        Args:
            code: The Encore error code.
            message: Human-readable description of the failure.
            status: HTTP status code. Defaults to ``code.http_status``.
            details: Optional list of gRPC error detail messages.
        """
        if not isinstance(code, ErrCode):
            raise TypeError(f"code must be an ErrCode, not {type(code).__name__}")
        super().__init__(f"{code.value}: {message}")
        self.code = code
        self.message = message
        self.status = code.http_status if status is None else status
        self.details: list[Any] = details if details is not None else []


class GraphQLRequestError(CallError):
    """Raised when a GraphQL response contains errors (any partial data is discarded).

    ``code`` is set from the first error's ``extensions.code`` if it matches an
    Encore error code, or ``ErrCode.UNKNOWN`` otherwise.

    Attributes:
        errors: Raw GraphQL error objects from the response (each a dict with
            ``message`` and optionally ``path``, ``locations``, and
            ``extensions``).
    """

    def __init__(
        self,
        code: ErrCode,
        message: str,
        errors: list[dict[str, Any]],
        status: Optional[int] = None,
    ) -> None:
        """Initialize a ``GraphQLRequestError``.

        Args:
            code: The Encore error code.
            message: Human-readable description of the failure.
            errors: Raw GraphQL error dicts returned by the server.
            status: HTTP status code. Defaults to ``code.http_status``.
        """
        super().__init__(code, message, status)
        self.errors = errors


async def unless_not_found(call: Awaitable[_T]) -> Optional[_T]:
    """Await ``call``, returning ``None`` if it raises a ``NOT_FOUND`` [CallError].

    Useful when looking up a resource that may not exist::

        product = await unless_not_found(catalog.openapi.get_product("xyz"))

    Args:
        call: An awaitable service call.

    Returns:
        The result of ``call``, or ``None`` if it failed with
        ``ErrCode.NOT_FOUND``.

    Raises:
        Exception: Re-raises any other error unchanged.
    """
    try:
        return await call
    except CallError as error:
        if error.code is not ErrCode.NOT_FOUND:
            raise
        return None
