"""``encore.clients`` adapter for ``aiohttp``.

Re-exports ``encore.clients`` so it can be used as a drop-in import::

    from encore.clients import aiohttp as clients

    async def invoices():
        async with clients.service_client("billing") as billing:
            async with billing.get("invoices") as response:
                return await response.json()

Note that ``aiohttp`` resolves relative URLs against ``base_url`` using RFC 3986
rules, so omit the leading slash: ``get("invoices")`` resolves to the service's
``/invoices`` path, whereas ``get("/invoices")`` resolves against the host root.

Sessions created by [service_client] propagate Request Context and trace calls to
app services under the [encore.clients] tracing policy. A custom
``raise_for_status`` callback runs before aiohttp's request-end hook, so the
span can include body reads in the callback.

To propagate context without creating client spans on your own
``aiohttp.ClientSession``, include
``clients.middleware``::

    session = aiohttp.ClientSession(middlewares=(clients.middleware,))

Requires ``aiohttp`` 3.12 or later: ``pip install 'encore-dev[aiohttp]'``.
"""

from __future__ import annotations

from contextvars import ContextVar
from types import SimpleNamespace
from typing import Any, Optional

try:
    import aiohttp
except ImportError as error:  # pragma: no cover - exercised without aiohttp installed
    raise ImportError(
        "encore.clients.aiohttp requires aiohttp: pip install 'encore-dev[aiohttp]'"
    ) from error

if not hasattr(aiohttp, "ClientMiddlewareType"):  # pragma: no cover - old aiohttp
    raise ImportError(
        f"encore.clients.aiohttp requires aiohttp 3.12 or later for client "
        f"middleware support (found aiohttp {aiohttp.__version__})"
    )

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
    "middleware",
]


async def middleware(
    request: aiohttp.ClientRequest, handler: aiohttp.ClientHandlerType
) -> aiohttp.ClientResponse:
    """``aiohttp`` client middleware that propagates Request Context to app services."""
    _propagate.prepare(str(request.url), request.headers)
    return await handler(request)


def service_client(name: str, **kwargs: Any) -> aiohttp.ClientSession:
    """Return an ``aiohttp.ClientSession`` configured for calling the service ``name``.

    Use relative URLs without a leading slash (for example,
    ``service_client("billing").get("invoices")``). Because ``aiohttp`` requires a
    running event loop to create a session, call this inside an async function
    such as a lifespan handler. Like :func:`encore.env.service`, ``name`` must be a string
    literal called directly inside a service so Encore's static analyzer can
    detect the service dependency.

    Args:
        name: The name of the target service.
        **kwargs: Forwarded to ``aiohttp.ClientSession``. Encore's middleware
            runs after any caller-supplied session middleware and honors its
            ``traceparent``. Per-request ``middlewares`` replace the session
            middleware, bypassing Encore's propagation and tracing.

    Raises:
        RuntimeError: If this process has no URL for the service ``name``.
    """
    tracing, propagate = _client_tracing()
    middlewares = (*kwargs.pop("middlewares", ()), propagate)
    trace_configs = [tracing, *(kwargs.pop("trace_configs", None) or ())]
    return aiohttp.ClientSession(
        env.service(name).url + "/",
        middlewares=middlewares,
        trace_configs=trace_configs,
        **kwargs,
    )


def _client_tracing() -> tuple[aiohttp.TraceConfig, aiohttp.ClientMiddlewareType]:
    """Trace the initial internal request once, across connection retries."""
    config = aiohttp.TraceConfig()
    current: ContextVar[Optional[SimpleNamespace]] = ContextVar(
        "encore_aiohttp_request", default=None
    )

    async def propagate(
        request: aiohttp.ClientRequest, handler: aiohttp.ClientHandlerType
    ) -> aiohttp.ClientResponse:
        ctx = current.get()
        if ctx is not None and not ctx.redirected:
            url, headers = str(request.url), request.headers
            if not ctx.checked:
                ctx.checked = True
                ctx.span = _propagate.http_span(url, headers, request.method)
                if ctx.span is not None:
                    ctx.injected = {
                        name: headers[name]
                        for name in ("traceparent", "tracestate")
                        if name in headers
                    }
            elif (
                ctx.injected
                and "traceparent" not in headers
                and _propagate.is_service(url)
            ):
                # aiohttp rebuilds request headers on connection retry.
                headers.popall("tracestate", None)
                headers.update(ctx.injected)
        return await middleware(request, handler)

    async def start(
        _session: Any, ctx: SimpleNamespace, _params: aiohttp.TraceRequestStartParams
    ) -> None:
        ctx.span = ctx.injected = None
        ctx.checked = ctx.redirected = False
        ctx.token = current.set(ctx)

    async def redirect(
        _session: Any, ctx: SimpleNamespace, params: aiohttp.TraceRequestRedirectParams
    ) -> None:
        ctx.redirected = True
        if ctx.span is not None:
            _propagate.finish_http(ctx.span, params.response.status)
            ctx.span = None

    def finish(
        ctx: SimpleNamespace, status: Optional[int], *, failed: bool = False
    ) -> None:
        if ctx.token is not None:
            current.reset(ctx.token)
            ctx.token = None
        if ctx.span is not None:
            _propagate.finish_http(ctx.span, status, failed=failed)
            ctx.span = None

    async def end(
        _session: Any, ctx: SimpleNamespace, params: aiohttp.TraceRequestEndParams
    ) -> None:
        finish(ctx, params.response.status)

    async def failed(
        _session: Any, ctx: SimpleNamespace, params: aiohttp.TraceRequestExceptionParams
    ) -> None:
        error = params.exception
        status = (
            error.status
            if isinstance(error, aiohttp.ClientResponseError) and error.status
            else None
        )
        finish(ctx, status, failed=True)

    config.on_request_start.append(start)
    config.on_request_redirect.append(redirect)
    config.on_request_end.append(end)
    config.on_request_exception.append(failed)
    return config, propagate
