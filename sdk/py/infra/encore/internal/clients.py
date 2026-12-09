"""Shared HTTP connections and response helpers for Encore's generated service clients.

Internal to generated client code: application code should construct its own
HTTP clients and import client error types from [encore.clients]. This API
may change alongside the client generator.
"""

from __future__ import annotations

import asyncio
import atexit
import base64
import importlib
import json
import math
import os
import sys
import threading
import time
import weakref
from typing import (
    TYPE_CHECKING,
    Any,
    AsyncGenerator,
    Callable,
    MutableMapping,
    Optional,
    TypeVar,
    cast,
)

from opentelemetry import context as context_api

from .graphql_ws import graphql_subscribe
from ..errs import ErrCode
from ..clients import (
    CLIENT_DEFAULT,
    CallError,
    ClientDefault,
    GraphQLRequestError,
    Headers,
    ResponseInfo,
    _propagate,
)

if TYPE_CHECKING:
    import httpx
    import pyqwest

__all__ = [
    "CLIENT_DEFAULT",
    "CallError",
    "ClientDefault",
    "GraphQLRequestError",
    "Headers",
    "ResponseInfo",
    "decoded",
    "graphql_field",
    "graphql_subscribe",
    "httpx_client",
    "httpx_client_over",
    "json_answer",
    "json_body",
    "param_text",
    "pyqwest_client",
    "query_value",
]

_T = TypeVar("_T")


def param_text(value: Any) -> str:
    """Encode a path, query, or header parameter value as a string.

    Matches the wire encoding used by Encore's other language clients: booleans
    become ``true`` or ``false``, strings and numbers are stringified directly,
    bytes are base64-encoded (matching OpenAPI's byte format), and everything
    else (generated types, lists, dicts) is JSON-encoded.

    Raises:
        CallError: With ``INVALID_ARGUMENT`` if ``value`` cannot be JSON-encoded.
    """
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, float) and not math.isfinite(value):
        # JSON does not allow NaN or Infinity, so reject them consistently with json.dumps.
        raise CallError(
            ErrCode.INVALID_ARGUMENT,
            f"failed to encode parameter: out-of-range float values are not JSON compliant: {value!r}",
            0,
        )
    if isinstance(value, (str, int, float)):
        return str(value)
    if isinstance(value, (bytes, bytearray)):
        return base64.b64encode(value).decode("ascii")
    try:
        return json.dumps(_jsonable(value), allow_nan=False)
    except (TypeError, ValueError) as error:
        raise CallError(
            ErrCode.INVALID_ARGUMENT, f"failed to encode parameter: {error}", 0
        ) from error


def query_value(value: Any) -> str | list[str]:
    """Encode a query parameter value as a string, or a list of strings for sequences."""
    if isinstance(value, (list, tuple)):
        return [param_text(item) for item in value]
    return param_text(value)


def json_body(value: Any) -> bytes:
    """Encode a request body as JSON bytes (including ``None`` as ``null``).

    Raises:
        CallError: With ``INVALID_ARGUMENT`` if ``value`` cannot be JSON-encoded.
    """
    try:
        return json.dumps(_jsonable(value), allow_nan=False).encode()
    except (TypeError, ValueError) as error:
        raise CallError(
            ErrCode.INVALID_ARGUMENT, f"failed to encode request body: {error}", 0
        ) from error


def _jsonable(value: Any) -> Any:
    """Convert ``value`` into JSON-serializable primitives, calling ``to_json()`` on generated types."""
    to_json = getattr(value, "to_json", None)
    if callable(to_json):
        return to_json()
    if isinstance(value, (bytes, bytearray)):
        return base64.b64encode(value).decode("ascii")
    if isinstance(value, (list, tuple)):
        return [_jsonable(item) for item in value]
    if isinstance(value, dict):
        return {key: _jsonable(item) for key, item in value.items()}
    return value


def json_answer(response: httpx.Response) -> Any:
    """Decode a JSON response body, returning ``None`` for an empty body.

    Raises:
        CallError: With ``INTERNAL`` if the body is not valid JSON.
    """
    content = response.content
    if not content.strip():
        return None
    try:
        return json.loads(content)
    except ValueError as error:
        raise CallError(
            ErrCode.INTERNAL, f"failed to decode response: {error}", 0
        ) from error


