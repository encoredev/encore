"""Build typed Python config objects from schema-validated runtime values.

The runtime supplies values already validated against the schema that Encore's
parser derived from the same type hints. A mismatch here therefore indicates a
disagreement between Encore's parser and this SDK, which is reported as an
Encore bug.
"""

from __future__ import annotations

import dataclasses
import enum
import re
import sys
import types
import typing
from datetime import timedelta
from typing import Any, Dict, List, Optional, Tuple, Union

import typing_extensions

from ..secrets import OptionalSecret, Secret, _config_field, _optional_config_field

#: The key of the placeholder a secret field's value is, as the runtime puts it:
#: ``{"$encore_secret": "<name>"}``. The name alone says which secret it is: a
#: secret's name has one scope across the app.
PLACEHOLDER_KEY = "$encore_secret"

_UNION_TYPES: Tuple[Any, ...] = (Union,)
if sys.version_info >= (3, 10):
    _UNION_TYPES = (Union, types.UnionType)

_NONE = type(None)


def _forms(name: str) -> Tuple[Any, ...]:
    """Return the special form ``name`` from ``typing`` and ``typing_extensions``."""
    return _distinct(
        getattr(typing, name, None), getattr(typing_extensions, name, None)
    )


def _distinct(*forms: Any) -> Tuple[Any, ...]:
    out: List[Any] = []
    for f in forms:
        if f is not None and all(f is not g for g in out):
            out.append(f)
    return tuple(out)


_LITERAL = _forms("Literal")
_ANNOTATED = _forms("Annotated")
_KEY_MARKS = _forms("Required") + _forms("NotRequired")


class ConfigMismatchError(RuntimeError):
    """Raised when a config value does not match its declared Python type.

    Because the runtime already validated the value against the schema Encore
    derived from the type, this indicates a mismatch between Encore's parser
    and the Python SDK (a bug in Encore rather than in application code).
    """


