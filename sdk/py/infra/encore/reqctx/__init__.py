"""Request Context: typed fields that travel with a request across services.

Declare a field once at module scope with its name and value type. Encore's
static analyzer reads declarations, so the name must be a string literal::

    from dataclasses import dataclass
    from encore import reqctx

    @dataclass
    class User:
        id: str
        email: str

    current_user = reqctx.Field[User]("user")

Gateway middleware sets fields on incoming requests with
``req.set(current_user, user)``, and services read them while handling a
request::

    async def orders():
        user = current_user.get()
        if user is None:
            raise HTTPException(401)
        ...

A service can set or clear a field for outbound calls made within a block::

    with current_user.set(User(id="u1", email="u1@example.com")):
        await billing.get("/invoices")

Another service (in any language) can reference a field by name and value type:
``current_user = reqctx.Field[User].named("user")``.

Trust:
    External clients cannot forge fields: Encore strips Request Context headers
    at every entry point and signs them between containers. Services can trust
    the values they read to the same extent they trust other services in the
    app.

Receiving fields:
    Fields travel alongside trace context. ``encore.run`` and Encore's
    ASGI/WSGI middleware (``encore.server.asgi``, ``encore.server.wsgi``)
    extract them. ``encore.start()`` and ``encore.run`` also add an
    extract-only propagator to OpenTelemetry's global propagator, unless
    called with ``tracing=False``, so a server instrumented through
    OpenTelemetry receives them too.

Sending fields:
    Fields are only forwarded to services inside your Encore app, via the HTTP
    client adapters in ``encore.clients``. They are never sent to external
    hosts.

Limits:
    Each field travels in its own header as unpadded base64url-encoded JSON.
    Keep values small: a single field may encode to at most 4 KiB (1 KiB when
    ``pubsub=True``), and all fields on a request may total at most 8 KiB.
    Setting a larger value raises ``ValueError`` immediately at the call site.
"""

from __future__ import annotations

import contextlib
import threading
import typing
from collections.abc import Mapping
from typing import Any, Generator, Generic, Optional, TypeVar

from opentelemetry import context as context_api

from ..internal._instrumentation import sdk_logger
from ..internal import reqfields
from ._json import FieldValueError, from_json, to_json

__all__ = ["Field", "FieldValueError"]

_T = TypeVar("_T")

_log = sdk_logger("encore.reqctx")


#: ``typing``'s alias of a subscripted generic class, which typeshed omits.
_GenericAlias: Any = vars(typing)["_GenericAlias"]


class _FieldAlias(_GenericAlias, _root=True):
    """Subscripted ``Field[T]`` alias whose ``named()`` preserves ``T``."""

    def named(self, name: str) -> Field:
        """Reference the field ``name`` declared elsewhere, with this type."""
        field = self.__origin__._reference(name)
        field.__orig_class__ = self
        return field

    def copy_with(self, params: Any) -> _FieldAlias:
        return _FieldAlias(self.__origin__, params)