def decoded(decode: Callable[[], _T]) -> _T:
    """Invoke ``decode()`` to construct generated response types from decoded JSON.

    Raises:
        CallError: With ``INTERNAL`` if the JSON does not match the expected
            API schema (for example, a missing field or unexpected ``null``).
    """
    try:
        return decode()
    except (KeyError, TypeError, ValueError, AttributeError) as error:
        raise CallError(
            ErrCode.INTERNAL,
            f"failed to decode response: {type(error).__name__}: {error}",
            0,
        ) from error


def graphql_field(data: dict[str, Any], name: str, required: bool) -> Any:
    """Return field ``name`` from a GraphQL response ``data`` object.

    Raises:
        CallError: With ``INTERNAL`` if ``required`` is ``True`` and the field
            is missing or ``null``.
    """
    value = data.get(name)
    if value is None and required:
        raise CallError(
            ErrCode.INTERNAL, f"graphql: required field {name!r} is missing or null", 0
        )
    return value


#: Per-event-loop shared httpx client and the async generator that closes it on
#: loop shutdown. Clients hold references to their loop, so entries are removed
#: when the loop shuts down or is later observed closed.
_httpx_clients: weakref.WeakKeyDictionary[
    asyncio.AbstractEventLoop,
    tuple[httpx.AsyncClient, AsyncGenerator[None, None]],
] = weakref.WeakKeyDictionary()
#: Reentrant because closing a stale client's generator re-acquires this lock.
_httpx_lock = threading.RLock()


def httpx_client() -> httpx.AsyncClient:
    """Return the shared ``httpx.AsyncClient`` for the current event loop.

    Used by Encore's generated clients when the caller does not provide a
    custom ``http_client``. Because httpx connections are bound to the event
    loop that created them, one shared client is maintained per loop. It
    propagates the current Request Context on calls to the app's services and
    closes automatically when the loop shuts down (for example, at the end of
    ``asyncio.run`` or ``encore.run``).

    Raises:
        RuntimeError: If no event loop is running in the current thread.
        ImportError: If ``httpx`` is not installed.
    """
    loop = asyncio.get_running_loop()
    with _httpx_lock:
        held = _httpx_clients.get(loop)
        if held is not None:
            return held[0]
        _forget_closed_loops()
        client = _new_httpx_client()
        closer = _close_with_loop(loop, client)
        _step(closer.asend(None))
        _httpx_clients[loop] = (client, closer)
    return client


def httpx_client_over(transport: httpx.AsyncBaseTransport) -> httpx.AsyncClient:
    """Return an ``httpx.AsyncClient`` wrapping ``transport`` with Request Context propagation."""
    from ..clients.httpx import AsyncTransport, _AsyncClient

    return _AsyncClient(transport=AsyncTransport(transport), timeout=None)


def _new_httpx_client() -> httpx.AsyncClient:
    try:
        from ..clients.httpx import AsyncTransport, _AsyncClient
    except ImportError as error:
        raise ImportError(
            "Encore's generated OpenAPI and GraphQL clients require httpx: "
            "pip install 'encore-dev[httpx]'"
        ) from error
    # No default timeout: generated clients pass a per-request timeout.
    return _AsyncClient(transport=AsyncTransport(), timeout=None)


async def _close_with_loop(
    loop: asyncio.AbstractEventLoop, client: httpx.AsyncClient
) -> AsyncGenerator[None, None]:
    """Keep ``client`` open until ``loop`` shuts down async generators, then close it."""
    try:
        yield
    finally:
        with _httpx_lock:
            if _httpx_clients.get(loop, (None,))[0] is client:
                del _httpx_clients[loop]
        # Skip awaiting aclose() if the loop was closed without shutting down asyncgens.
        if not loop.is_closed():
            await client.aclose()


def _forget_closed_loops() -> None:
    """Discard clients belonging to loops that closed without shutting down async generators."""
    for loop in [loop for loop in _httpx_clients if loop.is_closed()]:
        _, closer = _httpx_clients.pop(loop)
        # Close now (does not suspend on a closed loop) so the finalizer does not fail later.
        _step(closer.aclose())


def _step(awaitable: Any) -> None:
    """Advance an async generator step expected to complete without suspending."""
    try:
        awaitable.send(None)
    except StopIteration:
        return
    raise RuntimeError("encore: async generator cleanup step unexpectedly suspended")


