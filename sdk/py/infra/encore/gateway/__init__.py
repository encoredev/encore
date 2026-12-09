"""Gateway middleware for public requests served by an Encore application.

Middleware authenticates, authorizes, rate-limits, logs, or meters requests
before they reach a service and after they return.

A gateway with middleware is hosted by a service that declares a ``gateway``
section in its ``encore.service.json``. That section accepts the same options
as ``encore.gateway.json`` except ``name`` (the gateway takes the service's
name)::

    {
        "name": "edge",
        "lang": "python",
        "gateway": {}
    }

The service's program serves the gateway with its middleware and nothing else.
Like any service, it can declare its own secrets, caches, databases, topics,
and configs, and call other services.

Example::

    import asyncio
    from dataclasses import dataclass

    import encore
    from encore import gateway, reqctx
    from encore.errs import ErrCode
    from encore.gateway import match

    @dataclass
    class User:
        id: str

    current_user = reqctx.Field[User]("user")

    class Auth(gateway.Middleware):
        match = match.path_prefix("/api")

        async def on_request(self, req: gateway.Request) -> None:
            user = await verify(req.header("authorization"))
            if user is None:
                raise gateway.reject(ErrCode.UNAUTHENTICATED, "invalid token")
            req.set(current_user, user)

    async def main() -> None:
        await encore.start()
        await gateway.serve(Auth())

    asyncio.run(main())

Hooks:
    Subclass [Middleware] and implement only the hooks you need:

    - ``on_request``: Runs before the request is forwarded. Can modify headers,
      set Request Context fields, or respond immediately to short-circuit
      forwarding.
    - ``on_request_body`` and ``on_response_body``: Observe each body chunk as
      it streams through.
    - ``on_response``: Runs before response headers are written to the client,
      allowing header edits.
    - ``on_complete``: Runs out-of-band after the request finishes; ideal for
      logging, metrics, or billing.

    All hooks are ``async`` methods. A middleware is invoked only for requests
    that satisfy its ``match`` condition. Encore evaluates ``match`` before a
    request reaches Python, so unmatched requests incur no Python overhead,
    and middleware that only implements ``on_complete`` adds no latency to the
    request path. Headers, query parameters, and cookies are passed into Python
    lazily as a hook reads them.

    Middleware only sees public requests routed by the gateway. Service-to-service
    calls, Pub/Sub pushes, and unexposed paths bypass middleware. CORS preflight
    requests are also handled by the gateway unless CORS is disabled
    (``"cors": false``), in which case they are routed like normal requests.

Answering a request:
    Returning from ``on_request`` forwards the request. Raising a [Rejection]
    answers it immediately: [reject] returns an Encore API error, and [respond]
    returns a custom HTTP response. Raising an ``encore.errs.APIError`` behaves
    like [reject]. Any other exception, or a hook timeout, fails the hook and
    is handled according to ``on_error``: [ErrorPolicy.FAIL_CLOSED] rejects the
    request, while [ErrorPolicy.FAIL_OPEN] lets it proceed.

Request Context:
    ``on_request`` can set ``encore.reqctx`` fields with [Request.set]. Downstream
    middleware, the target service, and any services it calls with the request's
    context can read them via ``field.get()`` (clients cannot set these fields).
    Every hook runs in the request's context and can read fields with
    ``field.get()`` or [Request.get]; ``on_complete`` sees the fields as they
    were forwarded.

Concurrency:
    Hooks run on the event loop where [serve] is awaited. For a given request,
    a middleware's hooks run sequentially in lifecycle order; hooks for
    different requests run concurrently. Avoid blocking the event loop—run
    blocking work in a thread with ``asyncio.to_thread``. To cap concurrency
    for downstream calls, use an ``asyncio.Semaphore`` inside the hook.

    If Python falls far behind incoming traffic, the gateway rejects hooks it
    cannot queue rather than buffering unboundedly, handling them according to
    ``on_error``.

    While a hook runs, the request's trace and Request Context are active:
    spans started inside the hook attach to the request trace, ``field.get()``
    reads the request's fields, and outgoing service calls propagate both
    (including fields set so far in ``on_request``).
"""

