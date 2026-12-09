"""Application config: typed configuration values read by a service.

Values are defined in TOML or JSON files alongside your code and can update
while the app is running.

Typical usage example::

    from dataclasses import dataclass
    from datetime import timedelta
    from typing import Annotated

    from encore.config import Config, Max, Min
    from encore.secrets import Secret


    @dataclass
    class Checkout:
        max_items: Annotated[int, Min(1), Max(500)]
        payment_timeout: timedelta = timedelta(seconds=90)
        stripe_key: Secret[str] = Secret[str]("StripeKey")


    checkout = Config[Checkout]("checkout")

    limit = checkout.value.max_items

Scope:
    A config's ``scope`` determines which services can access it, just like
    secrets. Service-scoped config (the default, ``scope="service"``) belongs
    to the declaring service, holds its own value, and must be declared inside
    a service. Shared config (``scope="shared"``) has a single value for the
    whole app, and Encore tracks every service that reads it. Global config
    (``scope="global"``) also has a single value for the whole app and is
    available to every service without recording dependencies. Each config name
    has a single scope across the app, so a name declared as shared or global
    cannot also be declared as service-scoped.

Values:
    ``value`` returns a typed snapshot and never fails at runtime because the
    runtime validates values against the schema before the service starts.
    Encore derives the schema from your type annotation: a dataclass,
    ``TypedDict``, or ``Enum`` composed of ``str``, ``int``, ``float``,
    ``bool``, ``Literal``, ``Optional``, ``list``, ``dict[str, ...]``,
    ``typing.Any``, and ``datetime.timedelta`` (written as duration strings
    such as ``"30s"``). Optional fields and dataclass fields with defaults may
    be omitted. Validation constraints are attached via ``Annotated`` markers:
    ``Min``, ``Max``, ``MinLen``, ``MaxLen``, ``Pattern``, ``MinItems``, and
    ``MaxItems``.

    A field typed as ``Secret`` references a secret rather than a literal
    value, with its default naming the secret (for example,
    ``api_key: Secret[str] = Secret[str]("StripeKey")``). The secret inherits
    the config's scope (service, shared, or global) and must still be declared
    in code with that scope.

Changes:
    Config values can change at runtime — either from editing config files
    during ``encore run`` or from updates in Encore Cloud. Each access to
    ``value`` returns the latest snapshot; bind it to a local variable if you
    need a consistent snapshot across multiple reads. :meth:`Config.on_change`
    invokes a callback on a background thread whenever the value updates,
    coalescing rapid updates to the latest value.

Files:
    Config values live in files named after the config, such as
    ``checkout.config.toml`` (or ``.json``), next to the declaring service's
    ``encore.service.json`` (or next to ``encore.app.json`` for shared and
    global configs). Environment overlays override values selectively:
    ``checkout.production.config.toml`` for an environment type,
    ``checkout.@prod-eu.config.toml`` for a specific environment, and
    ``checkout.user.config.toml`` for local developer overrides during
    ``encore run`` (gitignored and never loaded in tests).

Tests:
    Under ``encore test``, configs use their ``test`` overlay values.
"""

from __future__ import annotations

import json
import threading
from collections.abc import Mapping
from typing import (
    Any,
    Callable,
    Generic,
    Literal,
    Optional,
    Tuple,
    TypeVar,
    get_args,
)

from ..internal._instrumentation import sdk_logger
from ..internal import testscope
from ..internal.lazy import Lazy
from ..internal.runtime import _native, runtime
from ._build import ConfigMismatchError, build
from ._markers import Max, MaxItems, MaxLen, Min, MinItems, MinLen, Pattern

__all__ = [
    "Config",
    "ConfigMismatchError",
    "Max",
    "MaxItems",
    "MaxLen",
    "Min",
    "MinItems",
    "MinLen",
    "Pattern",
]

_T = TypeVar("_T")

_log = sdk_logger("encore.config")

#: How long a change listener waits for a new value before looking again
#: whether it has been stopped.
_POLL = 0.5


_SCOPES = ("service", "shared", "global")


def _load(name: str) -> Optional[_native.Config]:
    """The runtime's handle on the config ``name``.

    A config name has one scope across the app, so the name alone says which.
    """
    return runtime().config(name)