_pyqwest_client: Optional[pyqwest.Client] = None
_pyqwest_lock = threading.Lock()

#: Maximum seconds to wait at process exit for foreign threads to leave Python.
_LEAVE_PYTHON = 1.0
_leaves_python_at_exit = False


def leave_python_at_exit() -> None:
    """Register an ``atexit`` hook that waits for pyqwest threads to exit Python.

    pyqwest delivers responses to an event loop from a Rust worker thread via
    ``call_soon_threadsafe``. If interpreter finalization terminates that thread
    while it still holds or re-acquires the GIL, unwinding Rust frames on
    Python < 3.14 aborts the process with SIGABRT.
    """
    global _leaves_python_at_exit
    with _pyqwest_lock:
        if not _leaves_python_at_exit:
            _leaves_python_at_exit = True
            atexit.register(_leave_python, _LEAVE_PYTHON)


def _leave_python(timeout: float) -> None:
    """Wait up to ``timeout`` seconds for non-Python threads to leave the interpreter."""
    deadline = time.monotonic() + timeout
    while _foreign_threads_in_python() and time.monotonic() < deadline:
        time.sleep(0.001)


def _foreign_threads_in_python() -> bool:
    """Return whether any thread not created by Python currently has a Python frame."""
    started = {
        thread.ident
        for thread in threading.enumerate()
        # Exclude foreign threads that acquired a dummy threading.Thread wrapper.
        if not isinstance(thread, threading._DummyThread)
    }
    return any(ident not in started for ident in sys._current_frames())


def pyqwest_client() -> pyqwest.Client:
    """Return the process-wide ``pyqwest.Client`` shared by generated gRPC clients.

    Uses HTTP/2 (h2c for ``http://`` and TLS with ALPN for ``https://``),
    trusts system certificates plus ``SSL_CERT_FILE`` / ``SSL_CERT_DIR``, pools
    connections across all event loops, and propagates trace context and
    Request Context on calls to the app's services. Never closed.

    Raises:
        ImportError: If ``pyqwest`` / ``connectrpc`` is not installed.
    """
    global _pyqwest_client
    with _pyqwest_lock:
        if _pyqwest_client is None:
            try:
                pyqwest = importlib.import_module("pyqwest")
            except ImportError as error:
                raise ImportError(
                    "Encore's generated gRPC clients require connectrpc: "
                    "pip install 'encore-dev[grpc]'"
                ) from error
            # Never follow redirects for gRPC POST requests.
            http2 = pyqwest.HTTPTransport(
                http_version=pyqwest.HTTPVersion.HTTP2,
                tls_include_system_certs=True,
                tls_ca_cert=_ca_certificates(),
                follow_redirects=False,
            )
            _pyqwest_client = pyqwest.Client(_PyqwestTransport(http2))
        return _pyqwest_client


def _ca_certificates() -> Optional[bytes]:
    """Load PEM certificates from ``SSL_CERT_FILE`` and ``SSL_CERT_DIR``, if set."""
    found = []
    file = os.environ.get("SSL_CERT_FILE")
    if file and os.path.isfile(file):
        with open(file, "rb") as f:
            found.append(f.read())
    for directory in filter(None, os.environ.get("SSL_CERT_DIR", "").split(os.pathsep)):
        if not os.path.isdir(directory):
            continue
        for name in sorted(os.listdir(directory)):
            path = os.path.join(directory, name)
            if not os.path.isfile(path):
                continue
            with open(path, "rb") as f:
                data = f.read()
            if b"-----BEGIN CERTIFICATE-----" in data:
                found.append(data)
    return b"\n".join(found) if found else None


class _PyqwestTransport:
    """pyqwest transport that propagates Request Context to the app's services."""

    def __init__(self, base: pyqwest.Transport) -> None:
        self._base = base

    def execute(self, request: pyqwest.Request) -> Any:
        """Send ``request`` through the base transport with Request Context headers."""
        # pyqwest propagates trace context itself; headers are mutable at runtime.
        headers = cast("MutableMapping[Any, Any]", request.headers)
        _propagate.prepare(request.url, headers, trace=False)
        # In a system test, attach the test's span context when no span is active.
        context = _propagate.traced(request.url)
        if context is None:
            return self._base.execute(request)
        token = context_api.attach(context)
        try:
            return self._base.execute(request)
        finally:
            context_api.detach(token)