from __future__ import annotations

import difflib
import inspect
import ipaddress
import re
from dataclasses import dataclass
from datetime import datetime, timedelta
from enum import Enum, Flag
from typing import (
    TYPE_CHECKING,
    Any,
    Mapping,
    Optional,
    Sequence,
    Tuple,
    TypeVar,
    Union,
)

from ..errs import ErrCode
from ..internal import reqfields
from ..reqctx import Field
from .match import Matcher

if TYPE_CHECKING:
    from opentelemetry.trace import SpanContext

__all__ = [
    "Completed",
    "ErrorPolicy",
    "GatewayError",
    "Hook",
    "Middleware",
    "Rejection",
    "Request",
    "Response",
    "reject",
    "respond",
    "serve",
]

IPAddress = Union[ipaddress.IPv4Address, ipaddress.IPv6Address]
"""A client's IP address."""

Headers = Union[Mapping[str, str], Sequence[Tuple[str, str]]]
"""Response headers as a mapping or sequence of ``(name, value)`` pairs (for repeated headers)."""

AttributeValue = Union[str, bool, int, float]
"""A value allowed for a request span attribute."""

_T = TypeVar("_T")


class GatewayError(RuntimeError):
    """Raised when the gateway cannot be served.

    Raised by [serve] when a middleware definition is invalid, the process is
    not running as an Encore gateway, or the gateway is already being served.
    """


class ErrorPolicy(Enum):
    """How the gateway handles an ``on_request`` hook failure or timeout.

    A hook fails if it times out or raises an exception other than [Rejection]
    or ``encore.errs.APIError``.

    Attributes:
        FAIL_CLOSED: Reject the request (the default). Returns 503 Service
            Unavailable if the hook timed out or could not be dispatched to
            Python (allowing clients to retry), and 500 Internal Server Error
            otherwise. Use for security-critical middleware such as
            authentication.
        FAIL_OPEN: Forward the request unchanged as if the hook had succeeded.
            Use for non-critical middleware such as a best-effort rate limiter.
    """

    FAIL_CLOSED = "failClosed"
    FAIL_OPEN = "failOpen"


class Hook(Flag):
    """Later middleware hooks that can be skipped with [Request.skip].

    ``on_request`` is not included because it is the hook that calls
    [Request.skip].

    Attributes:
        REQUEST_BODY: ``on_request_body``.
        RESPONSE: ``on_response``.
        RESPONSE_BODY: ``on_response_body``.
        COMPLETE: ``on_complete``.
    """

    REQUEST_BODY = 1 << 1
    RESPONSE = 1 << 2
    RESPONSE_BODY = 1 << 3
    COMPLETE = 1 << 4


_HOOKS = (
    "on_request",
    "on_request_body",
    "on_response",
    "on_response_body",
    "on_complete",
)
"""Method names of the hooks a Middleware may define."""

_NAME = re.compile(r"[a-z][a-z0-9]*(?:-[a-z0-9]+)*")


def _did_you_mean(name: str, known: Sequence[str]) -> str:
    close = difflib.get_close_matches(name, known, n=1)
    return f"; did you mean {close[0]!r}?" if close else "."


def _check_name(name: object, where: str) -> None:
    if not isinstance(name, str) or not _NAME.fullmatch(name):
        raise ValueError(
            f"{where} is {name!r}, which is not kebab-case (for example, 'rate-limit')"
        )


def _check_setting(attr: str, value: object, where: str) -> None:
    """Raise if ``value`` is invalid for the Middleware setting ``attr``."""
    if attr == "name":
        if value is not None:
            _check_name(value, where)
    elif attr == "match":
        if value is not None and not isinstance(value, Matcher):
            raise TypeError(
                f"{where} must be a Matcher from encore.gateway.match, or None"
            )
    elif attr == "timeout":
        if not isinstance(value, timedelta) or value <= timedelta(0):
            raise ValueError(f"{where} must be a positive timedelta, not {value!r}")
    elif attr == "on_error":
        if not isinstance(value, ErrorPolicy):
            raise TypeError(f"{where} must be an ErrorPolicy")