class Field(Generic[_T]):
    """A Request Context field holding a value of type ``T``.

    Declare at module scope: ``user = Field[User]("user")``. The type argument
    defines the schema that all references to the field are validated against.
    Supported types match Encore config types: dataclasses, ``TypedDict``,
    ``Enum``, ``Literal``, ``Optional``, ``list[...]``, ``dict[str, ...]``,
    JSON scalars, and ``datetime.timedelta``.
    """

    def __class_getitem__(cls, item: Any) -> Any:
        """Return a parameterized ``Field[T]`` alias whose ``named`` keeps ``T``."""
        alias = super().__class_getitem__(item)  # type: ignore[misc]
        return _FieldAlias(typing.get_origin(alias), typing.get_args(alias))

    def __init__(
        self,
        name: str,
        *,
        pubsub: bool = False,
        trace: bool = False,
        tags: Optional[Mapping[str, str]] = None,
    ) -> None:
        """Declare a Request Context field.

        Args:
            name: Unique kebab-case field name across the app (lowercase
                letters, digits, and hyphens; starting with a letter and ending
                with a letter or digit). Must be a string literal so Encore's
                static analyzer can validate it.
            pubsub: Whether to also propagate this field on Pub/Sub messages
                published while it is set, making it available to receiving
                handlers. Limits the encoded value to 1 KiB (GCP Pub/Sub's
                attribute limit).
            trace: Whether to record the JSON-encoded value on request spans as
                ``encore.ctx.<name>``. Useful for identifiers such as tenant
                IDs; never enable for secrets.
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).
        """
        self._name = name
        reqfields.declare(name, reqfields.Config(pubsub=pubsub, trace=trace))

    @classmethod
    def named(cls, name: str) -> Field[Any]:
        """Reference a field declared elsewhere in the app (in any language).

        Provide the value type so Encore can check it against the declaration:
        ``Field[User].named("user")``. The field inherits ``pubsub`` and
        ``trace`` settings from its declaration.
        """
        return cls._reference(name)

    @classmethod
    def _reference(cls, name: str) -> Field[Any]:
        field = cls.__new__(cls)
        field._name = name
        return field

    @property
    def name(self) -> str:
        """The name the field was declared with."""
        return self._name

    def _type(self) -> Any:
        args = typing.get_args(getattr(self, "__orig_class__", None))
        return args[0] if args else Any

    def get(self, context: Optional[context_api.Context] = None) -> Optional[_T]:
        """Return the field's value in ``context`` (or the current context), or ``None`` if unset.

        Decodes a fresh value on each call so callers may safely mutate it. If
        the stored value cannot be decoded as ``T`` (for example, due to a type
        mismatch between services), logs a warning once and returns ``None``.
        """
        value = reqfields.current(context).get(self._name)
        if value is None:
            return None
        tp = self._type()
        try:
            return from_json(tp, reqfields.decode(value))
        except (ValueError, FieldValueError) as error:
            _log_undecodable(self._name, tp, error)
            return None

    def context(
        self, value: _T, context: Optional[context_api.Context] = None
    ) -> context_api.Context:
        """Return a copy of ``context`` (or the current context) with this field set to ``value``.

        Use this when passing OpenTelemetry contexts explicitly; use :meth:`set`
        to attach the updated context to the current execution scope.

        Raises:
            TypeError: If ``value`` is not a supported field type.
            ValueError: If ``value`` exceeds the size limit or contains ``NaN``
                or infinite floats (which are not valid JSON).
        """
        try:
            encoded = reqfields.encode(to_json(value))
        except TypeError as error:
            raise TypeError(f"reqctx: field {self._name!r}: {error}") from None
        except ValueError as error:
            raise ValueError(f"reqctx: field {self._name!r}: {error}") from None
        try:
            return reqfields.with_value(self._name, encoded, context)
        except ValueError as error:
            raise ValueError(f"reqctx: field {self._name!r}: value {error}") from None

    @contextlib.contextmanager
    def set(self, value: _T) -> Generator[None, None, None]:
        """Set this field to ``value`` for the duration of the ``with`` block and its outbound calls.

        Raises:
            TypeError: If ``value`` is not a supported field type.
            ValueError: If the encoded value exceeds 4 KiB (1 KiB when
                ``pubsub=True``), causes total request fields to exceed 8 KiB,
                or contains ``NaN`` or infinite floats.
        """
        token = context_api.attach(self.context(value))
        try:
            yield
        finally:
            context_api.detach(token)

    @contextlib.contextmanager
    def unset(self) -> Generator[None, None, None]:
        """Clear this field for the duration of the ``with`` block and its outbound calls."""
        token = context_api.attach(reqfields.without(self._name))
        try:
            yield
        finally:
            context_api.detach(token)

    def __repr__(self) -> str:
        """Return ``Field('name')``."""
        return f"Field({self._name!r})"


_logged: set = set()
_logged_lock = threading.Lock()


def _log_undecodable(name: str, tp: Any, error: Exception) -> None:
    key = (name, repr(tp))
    with _logged_lock:
        if key in _logged:
            return
        _logged.add(key)
    _log.warning(
        "encore: cannot decode Request Context field %r as %r (treating as unset): %s",
        name,
        tp,
        error,
    )
