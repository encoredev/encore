"""gRPC call runtime for Encore's generated service clients.

Internal to generated client code: application code should import client error
types from [encore.clients]. This API may change alongside the client
generator.

Calls use the gRPC protocol via ``connectrpc`` over the shared HTTP/2 client
from [encore.internal.clients.pyqwest_client], with ``protobuf-py`` messages.
``connectrpc`` errors are converted to [CallError] while preserving status
codes:

- Timeouts are sent via ``grpc-timeout`` and enforced per network read; messages
  already buffered in a read are still yielded, and the next read fails with
  ``DEADLINE_EXCEEDED``.
- Cancelling the calling task fails the call with ``CANCELED``, which can be
  caught with ``except CallError``.
- An exception raised while iterating a client request stream fails the call
  with ``UNAVAILABLE``, with the original exception chained as ``__cause__``.
"""

from __future__ import annotations

import math
import re
import sys
from collections.abc import AsyncIterable, AsyncIterator, Callable, Mapping
from contextlib import aclosing, asynccontextmanager, suppress
from contextvars import ContextVar
from typing import TYPE_CHECKING, Any, Optional, TypeVar, cast
from urllib.parse import urlsplit

from connectrpc.client import ConnectClient, ResponseMetadata
from connectrpc.code import Code
from connectrpc.errors import ConnectError
from connectrpc.protocol import ProtocolType
from opentelemetry.trace import Span, StatusCode
from protobuf.wkt import Any as AnyMessage

from ..errs import ErrCode
from ..clients import CallError, ResponseInfo, _propagate
from . import clients

if TYPE_CHECKING:
    from collections.abc import MutableMapping

    import pyqwest
    from connectrpc.errors import ErrorDetail
    from connectrpc.method import MethodInfo
    from protobuf import Message, Registry

if sys.version_info < (3, 11):  # pragma: no cover
    raise ImportError("Encore's generated gRPC clients require Python 3.11 or newer")

__all__ = ["Call", "connect_client"]

_T = TypeVar("_T")


def connect_client(
    base_url: str, http_client: Optional[pyqwest.Client] = None
) -> ConnectClient:
    """Return a ``ConnectClient`` configured for gRPC calls to ``base_url``.

    Uses ``http_client`` if provided, or the SDK's shared HTTP/2 client.
    Requests are sent uncompressed (matching ``grpc-go`` and ``tonic``), while
    responses may be gzip-compressed. Registers an exit hook so pyqwest's
    threads exit Python cleanly on shutdown.
    """
    clients.leave_python_at_exit()
    return ConnectClient(
        base_url,
        protocol=ProtocolType.GRPC,
        send_compression=None,
        # Connect's gRPC protocol uses only the stream() hook of the HTTP client.
        http_client=http_client
        if http_client is not None
        else cast("pyqwest.Client", _GrpcTransport(clients.pyqwest_client())),
    )


# The generated gRPC path ends in a protobuf service and method, not request data.
_RPC = re.compile(
    r"[A-Za-z_][A-Za-z_0-9]*(?:\.[A-Za-z_][A-Za-z_0-9]*)*/[A-Za-z_][A-Za-z_0-9]*"
)
_GRPC_CODES = {str(code): code for code in range(17)}


class _SingleResponseTrace:
    def __init__(self) -> None:
        self.claimed = False
        self.span: Optional[Span] = None


_single_trace: ContextVar[Optional[_SingleResponseTrace]] = ContextVar(
    "encore_grpc_single_response", default=None
)