_SETTINGS = ("name", "match", "timeout", "on_error")


def _kebab(class_name: str) -> str:
    """Convert a class name to kebab-case (e.g., ``RateLimit`` -> ``rate-limit``, ``JWTAuth`` -> ``jwt-auth``)."""
    words = re.sub(r"(?<=[a-z0-9])(?=[A-Z])|(?<=[A-Z])(?=[A-Z][a-z])", "-", class_name)
    return words.replace("_", "-").lower()


class Middleware:
    """Base class for gateway middleware that runs on public requests.

    Subclasses override only the hooks they need; unimplemented hooks incur no
    overhead. Each middleware runs only for requests matching ``match``.
    Middleware runs in the order passed to [serve]: each ``on_request`` sees
    header edits from earlier middleware, and ``on_response`` hooks run in
    reverse order for middleware that allowed the request through.

    Settings can be defined as class attributes (with the defaults below) or
    overridden per instance in ``__init__``::

        class RateLimit(gateway.Middleware):
            def __init__(self, name: str, prefix: str) -> None:
                self.name = name
                self.match = match.path_prefix(prefix)

            async def on_request(self, req: gateway.Request) -> None: ...

    Subclasses are validated at class definition time and instance settings are
    validated when assigned: methods starting with ``on_`` must be valid
    ``async`` hooks, and ``name`` must be kebab-case. [serve] performs
    whole-gateway validation, checking that every middleware defines at least
    one hook and has a unique name.

    Attributes:
        name: Kebab-case identifier for this middleware in logs, traces, and
            [Completed.rejected_by]. Must be unique within the gateway.
            Defaults to the class name in kebab-case (for example,
            ``RateLimit`` becomes ``rate-limit``).
        match: Optional matcher selecting which requests invoke this
            middleware. Matches all requests when ``None``.
        timeout: Maximum duration for ``on_request`` and ``on_response``,
            measured from when the gateway dispatches the hook to Python.
            Hooks that exceed the timeout are cancelled and handled by
            ``on_error`` (failing closed returns 503). Queued hooks that expire
            before running are skipped. When a hook fails or times out, its
            header edits and Request Context changes are discarded, and
            ``state`` reverts to the object reference it held before the hook
            (see [Request.state]).
        on_error: Policy for handling ``on_request`` failures and timeouts.
    """

    name: Optional[str] = None
    match: Optional[Matcher] = None
    timeout: timedelta = timedelta(seconds=5)
    on_error: ErrorPolicy = ErrorPolicy.FAIL_CLOSED

    def __init_subclass__(cls, **kwargs: Any) -> None:
        """Validate subclass hooks and settings at class definition time."""
        super().__init_subclass__(**kwargs)
        where = cls.__qualname__
        own = vars(cls)
        for attr, value in own.items():
            if attr in _HOOKS:
                if not inspect.iscoroutinefunction(value):
                    raise TypeError(
                        f"{where}.{attr} must be an async method: 'async def {attr}'"
                    )
            elif attr.startswith("on_") and attr != "on_error":
                raise TypeError(
                    f"{where}.{attr} is not a Middleware hook"
                    f"{_did_you_mean(attr, _HOOKS)} The hooks are {', '.join(_HOOKS)}; "
                    f"other methods may not start with 'on_'."
                )
            elif attr in _SETTINGS:
                _check_setting(attr, value, f"{where}.{attr}")

    def __setattr__(self, attr: str, value: Any) -> None:
        """Validate middleware settings on assignment."""
        where = f"{type(self).__qualname__}().{attr}"
        if attr in _HOOKS:
            raise TypeError(
                f"{where}: define hooks as async methods of the class, not on an instance"
            )
        if attr in _SETTINGS:
            _check_setting(attr, value, where)
        super().__setattr__(attr, value)

    def _name(self) -> str:
        """Return the middleware's explicit name or its kebab-case class name."""
        return self.name if self.name is not None else _kebab(type(self).__name__)

    def _hooks(self) -> tuple[str, ...]:
        """Return the hook names overridden by this middleware's class."""
        return tuple(
            h for h in _HOOKS if getattr(type(self), h) is not getattr(Middleware, h)
        )

    async def on_request(self, req: Request) -> None:
        """Run before the request is forwarded to the upstream service.

        May edit request headers ([Request.set_header]), set Request Context
        fields ([Request.set]), add span attributes ([Request.set_attributes]),
        and skip later hooks ([Request.skip]). Returning lets the request
        proceed. Raising a [Rejection] or ``encore.errs.APIError`` answers the
        request immediately without calling later middleware or forwarding it.
        Any other exception fails the hook and is handled according to
        ``on_error``.
        """

    async def on_request_body(self, req: Request, chunk: bytes, end: bool) -> None:
        """Observe each chunk of the request body as it is forwarded.

        ``end`` is ``True`` on the final chunk. This hook is read-only and does
        not block or alter forwarding. Under heavy load, chunks that cannot be
        processed in time are dropped and logged.
        """

    async def on_response(self, req: Request, resp: Response) -> None:
        """Run with the response status and headers before they are sent.

        May edit response headers ([Response.set_header]) before they are
        written to the client.
        """

    async def on_response_body(self, req: Request, chunk: bytes, end: bool) -> None:
        """Observe each chunk of the response body as it is sent.

        Behaves like ``on_request_body`` for the response stream.
        """

    async def on_complete(self, done: Completed) -> None:
        """Run out-of-band after the request completes.

        Called for every matched request (including requests rejected by
        another middleware), making it suitable for logging, metrics, and
        billing. Under heavy load, completions that cannot be processed in time
        are dropped and logged.
        """


