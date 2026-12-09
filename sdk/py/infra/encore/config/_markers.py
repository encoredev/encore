"""Validation constraint markers for config fields, attached via ``Annotated``.

Encore's parser reads these markers from type annotations to narrow the
generated config schema, rejecting invalid values before the service starts.
At runtime, they are inert metadata markers.
"""

from __future__ import annotations

from typing import Union


class _Bound:
    """Base class for single-argument validation constraints."""

    __slots__ = ("value",)

    def __init__(self, value: Union[int, float, str]) -> None:
        """Create a constraint with the given bound or pattern.

        Args:
            value: The bound, item count, or regex pattern for this constraint.
        """
        self.value = value

    def __repr__(self) -> str:
        return f"{type(self).__name__}({self.value!r})"

    def __eq__(self, other: object) -> bool:
        return type(other) is type(self) and other.value == self.value  # type: ignore[attr-defined]

    def __hash__(self) -> int:
        return hash((type(self), self.value))


class Min(_Bound):
    """Inclusive minimum value for an ``int`` or ``float``: ``Annotated[int, Min(1)]``."""


class Max(_Bound):
    """Inclusive maximum value for an ``int`` or ``float``: ``Annotated[int, Max(500)]``."""


class MinLen(_Bound):
    """Minimum character length for a ``str``: ``Annotated[str, MinLen(3)]``."""


class MaxLen(_Bound):
    """Maximum character length for a ``str``: ``Annotated[str, MaxLen(64)]``."""


class Pattern(_Bound):
    """Regular expression that a ``str`` must match: ``Annotated[str, Pattern("^[A-Z]+$")]``."""


class MinItems(_Bound):
    """Minimum number of items in a ``list``: ``Annotated[list[str], MinItems(1)]``."""


class MaxItems(_Bound):
    """Maximum number of items in a ``list``: ``Annotated[list[str], MaxItems(10)]``."""