class Config(Generic[_T]):
    """A typed configuration declaration loaded from config files.

    Declare at module scope with a type argument and name, specifying ``scope``
    if the config is shared or global. Service-scoped configs must be declared
    inside a service.

    Example::

        checkout = Config[Checkout]("checkout")
        flags = Config[Flags]("flags", scope="shared")
    """

    def __init__(
        self,
        name: str,
        *,
        scope: Literal["service", "shared", "global"] = "service",
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare a config at module scope.

        Args:
            name: The config's identifier name as a string literal. Instantiate
                with a type argument, such as ``Config[Checkout]("checkout")``.
            scope: Ownership scope as a string literal: ``"service"`` (the
                declaring service only), ``"shared"`` (shared across services
                that read it), or ``"global"`` (available to every service).
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).

        Raises:
            ValueError: If ``scope`` is not ``"service"``, ``"shared"``, or
                ``"global"``.
        """
        if scope not in _SCOPES:
            raise ValueError(
                f"config {name!r}: invalid scope {scope!r}; expected one of {list(_SCOPES)!r}"
            )
        self._name = name
        self._handle = Lazy(lambda: _load(name))
        self._lock = threading.Lock()
        # The value built for a revision: (revision, value).
        self._built: Optional[Tuple[int, Any]] = None

    @property
    def name(self) -> str:
        """The name the config was declared with."""
        return self._name

    def _type(self) -> Any:
        args = get_args(getattr(self, "__orig_class__", None))
        if not args:
            raise TypeError(
                "Use Config[T](name) with the config's type, such as "
                f"Config[Checkout]({self._name!r})"
            )
        return args[0]

    @property
    def value(self) -> _T:
        """Return the current config value as an instance of its declared type.

        Returns a cached snapshot for the current revision; every read shares
        the same snapshot until the config updates.

        Raises:
            TypeError: If the config was declared without a type argument.
            ConfigMismatchError: If the runtime value does not match the Python
                type despite passing schema validation (an Encore bug).
        """
        tp = self._type()
        # The value the test gave it, under test.
        if testscope.testing() and (test := testscope.current()) is not None:
            given = test._configs.get(self._name)
            if given is not None:
                return given[0]
        handle = self._handle.get()
        if handle is None:
            # The runtime has no value for it: the type's defaults are it.
            return self._value_of(tp, -1, "{}")
        revision, text = handle.current()
        return self._value_of(tp, revision, text)

    def _value_of(self, tp: Any, revision: int, text: str) -> Any:
        """The value of one revision, built once for it."""
        built = self._built
        if built is not None and built[0] == revision:
            return built[1]
        result = build(tp, json.loads(text), self._name)
        with self._lock:
            # Another thread may have built this revision meanwhile: one
            # revision is one snapshot.
            if self._built is not None and self._built[0] == revision:
                return self._built[1]
            # Only a newer revision replaces the snapshot: a listener may
            # build one that the value has since moved on from.
            if self._built is None or self._built[0] < revision:
                self._built = (revision, result)
        return result

    def on_change(self, fn: Callable[[_T], None]) -> Callable[[], None]:
        """Register a callback invoked whenever the config value changes.

        Rapid updates are coalesced so ``fn`` receives the latest value. ``fn``
        runs on a dedicated background thread and should return quickly.
        Exceptions raised by ``fn`` are logged without stopping future
        notifications.

        Returns:
            A callable that unsubscribes the listener when called.
        """
        stop = threading.Event()
        handle = self._handle.get()
        if handle is None:
            # Nothing gives it a new value.
            return stop.set
        tp = self._type()
        seen, _ = handle.current()

        def listen() -> None:
            nonlocal seen
            while not stop.is_set():
                got = handle.wait(seen, _POLL)
                if got is None or stop.is_set():
                    continue
                # The revision waited for, not the value now: that may be a
                # later one, which the next wait returns.
                seen, text = got
                try:
                    fn(self._value_of(tp, seen, text))
                except Exception:
                    _log.exception("config %r: change listener failed", self._name)

        threading.Thread(
            target=listen, name=f"encore-config-{self._name}", daemon=True
        ).start()
        return stop.set

    def __repr__(self) -> str:
        """Return a representation containing the config's name, not its value."""
        return f"Config({self._name!r})"