class _GrpcTransport:
    def __init__(self, base: pyqwest.Client) -> None:
        self._base = base

    @asynccontextmanager
    async def stream(
        self, method: str, url: str, *, headers: pyqwest.Headers, content: Any
    ) -> AsyncIterator[pyqwest.Response]:
        """Trace through RPC response consumption, including trailers and cancellation."""
        single = _single_trace.get()
        if single is not None:
            if single.claimed:
                single = None
            else:
                single.claimed = True
        carrier = cast("MutableMapping[str, str]", headers)
        span = None
        if _propagate.is_service(url):
            parts = urlsplit(url)
            path = parts.path.rsplit("/", 2)
            if (
                not (parts.query or parts.fragment)
                and len(path) == 3
                and max(map(len, path[1:])) <= 128
            ):
                name = "/".join(path[-2:])
                if _RPC.fullmatch(name):
                    span = _propagate.client_span(url, carrier, name, None)
        try:
            async with self._base.stream(
                method, url, headers=headers, content=content
            ) as response:
                observed = (
                    _GrpcResponse(response)
                    if span is not None and "grpc-status" in response.headers
                    else None
                )
                try:
                    yield cast("pyqwest.Response", observed) if observed else response
                finally:
                    if span is not None:
                        status = _grpc_status(
                            response,
                            trailers_only=observed is not None and observed.empty,
                        )
                        if status is not None:
                            span.set_attribute("encore.grpc.status_code", status)
                            if status:
                                span.set_status(StatusCode.ERROR)
        except BaseException:
            if span is not None:
                span.set_status(StatusCode.ERROR)
            raise
        else:
            # Clean transport EOF can still fail single-response validation.
            if single is not None:
                single.span, span = span, None
        finally:
            if span is not None:
                span.end()


class _GrpcResponse:
    def __init__(self, response: pyqwest.Response) -> None:
        self._response = response
        self.empty = False

    def __getattr__(self, name: str) -> Any:
        return getattr(self._response, name)

    @property
    async def content(self) -> AsyncIterator[Any]:
        """Detect an empty, fully consumed body without reading ahead."""
        seen = False
        async for chunk in self._response.content:
            seen = True
            yield chunk
        self.empty = not seen


def _grpc_status(response: pyqwest.Response, *, trailers_only: bool) -> Optional[int]:
    """Report canonical wire status, not HTTP mappings or local failures."""
    content_type = response.headers.get("content-type", "").split(";", 1)[0].strip()
    if response.status != 200 or not (
        content_type == "application/grpc"
        or content_type.startswith("application/grpc+")
    ):
        return None
    metadata = response.trailers
    if not metadata and trailers_only:
        metadata = response.headers
    statuses = [value for key, value in metadata.items() if key == "grpc-status"]
    if len(statuses) == 1:
        return _GRPC_CODES.get(statuses[0])
    return None


class Call:
    """Per-call gRPC configuration (client resolver, timeout, headers, and type registry)."""

    def __init__(
        self,
        connect: Callable[[], ConnectClient],
        timeout: Optional[float],
        headers: Mapping[str, str],
        registry: Registry,
        response_info: Optional[ResponseInfo] = None,
    ) -> None:
        """Initialize call settings.

        Args:
            connect: Zero-argument callable returning the ``ConnectClient``
                when the call starts (raises if the client is closed or the
                service is unknown).
            timeout: Optional call timeout in seconds (``None`` for no limit);
                rounded up to whole milliseconds for ``connectrpc``.
            headers: Outgoing request headers with lowercase names.
            registry: Protobuf type registry used to decode error details.
            response_info: Optional ``ResponseInfo`` populated with response
                status, headers, and trailers.
        """
        self._connect = connect
        self._response_info = response_info
        if self._response_info is not None:
            self._response_info._reset()
        self._timeout_ms = None if timeout is None else math.ceil(timeout * 1000)
        self._headers = headers
        self._registry = registry

    def _sync_meta(self, meta: ResponseMetadata) -> None:
        info = self._response_info
        if info is None:
            return
        if meta.http_status is not None:
            info._set_headers(meta.http_status, meta.headers.allitems())
        if meta.trailers:
            info._set_trailers(meta.trailers.allitems())

    async def unary(self, method: MethodInfo[Any, _T], request: Any) -> _T:
        """Invoke a unary gRPC method with ``request``."""
        if self._response_info is not None:
            self._response_info._reset()
        connect = self._connect()
        with ResponseMetadata() as meta:
            try:
                return await _single_response(
                    connect.execute_server_stream(
                        request=request,
                        method=method,
                        headers=self._headers,
                        timeout_ms=self._timeout_ms,
                    )
                )
            except ConnectError as error:
                raise _call_error(error, self._registry) from _cause(error)
            finally:
                self._sync_meta(meta)

    async def client_stream(
        self, method: MethodInfo[Any, _T], requests: AsyncIterable[Any]
    ) -> _T:
        """Invoke a client-streaming gRPC method with ``requests``."""
        if self._response_info is not None:
            self._response_info._reset()
        connect = self._connect()
        with ResponseMetadata() as meta:
            try:
                return await _single_response(
                    connect.execute_bidi_stream(
                        request=requests.__aiter__(),
                        method=method,
                        headers=self._headers,
                        timeout_ms=self._timeout_ms,
                    )
                )
            except ConnectError as error:
                raise _call_error(error, self._registry) from _cause(error)
            finally:
                self._sync_meta(meta)

    async def server_stream(
        self, method: MethodInfo[Any, _T], request: Any
    ) -> AsyncIterator[_T]:
        """Invoke a server-streaming gRPC method with ``request``."""
        if self._response_info is not None:
            self._response_info._reset()
        connect = self._connect()
        with ResponseMetadata() as meta:
            stream = connect.execute_server_stream(
                request=request,
                method=method,
                headers=self._headers,
                timeout_ms=self._timeout_ms,
            )
            async with aclosing(self._responses(stream, meta)) as responses:
                async for response in responses:
                    yield response

    async def bidi_stream(
        self, method: MethodInfo[Any, _T], requests: AsyncIterable[Any]
    ) -> AsyncIterator[_T]:
        """Invoke a bidirectional-streaming gRPC method with ``requests``."""
        if self._response_info is not None:
            self._response_info._reset()
        connect = self._connect()
        with ResponseMetadata() as meta:
            stream = connect.execute_bidi_stream(
                request=requests.__aiter__(),
                method=method,
                headers=self._headers,
                timeout_ms=self._timeout_ms,
            )
            async with aclosing(self._responses(stream, meta)) as responses:
                async for response in responses:
                    yield response

    async def _responses(
        self, stream: AsyncIterator[_T], meta: ResponseMetadata
    ) -> AsyncIterator[_T]:
        """Yield responses from ``stream``, translating ``ConnectError`` into ``CallError``."""
        try:
            while True:
                try:
                    response = await stream.__anext__()
                except StopAsyncIteration:
                    self._sync_meta(meta)
                    return
                except ConnectError as error:
                    self._sync_meta(meta)
                    raise _call_error(error, self._registry) from _cause(error)
                self._sync_meta(meta)
                yield response
        finally:
            self._sync_meta(meta)
            # Close promptly if the caller stops iterating early so the HTTP/2 stream ends.
            aclose = getattr(stream, "aclose", None)
            if aclose is not None:
                await aclose()