def _protected(name: str) -> bool:
    """Return whether ``name`` (lowercase) is a protected header that middleware cannot edit.

    Includes Encore headers, trace context headers, HTTP framing headers, and
    CORS headers. The gateway enforces the same restrictions.
    """
    return name.startswith(("x-encore-", "access-control-")) or name in (
        "traceparent",
        "tracestate",
        "content-length",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "proxy-connection",
        "te",
        "trailer",
        "upgrade",
    )


_EDIT_SET, _EDIT_ADD, _EDIT_REMOVE = 0, 1, 2


def _overridden(
    overrides: Optional[dict[str, list[str]]],
    op: int,
    name: str,
    value: str,
    current: list[str],
) -> dict[str, list[str]]:
    """Return ``overrides`` updated with header edit ``op`` on lowercase ``name``."""
    overrides = overrides if overrides is not None else {}
    if op == _EDIT_SET:
        overrides[name] = [value]
    elif op == _EDIT_ADD:
        overrides[name] = [*current, value]
    else:
        overrides[name] = []
    return overrides


class _Lane:
    """Queued hook events and per-request state for a single middleware and request."""

    __slots__ = ("events", "running", "request", "state")

    def __init__(self) -> None:
        from collections import deque

        self.events: Any = deque()
        self.running = False
        self.request: Optional[Request] = None
        self.state: Any = None


