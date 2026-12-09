"""Serialize and deserialize Request Context field values as JSON.

Field values cross service and language boundaries as JSON validated against
the schema Encore's parser derives from the declared type, following the same
type rules as Encore config. Deserialization therefore reuses the config
builder.
"""

from __future__ import annotations

import dataclasses
import enum
from datetime import timedelta
from typing import Any, List, Mapping

from ..config._build import _Builder


class FieldValueError(ValueError):
    """Raised when a Request Context field value does not match its expected type."""


class _FieldBuilder(_Builder):
    def __init__(self) -> None:
        super().__init__("")

    def fail(self, path: List[str], why: str) -> Exception:
        where = ".".join(path) if path else "the value"
        return FieldValueError(f"{where} {why}")


def from_json(tp: Any, data: Any) -> Any:
    """Decode a field's JSON ``data`` into an instance of ``tp``.

    Raises:
        FieldValueError: If ``data`` does not match ``tp``.
    """
    return _FieldBuilder().build(tp, data, [], {})


def to_json(value: Any) -> Any:
    """Convert ``value`` into a JSON-serializable structure.

    Raises:
        TypeError: If ``value`` contains an unsupported type.
    """
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, enum.Enum):
        return to_json(value.value)
    if isinstance(value, timedelta):
        return _duration(value)
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return {
            f.name: to_json(getattr(value, f.name)) for f in dataclasses.fields(value)
        }
    if isinstance(value, Mapping):
        out = {}
        for key, item in value.items():
            if not isinstance(key, str):
                raise TypeError(
                    f"mapping keys must be strings, not {type(key).__name__}"
                )
            out[key] = to_json(item)
        return out
    if isinstance(value, (list, tuple)):
        return [to_json(item) for item in value]
    raise TypeError(f"cannot encode {type(value).__name__} as JSON")


def _duration(value: timedelta) -> str:
    """Format ``value`` as a Go-style duration string."""
    micros = (value.days * 86400 + value.seconds) * 1_000_000 + value.microseconds
    if micros < 0:
        raise TypeError("duration cannot be negative")
    if micros % 1_000_000 == 0:
        return f"{micros // 1_000_000}s"
    return f"{micros}us"
