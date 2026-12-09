"""Request matchers for selecting which requests invoke a gateway middleware.

Encore evaluates a [Matcher] before a request reaches Python, so unmatched
requests incur no Python overhead. Matching runs against the original request
sent by the client, so header edits made by earlier middleware do not affect
which later middleware are invoked.

Combine matchers with ``&``, ``|``, and ``~``, or with [all_of], [any_of], and
[not_]::

    from encore.gateway import match

    admin = match.path_prefix("/admin") & ~match.method("OPTIONS")
    bearer = match.header("authorization", match.prefix("Bearer "))
    either = match.service("billing", "orders") | match.route("GET", "/users/{id}")
"""

from __future__ import annotations

from typing import Any, Optional

__all__ = [
    "Cond",
    "Matcher",
    "absent",
    "all_of",
    "any_of",
    "cookie",
    "equals",
    "header",
    "method",
    "not_",
    "one_of",
    "path",
    "path_glob",
    "path_prefix",
    "prefix",
    "present",
    "query",
    "regex",
    "route",
    "service",
]


class Matcher:
    """A condition evaluated against incoming gateway requests.

    Matches on service, route, HTTP method, path, headers, query parameters, or
    cookies. Construct with the helper functions in this module.
    """

    __slots__ = ("_expr",)

    def __init__(self, expr: dict[str, Any]) -> None:
        """Wrap a gateway Interest JSON matcher expression."""
        self._expr = expr

    def __and__(self, other: Matcher) -> Matcher:
        """Match requests that satisfy both matchers."""
        return all_of(self, other)

    def __or__(self, other: Matcher) -> Matcher:
        """Match requests that satisfy either matcher."""
        return any_of(self, other)

    def __invert__(self) -> Matcher:
        """Match requests that do not satisfy this matcher."""
        return not_(self)

    def __repr__(self) -> str:
        """Return a representation for debugging and logs."""
        return f"Matcher({self._expr!r})"

    def __eq__(self, other: object) -> bool:
        """Return whether ``other`` represents the same matcher condition."""
        return isinstance(other, Matcher) and other._expr == self._expr

    def __hash__(self) -> int:
        """Return a hash consistent with equality."""
        return hash(repr(self._expr))

    def _to_json(self) -> dict[str, Any]:
        """Serialize the matcher to the gateway core's Interest JSON format."""
        return self._expr


class Cond:
    """A condition on a header, query parameter, or cookie value.

    Used with [header], [query], and [cookie]. For repeated fields, every
    condition except [absent] matches if any value satisfies it. Construct with
    the helper functions in this module.
    """

    __slots__ = ("_expr",)

    def __init__(self, expr: dict[str, Any]) -> None:
        """Wrap a gateway Interest JSON condition expression."""
        self._expr = expr

    def __repr__(self) -> str:
        """Return a representation for debugging and logs."""
        return f"Cond({self._expr!r})"

    def __eq__(self, other: object) -> bool:
        """Return whether ``other`` represents the same value condition."""
        return isinstance(other, Cond) and other._expr == self._expr

    def __hash__(self) -> int:
        """Return a hash consistent with equality."""
        return hash(repr(self._expr))


def _matchers(what: str, matchers: tuple[Matcher, ...]) -> list[dict[str, Any]]:
    for m in matchers:
        if not isinstance(m, Matcher):
            raise TypeError(f"{what} takes Matchers, not {type(m).__name__}")
    return [m._expr for m in matchers]


def _strings(what: str, values: tuple[str, ...]) -> list[str]:
    for v in values:
        if not isinstance(v, str):
            raise TypeError(f"{what} takes strs, not {type(v).__name__}")
    return list(values)


def all_of(*matchers: Matcher) -> Matcher:
    """Match requests that satisfy all of ``matchers``.

    Matches every request when called with no arguments.
    """
    return Matcher({"all": _matchers("all_of", matchers)})


def any_of(*matchers: Matcher) -> Matcher:
    """Match requests that satisfy at least one of ``matchers``.

    Matches no requests when called with no arguments.
    """
    return Matcher({"anyOf": _matchers("any_of", matchers)})


def not_(matcher: Matcher) -> Matcher:
    """Match requests that do not satisfy ``matcher`` (same as ``~matcher``)."""
    return Matcher({"not": _matchers("not_", (matcher,))[0]})