async def _single_response(stream: AsyncIterator[_T]) -> _T:
    """Consume one response, closing the stream before rejecting extra messages."""
    single = _SingleResponseTrace()
    token = _single_trace.set(single)
    try:
        # connectrpc 0.13 leaves its gRPC response generator open on extra messages.
        result = None
        async for message in stream:
            if result is not None:
                if close := getattr(stream, "aclose", None):
                    # Cleanup errors must not replace the cardinality error.
                    with suppress(Exception):
                        await close()
                raise ConnectError(
                    Code.UNIMPLEMENTED, "unary response has multiple messages"
                )
            result = message
        if result is None:
            if single.span is not None:
                single.span.set_status(StatusCode.ERROR)
            raise ConnectError(Code.UNIMPLEMENTED, "unary response has zero messages")
        return result
    finally:
        _single_trace.reset(token)
        if single.span is not None:
            single.span.end()


def _cause(error: ConnectError) -> BaseException:
    """Return the underlying cause of ``error`` (the wrapped exception if client-side, else ``error``)."""
    return error.__cause__ if error.__cause__ is not None else error


def _call_error(error: ConnectError, registry: Registry) -> CallError:
    """Convert a ``ConnectError`` into a ``CallError`` with decoded error details."""
    try:
        code = ErrCode(error.code.value)
    except ValueError:
        code = ErrCode.UNKNOWN
    # A client-side cause means no response was received, so HTTP status is 0.
    status = 0 if error.__cause__ is not None else None
    details = [_detail(detail, registry) for detail in error.details]
    return CallError(code, error.message, status, details=details)


def _detail(detail: ErrorDetail, registry: Registry) -> Message:
    """Decode an error detail using ``registry``, falling back to a raw ``Any`` message."""
    try:
        message = detail.value(registry)
    except Exception:  # noqa: BLE001
        message = None
    if message is not None:
        return message
    name = detail.type_name
    type_url = name if "/" in name else f"type.googleapis.com/{name}"
    return AnyMessage(type_url=type_url, value=detail.message_bytes)
