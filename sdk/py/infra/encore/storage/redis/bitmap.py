"""Redis commands for bits stored in binary strings.

Keys are strings without Encore prefixes. Bit offsets are zero-based. Range
commands describe whether their offsets address bytes or individual bits; these
commands do not decode stored values.
"""

from __future__ import annotations

import sys
from collections.abc import Callable
from typing import Any, Literal, Optional

if sys.version_info >= (3, 11):
    from typing import Self
else:  # pragma: no cover - older Pythons
    from typing_extensions import Self

from ...tracing._context import active_ctx_bytes
from ._base import CommandInterface


class BitfieldRo:
    """Builder for read-only bitfield operations (``BITFIELD_RO``).

    Add reads with :meth:`get`, then execute with ``await invoke()`` or queue
    on a pipeline or transaction with ``queue()``.
    """

    _native = "bitmap_bitfield_ro"

    def __init__(self, get_handle: Callable[[], Any], key: str) -> None:
        """Initialize a bitfield builder targeting ``key``."""
        self._get_handle = get_handle
        self._key = key
        self._ops: list[str] = []
        self._queued: Callable[[Any], Any] | None = None

    def _queue_on(self, queued: Callable[[Any], Any]) -> None:
        self._queued = queued

    def get(self, type: str, offset: int | str) -> Self:
        """Read an integer of ``type`` (e.g. ``"u8"``, ``"i5"``, up to ``"i64"``/``"u63"``).

        ``offset`` is a bit offset, or ``"#n"`` for the ``n``-th integer of
        ``type``'s width.
        """
        self._ops += ["GET", type, str(offset)]
        return self

    async def invoke(self) -> list[Optional[int]]:
        """Execute all added operations in order as a single command.

        Returns:
            One value per ``get``, ``set``, and ``incrby`` in order, with
            ``None`` for operations aborted by ``overflow("fail")``.
        """
        return await getattr(self._get_handle(), self._native)(
            self._key, list(self._ops), source=active_ctx_bytes()
        )

    def queue(self) -> Any:
        """Queue these operations as one command on the pipeline or transaction and return a :class:`Queued`."""
        if self._queued is None:
            raise TypeError(
                "queue() is only valid on a bitfield created from a pipeline or transaction"
            )
        return self._queued(self.invoke)


class Bitfield(BitfieldRo):
    """Builder for read-write bitfield operations (``BITFIELD``).

    Reads and writes arbitrary-width integers (up to 64 bits) at any bit
    offset. Add operations, then execute with ``await invoke()`` or queue on a
    pipeline or transaction with ``queue()``.
    """

    _native = "bitmap_bitfield"

    def set(self, type: str, offset: int | str, value: int) -> Self:
        """Set the integer of ``type`` at ``offset`` to ``value``, returning its previous value."""
        self._ops += ["SET", type, str(offset), str(int(value))]
        return self

    def incrby(self, type: str, offset: int | str, increment: int) -> Self:
        """Add ``increment`` to the integer at ``offset``, returning the new value."""
        self._ops += ["INCRBY", type, str(offset), str(int(increment))]
        return self

    def overflow(self, mode: Literal["wrap", "sat", "fail"]) -> Self:
        """Set overflow behavior for subsequent ``set`` and ``incrby`` operations.

        Modes: ``"wrap"`` (wrap around, default), ``"sat"`` (clamp to min/max),
        or ``"fail"`` (skip the write and return ``None``).
        """
        self._ops += ["OVERFLOW", mode.upper()]
        return self


class ReadOnlyInterface(CommandInterface):
    """Commands available through a read-only database handle."""

    def bitfield_ro(self, key: str, /) -> BitfieldRo:
        """Return a read-only :class:`BitfieldRo` builder for ``key``."""
        return BitfieldRo(self._get_handle, key)

    async def bitcount(
        self,
        key: str,
        *,
        start: int | None = None,
        end: int | None = None,
        unit: str | None = None,
    ) -> int:
        """Count set bits in a string or an inclusive range.

        Args:
            key: The database key, without an Encore key prefix.
            start: The inclusive start in the selected unit; negative offsets
                count from the end.
            end: The inclusive end in the selected unit; negative offsets count
                from the end. Supply start and end together.
            unit: BYTE (default) or BIT, case-insensitively. Requires start and
                end.

        Returns:
            The number of bits equal to one; zero for a missing key.

        Raises:
            EncoreError: Redis rejects the command or the request fails.
        """
        return await self._get_handle().bitmap_bitcount(
            key, start=start, end=end, unit=unit, source=active_ctx_bytes()
        )

    async def bitpos(
        self,
        key: str,
        bit: bool,
        *,
        start: int | None = None,
        end: int | None = None,
        unit: str | None = None,
    ) -> int:
        """Find the first occurrence of a bit in a string.

        Args:
            key: The database key, without an Encore key prefix.
            bit: The bit to find: False for zero or True for one.
            start: The inclusive start in the selected unit; negative offsets
                count from the end.
            end: The inclusive end in the selected unit; negative offsets count
                from the end. Requires start.
            unit: BYTE (default) or BIT, case-insensitively. Requires start and
                end.

        Returns:
            The absolute bit offset, or -1 if no matching bit is found. When
            searching for zero without an explicit end, Redis treats the string
            as padded with zero bits.

        Raises:
            EncoreError: Redis rejects the command or the request fails.
        """
        return await self._get_handle().bitmap_bitpos(
            key, bit, start=start, end=end, unit=unit, source=active_ctx_bytes()
        )

    async def getbit(self, key: str, offset: int) -> int:
        """Read a bit at an offset in a string.

        Args:
            key: The database key, without an Encore key prefix.
            offset: The nonnegative bit offset, with zero denoting the most
                significant bit of the first byte.

        Returns:
            Zero or one; missing keys and offsets beyond the string read as
            zero.

        Raises:
            EncoreError: Redis rejects the command or the request fails.
        """
        return await self._get_handle().bitmap_getbit(
            key, offset, source=active_ctx_bytes()
        )


class Interface(ReadOnlyInterface):
    """Read and write commands."""

    def bitfield(self, key: str, /) -> Bitfield:
        """Return a read-write :class:`Bitfield` builder for ``key``."""
        return Bitfield(self._get_handle, key)

    async def bitop(
        self, operation: str, destination: str, key: str, *keys: str
    ) -> int:
        """Store the result of a bitwise operation on source strings.

        Args:
            operation: The case-insensitive operation: AND, OR, XOR, or NOT. NOT
                requires exactly one source key.
            destination: The destination key, without an Encore key prefix.
            key: The first database key, without an Encore prefix.
            *keys: Additional database keys, without Encore prefixes.

        Returns:
            The byte length of the stored result.

        Raises:
            EncoreError: Redis rejects the command or the request fails.
        """
        keys = (key, *keys)
        return await self._get_handle().bitmap_bitop(
            operation, destination, keys, source=active_ctx_bytes()
        )

    async def setbit(self, key: str, offset: int, value: bool) -> int:
        """Set a bit, extending the string with zero bytes if needed.

        Args:
            key: The database key, without an Encore key prefix.
            offset: The nonnegative bit offset, with zero denoting the most
                significant bit of the first byte.
            value: The new bit: False for zero or True for one.

        Returns:
            The previous bit value, either zero or one.

        Raises:
            EncoreError: Redis rejects the command or the request fails.
        """
        return await self._get_handle().bitmap_setbit(
            key, offset, value, source=active_ctx_bytes()
        )