class Request:
    """A public HTTP request passed to a middleware's hooks.

    Created by Encore; the same instance is passed to all of a middleware's
    hooks for a given request. Headers, query parameters, and cookies are read
    lazily and reflect edits made by earlier middleware as well as this
    middleware. Encore's internal ``x-encore-*`` headers are never exposed.
    Mutations are only permitted during ``on_request`` and raise
    ``RuntimeError`` in other hooks.

    Attributes:
        id: Identifier unique among requests currently in flight.
    """

    __slots__ = (
        "id",
        "_middleware",
        "_view",
        "_overrides",
        "_fields",
        "_lane",
        "_deciding",
        "_edits",
        "_changes",
        "_attributes",
        "_skip",
    )

    #: Headers edited by this middleware, keyed by lowercase name.
    _overrides: Optional[dict[str, list[str]]]

    def __init__(self) -> None:
        """Disallow direct instantiation; Encore creates Request objects."""
        raise TypeError(
            "gateway.Request is created by Encore for Middleware hooks and cannot be instantiated directly"
        )

    @classmethod
    def _new(cls, middleware: str, request_id: int, view: Any, lane: _Lane) -> Request:
        """Create a Request wrapping native ``GatewayView`` (or ``None`` if only the ID is known)."""
        req = object.__new__(cls)
        req.id = request_id
        req._middleware = middleware
        req._view = view
        req._overrides = None
        req._fields = dict(view.context) if view is not None else {}
        req._lane = lane
        req._deciding = False
        req._edits = []
        req._changes = []
        req._attributes = []
        req._skip = 0
        return req

    @property
    def method(self) -> str:
        """The HTTP method in uppercase."""
        return self._view.method if self._view is not None else ""

    @property
    def host(self) -> Optional[str]:
        """The target host from the request, or ``None``."""
        return self._view.host if self._view is not None else None

    @property
    def path(self) -> str:
        """The raw request path as sent by the client (not percent-decoded, without query string)."""
        return self._view.path if self._view is not None else ""

    @property
    def service(self) -> str:
        """The target service the gateway routes this request to."""
        return self._view.service if self._view is not None else ""

    @property
    def route(self) -> str:
        """The matched route template, such as ``/users/{id}``."""
        return self._view.route if self._view is not None else ""

    def __repr__(self) -> str:
        """Return a concise representation for logging."""
        return f"<gateway.Request {self.method} {self.path} for {self.service}>"

    def path_param(self, name: str) -> str:
        """Return the raw (not percent-decoded) value of path parameter ``name``.

        Raises:
            KeyError: If the matched route has no parameter named ``name``.
        """
        value = self._view.path_param(name) if self._view is not None else None
        if value is None:
            raise KeyError(name)
        return value

    @property
    def client_ip(self) -> Optional[IPAddress]:
        """The client's IP address as seen by the gateway, or ``None`` if unknown."""
        ip = self._view.client_ip if self._view is not None else None
        return ipaddress.ip_address(ip) if ip is not None else None

    def header(self, name: str) -> Optional[str]:
        """Return the first value of request header ``name`` (case-insensitive), or ``None``."""
        values = self.header_values(name)
        return values[0] if values else None

    def header_values(self, name: str) -> list[str]:
        """Return all values of request header ``name`` (case-insensitive), in order."""
        name = name.lower()
        if self._overrides is not None and name in self._overrides:
            return list(self._overrides[name])
        return self._view.header_values(name) if self._view is not None else []

    def query(self, name: str) -> Optional[str]:
        """Return the first percent-decoded value of query parameter ``name``, or ``None``."""
        values = self.query_values(name)
        return values[0] if values else None

    def query_values(self, name: str) -> list[str]:
        """Return all percent-decoded values of query parameter ``name``, in order."""
        return self._view.query_values(name) if self._view is not None else []

    def cookie(self, name: str) -> Optional[str]:
        """Return the value of cookie ``name`` from the request's ``Cookie`` headers, or ``None``."""
        return self._view.cookie(name) if self._view is not None else None

    @property
    def span_context(self) -> SpanContext:
        """The gateway's span context for this request.

        Spans started by hooks are children of this context. Returns an invalid
        ``SpanContext`` when the request is not traced.
        """
        from ._serve import span_context

        if self._view is None:
            return span_context(None, None)
        return span_context(self._view.traceparent, self._view.tracestate)

    def _must_decide(self, method: str) -> None:
        if not self._deciding:
            raise RuntimeError(
                f"middleware {self._middleware!r}: {method} is only for on_request"
            )

    def _edit(self, method: str, op: int, name: str, value: str) -> None:
        self._must_decide(f"Request.{method}")
        lower = name.lower()
        if _protected(lower):
            raise ValueError(
                f"middleware {self._middleware!r}: Request.{method}({name!r}): the header is "
                "Encore's to set"
            )
        current = self.header_values(lower) if op == _EDIT_ADD else []
        self._edits.append((op, name, value))
        self._overrides = _overridden(self._overrides, op, lower, value, current)

    def set_header(self, name: str, value: str) -> None:
        """Set request header ``name`` to ``value``, replacing any existing values.

        Visible to subsequent middleware and the target service. Raises
        ``ValueError`` for protected headers (``x-encore-*``, trace context,
        HTTP framing headers such as ``content-length``, and CORS headers).
        """
        self._edit("set_header", _EDIT_SET, name, value)

    def add_header(self, name: str, value: str) -> None:
        """Append ``value`` to request header ``name`` without removing existing values.

        Subject to the same protected-header restrictions as [Request.set_header].
        """
        self._edit("add_header", _EDIT_ADD, name, value)

    def del_header(self, name: str) -> None:
        """Remove all values of request header ``name``.

        Subject to the same protected-header restrictions as [Request.set_header].
        """
        self._edit("del_header", _EDIT_REMOVE, name, "")

    def set_attributes(self, attributes: Mapping[str, AttributeValue]) -> None:
        """Attach attributes to the request's gateway span (e.g., user or tenant ID).

        Never attach secrets or other sensitive values.

        Raises:
            TypeError: If any key is not a ``str`` or any value is not a
                ``str``, ``bool``, ``int``, or ``float``.
        """
        self._must_decide("Request.set_attributes")
        for key, value in attributes.items():
            if not isinstance(key, str):
                raise TypeError(
                    f"span attribute key must be a str, not {type(key).__name__}"
                )
            if not isinstance(value, (str, bool, int, float)):
                raise TypeError(
                    f"span attribute {key!r} is a {type(value).__name__}; a span attribute "
                    "is a str, bool, int or float"
                )
            self._attributes.append((key, value))

    def skip(self, hooks: Hook) -> None:
        """Skip the specified later ``hooks`` of this middleware for the current request.

        For example, skip ``Hook.RESPONSE`` when a request has no session.
        """
        self._must_decide("Request.skip")
        if not isinstance(hooks, Hook):
            raise TypeError(
                "skip expects gateway.Hook flags (for example, Hook.RESPONSE | Hook.COMPLETE)"
            )
        self._skip |= hooks.value

    def get(self, field: Field[_T]) -> Optional[_T]:
        """Return the value of Request Context ``field`` for this request, or ``None`` if unset.

        Reflects values set by earlier middleware or this middleware. Inside a
        hook, ``field.get()`` returns the same value. Values that fail to
        decode as the field's type are treated as unset.
        """
        _check_field("get", field)
        return field.get(reqfields.with_fields(self._fields))

    def set(self, field: Field[_T], value: _T) -> None:
        """Set Request Context ``field`` to ``value`` for this request.

        Visible via ``field.get()`` to subsequent middleware, the target
        service, any downstream services it calls with the request context, and
        calls made from this hook afterward::

            current_user = reqctx.Field[User]("user")

            class Auth(gateway.Middleware):
                async def on_request(self, req: gateway.Request) -> None:
                    ...
                    req.set(current_user, User(id=claims["sub"]))

        Only allowed in ``on_request``. Changes take effect on the forwarded
        request only if the hook returns normally (they are discarded if the
        hook fails or answers the request).

        Raises:
            TypeError: If ``value`` cannot be encoded for the field's type.
            ValueError: If the encoded value exceeds the per-field limit
                (4 KiB, or 1 KiB for fields declared with ``pubsub``), or if
                total Request Context size exceeds 8 KiB.
        """
        self._must_decide("Request.set")
        _check_field("set", field)
        context = field.context(value, reqfields.with_fields(self._fields))
        encoded = reqfields.current(context)[field.name]
        # Mutate in place so the active hook's context carries newly set fields.
        self._fields[field.name] = encoded
        self._changes.append((field.name, encoded))

    def unset(self, field: Field[Any]) -> None:
        """Clear Request Context ``field`` for this request.

        Only allowed in ``on_request``; follows the same commit rules as
        [Request.set].
        """
        self._must_decide("Request.unset")
        _check_field("unset", field)
        self._fields.pop(field.name, None)
        self._changes.append((field.name, None))

    @property
    def state(self) -> Any:
        """Per-request state shared across this middleware's hooks.

        Assign ``req.state = ...`` in an earlier hook (for example, storing
        the authenticated user in ``on_request`` for ``on_complete``). Defaults
        to ``None`` and is discarded when the request finishes.

        If ``on_request`` or ``on_response`` fails or times out, ``state``
        reverts to the object reference it held before the hook. Because Encore
        does not deep-copy ``state``, in-place mutations to that object remain;
        prefer replacing it with a new object (for example,
        ``req.state = replace(req.state, billed=True)``) if the hook may fail
        after updating it.
        """
        return self._lane.state

    @state.setter
    def state(self, value: Any) -> None:
        self._lane.state = value