class _Builder:
    def __init__(self, config: str) -> None:
        self.config = config

    def fail(self, path: List[str], why: str) -> Exception:
        where = ".".join(path) if path else "the value"
        return ConfigMismatchError(
            f"config {self.config!r}: {where} {why}. The value satisfied the schema Encore "
            "derived from the type, so the parser and SDK disagree (this is a bug in Encore)"
        )

    def build(self, tp: Any, data: Any, path: List[str], tvars: Dict[Any, Any]) -> Any:
        if isinstance(tp, typing.TypeVar):
            if tp not in tvars:
                raise self.fail(path, f"has unbound type variable {tp}")
            return self.build(tvars[tp], data, path, tvars)

        origin = typing.get_origin(tp)
        args = typing.get_args(tp)

        if origin in _ANNOTATED or origin in _KEY_MARKS:
            return self.build(args[0], data, path, tvars)
        if origin in _UNION_TYPES:
            return self.union(args, data, path, tvars)
        if origin in _LITERAL:
            if data not in args:
                raise self.fail(path, f"is {data!r}, not one of {list(args)!r}")
            return data
        if origin in (list, List):
            if not isinstance(data, list):
                raise self.fail(path, "is not a list")
            (item,) = args or (Any,)
            return [
                self.build(item, x, [*path, f"[{i}]"], tvars)
                for i, x in enumerate(data)
            ]
        if origin in (dict, Dict):
            if not isinstance(data, dict):
                raise self.fail(path, "is not a mapping")
            value_type = args[1] if len(args) == 2 else Any
            return {
                k: self.build(value_type, v, [*path, str(k)], tvars)
                for k, v in data.items()
            }
        if origin is Secret:
            return self.secret(data, path, optional=False)
        if origin is OptionalSecret:
            return self.secret(data, path, optional=True)

        if tp is Any:
            return data
        if tp is Secret:
            return self.secret(data, path, optional=False)
        if tp is OptionalSecret:
            return self.secret(data, path, optional=True)
        if tp is bool:
            if not isinstance(data, bool):
                raise self.fail(path, "is not a boolean")
            return data
        if tp is int:
            if not isinstance(data, int) or isinstance(data, bool):
                raise self.fail(path, "is not an integer")
            return data
        if tp is float:
            if not isinstance(data, (int, float)) or isinstance(data, bool):
                raise self.fail(path, "is not a number")
            return float(data)
        if tp is str:
            if not isinstance(data, str):
                raise self.fail(path, "is not a string")
            return data
        if tp is timedelta:
            if not isinstance(data, str):
                raise self.fail(path, "is not a duration string")
            duration = parse_duration(data)
            if duration is None:
                raise self.fail(path, f"is not a valid duration: {data!r}")
            return duration

        cls = origin if origin is not None else tp
        if isinstance(cls, type) and issubclass(cls, enum.Enum):
            try:
                return cls(data)
            except ValueError:
                raise self.fail(
                    path, f"is {data!r}, not a member of {cls.__name__}"
                ) from None
        if isinstance(cls, type) and dataclasses.is_dataclass(cls):
            return self.dataclass(cls, args, data, path, tvars)
        if typing_extensions.is_typeddict(cls):
            return self.typeddict(cls, data, path, tvars)
        raise self.fail(path, f"has unsupported type {tp!r}")

    def union(
        self, args: Tuple[Any, ...], data: Any, path: List[str], tvars: Dict[Any, Any]
    ) -> Any:
        if data is None:
            if _NONE in args:
                return None
            raise self.fail(path, "is None")
        members = [a for a in args if a is not _NONE]
        if len(members) == 1:
            return self.build(members[0], data, path, tvars)
        if all(typing.get_origin(m) in _LITERAL for m in members):
            values = [v for m in members for v in typing.get_args(m)]
            if data not in values:
                raise self.fail(path, f"is {data!r}, not one of {values!r}")
            return data
        # Dataclasses or TypedDicts told apart by a tag field of a `Literal` of
        # their own, as the parser tells them apart for the schema.
        if isinstance(data, dict):
            for member in members:
                cls = typing.get_origin(member) or member
                is_dataclass = isinstance(cls, type) and dataclasses.is_dataclass(cls)
                if not (is_dataclass or typing_extensions.is_typeddict(cls)):
                    continue
                hints = typing.get_type_hints(cls, include_extras=True)
                for name, hint in hints.items():
                    hint = _unwrap(hint)
                    if typing.get_origin(hint) in _LITERAL:
                        tag = typing.get_args(hint)
                        if len(tag) == 1 and name in data and data[name] == tag[0]:
                            return self.build(member, data, path, tvars)
        raise self.fail(path, "does not match any type in the union")

    def secret(self, data: Any, path: List[str], *, optional: bool = False) -> Any:
        name = data.get(PLACEHOLDER_KEY) if isinstance(data, dict) else None
        if not isinstance(name, str) or not name or len(data) != 1:
            # Never say what the value is: it may be a pasted secret.
            raise self.fail(path, "is a secret field missing the runtime placeholder")
        return _optional_config_field(name) if optional else _config_field(name)

    def dataclass(
        self,
        cls: Any,
        args: Tuple[Any, ...],
        data: Any,
        path: List[str],
        tvars: Dict[Any, Any],
    ) -> Any:
        if not isinstance(data, dict):
            raise self.fail(path, f"is not a mapping of fields for {cls.__name__}")
        params = getattr(cls, "__parameters__", ())
        if args:
            tvars = {**tvars, **dict(zip(params, args))}
        hints = typing.get_type_hints(cls, include_extras=True)
        known = set()
        kwargs = {}
        for field in dataclasses.fields(cls):
            if not field.init:
                continue
            known.add(field.name)
            hint = hints.get(field.name, Any)
            if field.name in data:
                kwargs[field.name] = self.build(
                    hint, data[field.name], [*path, field.name], tvars
                )
            elif (
                field.default is not dataclasses.MISSING
                or field.default_factory is not dataclasses.MISSING  # type: ignore[misc]
            ):
                continue
            elif _optional(hint):
                # A config file can't write `None`: a field left out is it.
                kwargs[field.name] = None
            else:
                raise self.fail([*path, field.name], "is missing")
        extra = set(data) - known
        if extra:
            raise self.fail(
                path, f"has unexpected fields for {cls.__name__}: {sorted(extra)}"
            )
        return cls(**kwargs)

    def typeddict(
        self, cls: Any, data: Any, path: List[str], tvars: Dict[Any, Any]
    ) -> Any:
        if not isinstance(data, dict):
            raise self.fail(path, f"is not a mapping of keys for {cls.__name__}")
        hints = typing.get_type_hints(cls, include_extras=True)
        # `__required_keys__` has each class's totality right, but misses a
        # `Required` or `NotRequired` written in a string annotation (as
        # `from __future__ import annotations` makes them all): the resolved
        # hints say those.
        required = set(getattr(cls, "__required_keys__", hints))
        for name, hint in hints.items():
            marks = _marks(hint)
            if "NotRequired" in marks:
                required.discard(name)
            elif "Required" in marks:
                required.add(name)
        out = {}
        for name, hint in hints.items():
            if name in data:
                out[name] = self.build(hint, data[name], [*path, name], tvars)
            elif _optional(hint):
                if name in required:
                    out[name] = None
            elif name in required:
                raise self.fail([*path, name], "is missing")
        extra = set(data) - set(hints)
        if extra:
            raise self.fail(
                path, f"has unexpected keys for {cls.__name__}: {sorted(extra)}"
            )
        return out


