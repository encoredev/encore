"""Typed application secrets declared at module scope.

A ``Secret[str]`` has one of three scopes, selected with ``scope``:

- ``scope="service"`` (default): belongs only to the declaring service.
- ``scope="shared"``: a single secret shared across the app and granted to each
  service that reads it.
- ``scope="global"``: granted to every service without recording per-service
  dependencies.

Each secret name has a single scope across the entire application.

Secret values are strings accessed via ``.value``. Values are resolved once per
process and do not change while the process runs; updated values take effect
when the service restarts. Locally (``encore run``, ``encore test``), an unset
secret returns ``""`` because secrets have no default value until configured.
In all other environments, reading an unset secret raises ``KeyError``.

A shared secret is declared once in the app. Another service that cannot import
the declaring module references it by name using ``Secret[str].named("Name")``.

Typical usage example::

    from encore.secrets import Secret

    api_key = Secret[str]("ApiKey")
    support_email = Secret[str]("SupportEmail", scope="shared")

    # In another service:
    support_email = Secret[str].named("SupportEmail")
"""

from __future__ import annotations

import typing
from collections.abc import Mapping
from typing import TYPE_CHECKING, Any, Generic, Literal, TypeVar

if TYPE_CHECKING:
    from ..env import EnvSet

from ..internal import testscope
from ..internal.lazy import Lazy
from ..internal.runtime import runtime

#: What a secret holds: only str for now. The type argument leaves room for
#: other kinds of value.
_T = TypeVar("_T", bound=str)

_SCOPES = ("service", "shared", "global")


def _check_type(arg: Any) -> None:
    """Raise TypeError unless ``arg``, a secret's type argument, is str."""
    if arg is not str:
        name = getattr(arg, "__name__", repr(arg))
        raise TypeError(
            f"secrets only support str: use Secret[str], not Secret[{name}]"
        )


#: ``typing``'s alias of a subscripted generic class, which typeshed omits.
_GenericAlias: Any = vars(typing)["_GenericAlias"]


class _SecretAlias(_GenericAlias, _root=True):
    """Subscripted ``Secret[T]`` alias whose ``named()`` preserves ``T``."""

    def named(self, name: str) -> Secret[Any]:
        """Reference the shared secret ``name`` declared elsewhere, with this type."""
        # Calling the alias records it as the instance's ``__orig_class__``.
        return self(name, scope="shared")

    def copy_with(self, params: Any) -> _SecretAlias:
        return _SecretAlias(self.__origin__, params)


class _Value:
    """The process value, kept out of repr and instance dictionaries."""

    __slots__ = ("text",)

    def __init__(self, text: str) -> None:
        self.text = text


def _load(name: str) -> _Value | None:
    secret = runtime().secret(name)
    if secret is None:
        return None
    return _Value(secret.get_bytes().decode("utf-8"))


class Secret(Generic[_T]):
    """A typed string secret declared at module scope.

    Must be instantiated with a type argument (currently ``str``). Specify
    ``scope`` when declaring a shared or global secret.

    Example::

        api_key = Secret[str]("ApiKey")
        support_email = Secret[str]("SupportEmail", scope="shared")
        payments_key = Secret[str](
            "PaymentsKey",
            description="Issued by Acme Pay. Rotate it in their portal under Settings -> API.",
        )

        # In another service:
        support_email = Secret[str].named("SupportEmail")
    """

    def __class_getitem__(cls, item: Any) -> Any:
        """Return a parameterized ``Secret[str]`` alias whose ``named`` keeps the type.

        Raises:
            TypeError: If the type argument is not ``str``.
        """
        alias = super().__class_getitem__(item)  # type: ignore[misc]
        args = typing.get_args(alias)
        # A type variable is a generic alias's parameter, not a secret's type.
        if not isinstance(args[0], TypeVar):
            _check_type(args[0])
        return _SecretAlias(typing.get_origin(alias), args)

    def __init__(
        self,
        name: str,
        *,
        scope: Literal["service", "shared", "global"] = "service",
        description: str | None = None,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare a secret at module scope.

        Args:
            name: The secret's name as a string literal. Instantiate with the
                type argument: ``Secret[str]("ApiKey")``.
            scope: Ownership scope as a string literal: ``"service"`` (the
                declaring service only), ``"shared"`` (shared across services
                that read it), or ``"global"`` (available to every service).
            description: Optional explanation of what the secret is for, who
                issues it, and how to rotate it, shown in secret management UIs.
                Must be a string literal so Encore's static analyzer can read it.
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
                f"secret {name!r}: invalid scope {scope!r}; expected one of {list(_SCOPES)!r}"
            )
        self._name = name
        # A secret name has one scope across the app, so every scope reads
        # the secret by name alone.
        self._handle = Lazy(lambda: _load(name))

    @classmethod
    def named(cls, name: str) -> Secret[_T]:
        """Reference a shared secret declared elsewhere in the app (in any language).

        A shared secret is declared once. Another service that cannot import
        the declaration binds it by name at module scope:
        ``Secret[str].named("ApiKey")``. Reading ``value`` grants the calling
        service access to the secret.

        Args:
            name: The shared secret's name as a string literal.
        """
        return cls(name, scope="shared")

    @property
    def name(self) -> str:
        """The name the secret was declared with."""
        return self._name

    @property
    def value(self) -> str:
        """Return the secret's string value (or ``""`` locally if unset).

        Locally (``encore run``, ``encore test``), secrets have no value until
        configured, so reading an unset secret returns ``""``. In deployed
        environments, Encore supplies every secret a service uses, so reading
        an unset secret raises ``KeyError``.

        A variable type annotation alone does not supply the type argument;
        instantiate with ``Secret[str](name)``.

        Raises:
            TypeError: If the secret was declared without a type argument.
            KeyError: If the secret is not set in a non-local environment.
            UnicodeDecodeError: If the secret value is not valid UTF-8.
        """
        # __class_getitem__ already checked the argument. Only a subscripted
        # declaration sets __orig_class__ on the instance.
        if getattr(self, "__orig_class__", None) is None:
            raise TypeError(
                f"Secret({self._name!r}) was declared without a type argument; "
                f"use Secret[str]({self._name!r})"
            )
        # The value the test gave it, under test.
        if testscope.testing() and (test := testscope.current()) is not None:
            value = test._core().secret(self._name)
            if value is not None:
                return value.decode("utf-8")
        secret = self._handle.get()
        if secret is None:
            # Unset locally: it reads as one set empty.
            if runtime().unset_secrets_read_empty():
                return ""
            raise KeyError(f'secret "{self._name}" is not set')
        return secret.text

    def __repr__(self) -> str:
        """Return a redacted representation showing only the secret's name."""
        return f"Secret({self._name!r}: *********)"