def _check_field(method: str, field: object) -> None:
    if not isinstance(field, Field):
        raise TypeError(
            f"Request.{method} takes an encore.reqctx.Field, not a {type(field).__name__}"
        )


class Response:
    """An HTTP response passed to a middleware's ``on_response`` hook.

    Created by Encore. Headers are read lazily and reflect edits made by
    downstream middleware as well as this middleware.

    Attributes:
        status: The HTTP status code.
    """

    __slots__ = ("status", "_middleware", "_event", "_overrides", "_editing", "_edits")

    #: Headers edited by this middleware, keyed by lowercase name.
    _overrides: Optional[dict[str, list[str]]]

    def __init__(self) -> None:
        """Disallow direct instantiation; Encore creates Response objects."""
        raise TypeError(
            "gateway.Response is created by Encore for Middleware hooks and cannot be instantiated directly"
        )

    @classmethod
    def _new(cls, middleware: str, event: Any) -> Response:
        """Create a Response from a native ``response`` hook event."""
        resp = object.__new__(cls)
        resp.status = event.status
        resp._middleware = middleware
        resp._event = event
        resp._overrides = None
        resp._editing = False
        resp._edits = []
        return resp

    def __repr__(self) -> str:
        """Return a concise representation for logging."""
        return f"<gateway.Response {self.status}>"

    def header(self, name: str) -> Optional[str]:
        """Return the first value of response header ``name`` (case-insensitive), or ``None``."""
        values = self.header_values(name)
        return values[0] if values else None

    def header_values(self, name: str) -> list[str]:
        """Return all values of response header ``name`` (case-insensitive), in order."""
        name = name.lower()
        if self._overrides is not None and name in self._overrides:
            return list(self._overrides[name])
        return self._event.response_header_values(name)

    def _edit(self, method: str, op: int, name: str, value: str) -> None:
        if not self._editing:
            raise RuntimeError(
                f"middleware {self._middleware!r}: Response.{method} is only for on_response"
            )
        lower = name.lower()
        if _protected(lower):
            raise ValueError(
                f"middleware {self._middleware!r}: Response.{method}({name!r}): the header is "
                "Encore's to set"
            )
        current = self.header_values(lower) if op == _EDIT_ADD else []
        self._edits.append((op, name, value))
        self._overrides = _overridden(self._overrides, op, lower, value, current)

    def set_header(self, name: str, value: str) -> None:
        """Set response header ``name`` to ``value``, replacing any existing values.

        Subject to the same protected-header restrictions as [Request.set_header].
        """
        self._edit("set_header", _EDIT_SET, name, value)

    def add_header(self, name: str, value: str) -> None:
        """Append ``value`` to response header ``name`` without removing existing values."""
        self._edit("add_header", _EDIT_ADD, name, value)

    def del_header(self, name: str) -> None:
        """Remove all values of response header ``name``."""
        self._edit("del_header", _EDIT_REMOVE, name, "")