def _unwrap(hint: Any) -> Any:
    """Unwrap ``Annotated``, ``Required``, and ``NotRequired`` from ``hint``."""
    while typing.get_origin(hint) in _ANNOTATED + _KEY_MARKS:
        hint = typing.get_args(hint)[0]
    return hint


def _marks(hint: Any) -> List[str]:
    """Return the ``Required``/``NotRequired`` qualifiers wrapping ``hint``."""
    out = []
    while typing.get_origin(hint) in _ANNOTATED + _KEY_MARKS:
        origin = typing.get_origin(hint)
        if origin in _forms("Required"):
            out.append("Required")
        elif origin in _forms("NotRequired"):
            out.append("NotRequired")
        hint = typing.get_args(hint)[0]
    return out


def _optional(hint: Any) -> bool:
    hint = _unwrap(hint)
    return typing.get_origin(hint) in _UNION_TYPES and _NONE in typing.get_args(hint)


def build(tp: Any, data: Any, config: str) -> Any:
    """Build ``tp`` from ``data``, the validated value of config ``config``."""
    return _Builder(config).build(tp, data, [], {})


_DURATION = re.compile(r"^([0-9]+(\.[0-9]+)?(ns|us|µs|ms|s|m|h))+$")
_TERM = re.compile(r"([0-9]+(?:\.[0-9]+)?)(ns|us|µs|ms|s|m|h)")
_UNIT_SECONDS = {
    "ns": 1e-9,
    "us": 1e-6,
    "µs": 1e-6,
    "ms": 1e-3,
    "s": 1.0,
    "m": 60.0,
    "h": 3600.0,
}


def parse_duration(text: str) -> Optional[timedelta]:
    """Parse a Go-style duration string (e.g. ``"1h30m"``, ``"250ms"``, ``"1.5s"``).

    Returns ``None`` if ``text`` is not a valid duration. Sub-microsecond
    precision is truncated.
    """
    if not _DURATION.match(text):
        return None
    # Summed in whole nanoseconds, so that "1.1s" is not 1.0999… seconds.
    total_ns = 0
    for number, unit in _TERM.findall(text):
        whole, _, frac = number.partition(".")
        scale = round(_UNIT_SECONDS[unit] * 1e9)
        total_ns += int(whole) * scale
        if frac:
            total_ns += int(frac) * scale // (10 ** len(frac))
    return timedelta(microseconds=total_ns // 1000)
