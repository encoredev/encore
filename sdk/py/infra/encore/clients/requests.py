"""``encore.clients`` adapter for ``requests``.

Re-exports ``encore.clients`` so it can be used as a drop-in import::

    from encore.clients import requests as clients

    billing = clients.service_client("billing")

    def invoices():
        return billing.get("/invoices").json()

Sessions automatically propagate Request Context to the app's services (and
never to external hosts). To add the same behavior to your own
``requests.Session``, mount Encore's adapter::

    session = requests.Session()
    session.mount("http://", clients.Adapter())
    session.mount("https://", clients.Adapter())

Encore-created sessions keep Digest authentication and internal redirects in
one span, reporting the last internal response. A standalone adapter traces
each Digest send separately, including the initial challenge.

Requires ``requests``: ``pip install 'encore-dev[requests]'``.
"""

from __future__ import annotations

from contextvars import ContextVar
from typing import Any, Optional
from urllib.parse import urljoin, urlsplit

try:
    import requests
    import requests.adapters
    import requests.auth
except ImportError as error:  # pragma: no cover - exercised without requests installed
    raise ImportError(
        "encore.clients.requests requires requests: pip install 'encore-dev[requests]'"
    ) from error

from .. import env
from . import (
    CLIENT_DEFAULT,
    CallError,
    ClientDefault,
    GraphQLRequestError,
    Headers,
    ResponseInfo,
    unless_not_found,
)

from . import _propagate
from ._prepared import (
    DigestExchange,
    prepared_request,
    scrub,
    uses_digest,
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
    "Adapter",
]


def _internal_redirect(response: requests.Response) -> bool:
    try:
        return _propagate.is_service(
            urljoin(response.url or "", response.headers["location"])
        )
    except ValueError:
        return False


class _DigestExchange(DigestExchange):
    def __init__(self, request: requests.PreparedRequest) -> None:
        super().__init__()
        self.hooks = request.hooks
        self.failed = False

    def includes(self, request: requests.PreparedRequest) -> bool:
        # Requests shares hooks when copying a request for auth or redirects.
        return request.hooks is self.hooks


_digest_exchange: ContextVar[Optional[_DigestExchange]] = ContextVar(
    "encore_requests_digest_exchange", default=None
)


class Adapter(requests.adapters.HTTPAdapter):
    """``requests`` HTTP adapter that propagates Request Context to app services.

    Accepts the same constructor arguments as ``requests.adapters.HTTPAdapter``
    (such as ``max_retries``).
    """

    def send(
        self, request: requests.PreparedRequest, *args: Any, **kwargs: Any
    ) -> requests.Response:
        """Send ``request`` with Request Context headers attached for app services."""
        exchange = _digest_exchange.get()
        if exchange is not None and exchange.includes(request):
            if not _propagate.is_service(request.url or ""):
                scrub(request)
                return super().send(request, *args, **kwargs)
            try:
                exchange.prepare(request)
                response = super().send(request, *args, **kwargs)
            except BaseException:
                exchange.failed = True
                raise
            exchange.status = response.status_code
            return response

        with prepared_request(request, request.headers) as received:
            response = super().send(request, *args, **kwargs)
            received(response)
        if uses_digest(request, requests.auth.HTTPDigestAuth) and (
            (
                400 <= response.status_code < 500
                and "digest" in response.headers.get("www-authenticate", "").lower()
            )
            or (response.is_redirect and not _internal_redirect(response))
        ):
            # Session may copy the unauthenticated request, not the replay,
            # when it follows a redirect. Do not leave SDK headers on it.
            scrub(request)
        return response


#: Session attributes configurable via ``service_client(**kwargs)`` (excluding ``adapters``).
_SETTINGS = frozenset(requests.Session.__attrs__) - {"adapters"}

#: Session attributes merged into defaults (preserving defaults like ``User-Agent``).
_MERGED = frozenset({"headers", "cookies", "hooks"})


class _ServiceSession(requests.Session):
    """``requests.Session`` that resolves relative URLs against a service base URL."""

    def __init__(self, base: str, timeout: Any = None) -> None:
        super().__init__()
        self._base = base
        self._timeout = timeout
        adapter = Adapter()
        self.mount("http://", adapter)
        self.mount("https://", adapter)

    def send(
        self, request: requests.PreparedRequest, **kwargs: Any
    ) -> requests.Response:
        exchange = _digest_exchange.get()
        if (
            (exchange is not None and exchange.includes(request))
            or not _propagate.is_service(request.url or "")
            or not uses_digest(request, requests.auth.HTTPDigestAuth)
        ):
            return super().send(request, **kwargs)
        exchange = _DigestExchange(request)
        token = _digest_exchange.set(exchange)
        try:
            return super().send(request, **kwargs)
        finally:
            _digest_exchange.reset(token)
            exchange.finish(failed=exchange.failed)

    def rebuild_auth(
        self, prepared_request: requests.PreparedRequest, response: requests.Response
    ) -> None:
        super().rebuild_auth(prepared_request, response)
        exchange = _digest_exchange.get()
        if (
            exchange is not None
            and exchange.includes(prepared_request)
            and not _propagate.is_service(prepared_request.url or "")
        ):
            scrub(prepared_request)

    def request(
        self, method: str, url: str | bytes, *args: Any, **kwargs: Any
    ) -> requests.Response:
        if isinstance(url, bytes):
            url = url.decode()
        if not urlsplit(url).scheme:
            url = f"{self._base}/{url.lstrip('/')}"
        # ``timeout`` is the 7th positional argument after ``url`` in Session.request.
        if self._timeout is not None and len(args) < 7:
            kwargs.setdefault("timeout", self._timeout)
        return super().request(method, url, *args, **kwargs)


def service_client(
    name: str, *, timeout: Any = None, **kwargs: Any
) -> requests.Session:
    """Return a ``requests.Session`` configured for calling the service ``name``.

    Relative URLs resolve against the service's URL (for example,
    ``service_client("billing").get("/invoices")``). Like :func:`encore.env.service`, ``name``
    must be a string literal called directly inside a service so Encore's
    static analyzer can detect the service dependency.

    Args:
        name: The name of the target service.
        timeout: Default timeout applied to requests that do not specify one
            (a float in seconds or a ``(connect, read)`` tuple). ``None``
            disables the timeout (the ``requests`` default).
        **kwargs: ``requests.Session`` attribute settings. ``headers``,
            ``cookies``, and ``hooks`` are merged into the session defaults;
            ``auth``, ``proxies``, ``params``, ``stream``, ``verify``,
            ``cert``, ``max_redirects``, and ``trust_env`` replace them.

    Raises:
        RuntimeError: If this process has no URL for the service ``name``.
        TypeError: If an unsupported keyword argument is passed.
    """
    unknown = set(kwargs) - _SETTINGS
    if unknown:
        raise TypeError(
            f"service_client() got unexpected keyword argument(s) not supported by "
            f"requests.Session: {', '.join(sorted(unknown))}"
        )
    session = _ServiceSession(env.service(name).url, timeout)
    for key, value in kwargs.items():
        if key in _MERGED:
            getattr(session, key).update(value)
        else:
            setattr(session, key, value)
    return session
