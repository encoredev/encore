"""Shared lazy native-handle access for Redis command families."""

from collections.abc import Callable
from typing import Generic

from ._values import T, validate_decoder

from ...internal.runtime import _native


class CommandInterface:
    """A command family backed by a lazily resolved native database handle."""

    def __init__(self, get_handle: Callable[[], _native.RedisDatabase]) -> None:
        """Initialize a command family without opening a connection.

        Args:
            get_handle: A factory returning the native database handle.
        """
        self._get_handle = get_handle


class TypedCommand(CommandInterface, Generic[T]):
    """A lazy command bound to a value decoder, selected with command[T]."""

    def __init__(
        self,
        get_handle: Callable[[], _native.RedisDatabase],
        value_type: type[T],
    ) -> None:
        """Bind a lazy command to a value decoder.

        Args:
            get_handle: A factory returning the native database handle when
                called.
            value_type: bytes, str, int, float, or a class implementing
                RedisValue. The type selects how stored values are decoded;
                command metadata is unchanged.
        """
        validate_decoder(value_type)
        super().__init__(get_handle)
        self._value_type = value_type