@dataclass(frozen=True)
class Completed:
    """Summary of a completed request passed to ``on_complete``.

    Attributes:
        request: The request with the headers and Request Context fields as
            forwarded, along with any ``state`` set by earlier hooks.
        status: The HTTP status code sent to the client, or ``None`` if no
            response was sent (for example, if the client disconnected early).
        rejected_by: The name of the middleware that answered the request,
            ``"gateway"`` if the gateway answered it directly (such as for an
            unmatched route), or ``None`` if the upstream service answered.
        error: Description of why the request failed (such as a failed hook or
            unreachable upstream), or ``None`` if no error occurred.
        received: Timestamp when the gateway received the request.
        duration: Total time taken by the gateway to handle the request.
        upstream_duration: Time taken by the upstream service, or ``None`` if
            the request was not forwarded.
        request_body_size: Size of the request body in bytes.
        response_body_size: Size of the response body in bytes.
    """

    request: Request
    status: Optional[int]
    rejected_by: Optional[str]
    error: Optional[str]
    received: datetime
    duration: timedelta
    upstream_duration: Optional[timedelta]
    request_body_size: int
    response_body_size: int


class Rejection(Exception):
    """Exception raised from ``on_request`` to answer a request directly.

    Construct via [reject] (to return an Encore API error) or [respond] (to
    return a custom HTTP response such as a redirect).

    Attributes:
        status: The HTTP status code to send.
        code: The Encore error code for [reject], or ``None`` for [respond].
        message: The error message for [reject], or empty for [respond].
        headers: Response headers as ``(name, value)`` pairs.
        body: Response body bytes for [respond], or ``None`` for [reject].
    """

    def __init__(
        self,
        status: int,
        code: Optional[ErrCode],
        message: str,
        headers: Sequence[tuple[str, str]],
        body: Optional[bytes],
    ) -> None:
        """Initialize a rejection; prefer using [reject] or [respond]."""
        super().__init__(
            f"rejected with {status}" + (f" {code.value}: {message}" if code else "")
        )
        self.status = status
        self.code = code
        self.message = message
        self.headers = list(headers)
        self.body = body

    def with_header(self, name: str, value: str) -> Rejection:
        """Append a response header (for example, ``Retry-After`` on a 429) and return ``self``."""
        self.headers.append((name, value))
        return self