def service(*services: str) -> Matcher:
    """Match requests routed to any of the given ``services``."""
    return Matcher({"service": _strings("service", services)})


def route(method: Optional[str], template: str) -> Matcher:
    """Match requests routed by the gateway route ``template`` and HTTP ``method``.

    For example, ``route("GET", "/users/{id}")``. Pass ``method=None`` to match
    any HTTP method. Parameter names are ignored during matching, so
    ``/users/{user_id}`` matches the same route as ``/users/{id}``. A method of
    ``"GET"`` matches ``HEAD`` requests too, as for :func:`method`.
    """
    spec: dict[str, Any] = {"template": template}
    if method is not None:
        spec["method"] = method
    return Matcher({"route": spec})


def method(*methods: str) -> Matcher:
    """Match requests using any of the given HTTP ``methods`` (for example, ``"POST"``).

    ``"GET"`` matches ``HEAD`` requests too, since services answer ``HEAD`` with
    the ``GET`` handler; the middleware still sees ``HEAD`` as the request's
    method.
    """
    return Matcher({"method": _strings("method", methods)})


def path(path: str) -> Matcher:
    """Match requests whose path equals ``path``.

    Paths are matched as the gateway router matches them, each segment
    percent-decoded (``/a%3Ab`` is ``/a:b``), so write ``path`` decoded too.
    A trailing slash is ignored, matching the gateway router's behavior.
    """
    return Matcher({"path": {"exact": path}})


def path_prefix(prefix: str) -> Matcher:
    """Match requests whose path starts with ``prefix`` on a segment boundary.

    For example, ``/admin`` matches ``/admin`` and ``/admin/users``, but not
    ``/administrators``. Like :func:`path`, it matches the path with each
    segment percent-decoded, so write ``prefix`` decoded too.
    """
    return Matcher({"path": {"prefix": prefix}})


def path_glob(glob: str) -> Matcher:
    """Match requests whose path matches ``glob``.

    ``*`` matches a single path segment and ``**`` matches zero or more
    segments (for example, ``/users/*/posts/**``). Like :func:`path`, it
    matches the path with each segment percent-decoded, so write ``glob``
    decoded too.
    """
    return Matcher({"path": {"glob": glob}})


def _field(kind: str, name: str, cond: Optional[Cond]) -> Matcher:
    if cond is None:
        cond = present()
    if not isinstance(cond, Cond):
        raise TypeError(f"{kind} takes a Cond, not {type(cond).__name__}")
    return Matcher({kind: {"name": name, "cond": cond._expr}})


def header(name: str, cond: Optional[Cond] = None) -> Matcher:
    """Match requests where header ``name`` satisfies ``cond``.

    When ``cond`` is ``None``, matches if the header is present. Header names
    are case-insensitive; values are compared as sent.
    """
    return _field("header", name, cond)


def query(name: str, cond: Optional[Cond] = None) -> Matcher:
    """Match requests where query parameter ``name`` satisfies ``cond``.

    When ``cond`` is ``None``, matches if the parameter is present. Names are
    case-sensitive; values are percent-decoded before comparison.
    """
    return _field("query", name, cond)


def cookie(name: str, cond: Optional[Cond] = None) -> Matcher:
    """Match requests where cookie ``name`` satisfies ``cond``.

    When ``cond`` is ``None``, matches if the cookie is present. Names are
    case-sensitive; values are compared as sent.
    """
    return _field("cookie", name, cond)


def present() -> Cond:
    """Match when the field is present on the request."""
    return Cond({"present": True})


def absent() -> Cond:
    """Match when the field is absent from the request."""
    return Cond({"absent": True})


def equals(value: str) -> Cond:
    """Match when the field's value equals ``value``."""
    return Cond({"equals": value})


def prefix(prefix: str) -> Cond:
    """Match when the field's value starts with ``prefix`` (for example, ``"Bearer "``)."""
    return Cond({"prefix": prefix})


def one_of(*values: str) -> Cond:
    """Match when the field's value is one of ``values``."""
    return Cond({"oneOf": _strings("one_of", values)})


def regex(pattern: str) -> Cond:
    """Match when ``pattern`` matches the field's entire value.

    Uses RE2 syntax (not Python's ``re``) because Encore evaluates matchers
    before requests reach Python. An invalid pattern causes ``gateway.serve``
    to fail.
    """
    return Cond({"regex": pattern})