def _config_field(name: str) -> Secret[str]:
    """Return the Secret handle for a config's secret field."""
    return Secret[str](name)


class OptionalSecret(Generic[_T]):
    """An optional typed string secret declared at module scope.

    Unlike :class:`Secret`, an ``OptionalSecret`` may be left unset in
    environments not matched by ``required_in``. Reading ``.value`` returns
    ``None`` when unset (in both local and deployed environments), and ``str``
    when configured (including an empty string).

    Example::

        slack_webhook = OptionalSecret[str]("SlackWebhook")
        resend_key = OptionalSecret[str]("ResendKey", required_in="production")

        # In another service:
        shared_key = OptionalSecret[str].named("SharedKey")
    """

    def __class_getitem__(cls, item: Any) -> Any:
        """Return a parameterized ``OptionalSecret[str]`` alias whose ``named`` keeps the type.

        Raises:
            TypeError: If the type argument is not ``str``.
        """
        alias = super().__class_getitem__(item)  # type: ignore[misc]
        args = typing.get_args(alias)
        if not isinstance(args[0], TypeVar):
            _check_type(args[0])
        return _SecretAlias(typing.get_origin(alias), args)

    def __init__(
        self,
        name: str,
        *,
        scope: Literal["service", "shared", "global"] = "service",
        description: str | None = None,
        required_in: EnvSet | None = None,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare an optional secret at module scope.

        Args:
            name: The secret's name as a string literal. Instantiate with the
                type argument: ``OptionalSecret[str]("SlackWebhook")``.
            scope: Ownership scope as a string literal: ``"service"`` (the
                declaring service only), ``"shared"`` (shared across services
                that read it), or ``"global"`` (available to every service).
            description: Optional explanation of what the secret is for, shown
                in secret management UIs.
            required_in: Optional envset expression of environments in which
                this secret is still required to be set for deploys (for
                example ``"production"`` or ``"production | name(staging)"``).
                Must be a string literal so Encore's static analyzer can read
                and validate it.
            tags: Optional key-value metadata for Encore policies.

        Raises:
            ValueError: If ``scope`` is not ``"service"``, ``"shared"``, or
                ``"global"``.
        """
        if scope not in _SCOPES:
            raise ValueError(
                f"secret {name!r}: invalid scope {scope!r}; expected one of {list(_SCOPES)!r}"
            )
        self._name = name
        self._handle = Lazy(lambda: _load(name))

    @classmethod
    def named(cls, name: str) -> OptionalSecret[_T]:
        """Reference a shared optional secret declared elsewhere in the app."""
        return cls(name, scope="shared")

    @property
    def name(self) -> str:
        """The name the secret was declared with."""
        return self._name

    @property
    def value(self) -> str | None:
        """Return the secret's string value, or ``None`` if unset.

        Returns ``None`` whenever the secret has no value configured (in both
        local and deployed environments).

        Raises:
            TypeError: If declared without a type argument.
            UnicodeDecodeError: If a configured secret value is not valid UTF-8.
        """
        if getattr(self, "__orig_class__", None) is None:
            raise TypeError(
                f"OptionalSecret({self._name!r}) was declared without a type argument; "
                f"use OptionalSecret[str]({self._name!r})"
            )
        if testscope.testing() and (test := testscope.current()) is not None:
            value = test._core().secret(self._name)
            if value is not None:
                return value.decode("utf-8")
        secret = self._handle.get()
        if secret is None:
            return None
        return secret.text

    def __repr__(self) -> str:
        """Return a redacted representation showing only the secret's name."""
        return f"OptionalSecret({self._name!r}: *********)"


def _optional_config_field(name: str) -> OptionalSecret[str]:
    """Return the OptionalSecret handle for a config's optional secret field."""
    return OptionalSecret[str](name)