def reject(code: ErrCode, message: str) -> Rejection:
    """Create a [Rejection] that answers a request with an Encore API error.

    The HTTP status is derived from ``code`` (for example, 401 for
    ``UNAUTHENTICATED``, 403 for ``PERMISSION_DENIED``, 429 for
    ``RESOURCE_EXHAUSTED``)::

        raise gateway.reject(ErrCode.UNAUTHENTICATED, "missing token")

    Returns:
        A [Rejection] to raise from ``on_request``.
    """
    if not isinstance(code, ErrCode):
        raise TypeError(f"code must be an ErrCode, not {type(code).__name__}")
    return Rejection(code.http_status, code, message, (), None)


def respond(status: int, headers: Headers = (), body: bytes = b"") -> Rejection:
    """Create a [Rejection] that answers a request with a custom HTTP response.

    For example, to redirect unauthenticated users::

        raise gateway.respond(302, {"location": "/login"})

    Returns:
        A [Rejection] to raise from ``on_request``.
    """
    if not 100 <= status <= 599:
        raise ValueError(
            f"invalid HTTP status code: {status} (must be between 100 and 599)"
        )
    pairs = list(headers.items()) if isinstance(headers, Mapping) else list(headers)
    return Rejection(status, None, "", pairs, bytes(body))


async def serve(*middleware: Middleware) -> None:
    """Serve the gateway hosted by this service with ``middleware`` in order.

    Await ``encore.start()`` before calling ``serve()``. While running,
    ``serve()`` handles ``SIGTERM`` on the event loop so hooks keep executing
    while the gateway drains: the first ``SIGTERM`` starts Encore's graceful
    shutdown and a second forces immediate cleanup. Returns once the gateway
    has stopped, all queued hooks have finished, and shutdown has completed;
    raises ``SystemExit(1)`` if shutdown does not finish in time. Can only be
    called once per process.

    Raises:
        GatewayError: If the process is not running as an Encore gateway, if
            any middleware is invalid (for example, duplicate names or an
            invalid regex matcher), or if the gateway is already being served.
    """
    from ._serve import serve as _serve

    await _serve(middleware)
