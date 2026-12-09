"""``encore.clients`` adapter for ``niquests``.

Re-exports ``encore.clients`` so it can be used as a drop-in import::

    from encore.clients import niquests as clients

    billing = clients.service_client("billing")

    async def invoices():
        response = await billing.get("/invoices")
        return response.json()

Sessions automatically propagate Request Context to the app's services (and
never to external hosts). To add the same behavior to your own ``niquests``
session, register ``clients.pre_request`` as a ``pre_request`` hook::

    session = niquests.Session(hooks={"pre_request": [clients.pre_request]})

Requires ``niquests``: ``pip install 'encore-dev[niquests]'``.
"""

from __future__ import annotations

from typing import Any, TypeVar

try:
    import niquests
except ImportError as error:  # pragma: no cover - exercised without niquests installed
    raise ImportError(
        "encore.clients.niquests requires niquests: pip install 'encore-dev[niquests]'"
    ) from error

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
    "pre_request",
]

_Session = TypeVar("_Session", niquests.Session, niquests.AsyncSession)


def pre_request(
    request: niquests.PreparedRequest, **_: Any
) -> niquests.PreparedRequest:
    """``niquests`` ``pre_request`` hook that propagates Request Context to app services."""
    if request.headers is not None:
        _propagate.prepare(request.url or "", request.headers)
    return request


def _hooked(session: _Session) -> _Session:
    # Session.hooks is typed more strictly per event than the runtime dict.
    all_hooks: Any = session.hooks
    hooks = all_hooks.get("pre_request") or []
    if callable(hooks):
        hooks = [hooks]
    # Copy the list so caller-supplied hook lists are not mutated in place.
    all_hooks["pre_request"] = [*hooks, pre_request]
    return session


def sync_service_client(name: str, **kwargs: Any) -> niquests.Session:
    """Return a synchronous ``niquests.Session`` configured for calling the service ``name``.

    Relative URLs resolve against the service's URL (for example,
    ``sync_service_client("billing").get("/invoices")``). Like :func:`encore.env.service`,
    ``name`` must be a string literal called directly inside a service so
    Encore's static analyzer can detect the service dependency.

    Args:
        name: The name of the target service.
        **kwargs: Forwarded to ``niquests.Session``.

    Raises:
        RuntimeError: If this process has no URL for the service ``name``.
    """
    return _hooked(niquests.Session(base_url=env.service(name).url, **kwargs))


def service_client(name: str, **kwargs: Any) -> niquests.AsyncSession:
    """Return a ``niquests.AsyncSession`` configured for calling the service ``name``.

    Relative URLs resolve against the service's URL (for example,
    ``await service_client("billing").get("/invoices")``). Use ``sync_service_client`` for a
    synchronous ``niquests.Session``. Like :func:`encore.env.service`, ``name`` must be a
    string literal called directly inside a service so Encore's static analyzer
    can detect the service dependency.

    Args:
        name: The name of the target service.
        **kwargs: Forwarded to ``niquests.AsyncSession``.

    Raises:
        RuntimeError: If this process has no URL for the service ``name``.
    """
    return _hooked(niquests.AsyncSession(base_url=env.service(name).url, **kwargs))
