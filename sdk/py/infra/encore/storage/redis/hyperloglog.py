"""Redis HyperLogLog commands for fixed-memory cardinality estimation.

Keys are strings without Encore prefixes. Elements accept bytes, str, int,
float, or RedisValue implementations.
"""

from __future__ import annotations

from ...tracing._context import active_ctx_bytes
from ._base import CommandInterface
from ._values import Value, encode


class ReadOnlyInterface(CommandInterface):
    """Read-only HyperLogLog commands."""

    async def pfcount(self, key: str, *keys: str) -> int:
        """Return the estimated number of distinct elements across one or more keys.

        Args:
            key: The first database key, without an Encore key prefix.
            *keys: Additional database keys whose union is counted.

        Returns:
            The estimated cardinality, or 0 if none of the keys exist.

        Raises:
            ServerError: If a key does not hold a HyperLogLog.
        """
        return await self._get_handle().hyperloglog_pfcount(
            [key, *keys], source=active_ctx_bytes()
        )


class Interface(ReadOnlyInterface):
    """Read and write HyperLogLog commands."""

    async def pfadd(self, key: str, *elements: Value) -> bool:
        """Add elements to a HyperLogLog, creating the key if needed.

        Args:
            key: The database key, without an Encore key prefix.
            *elements: Elements to add; passing none creates an empty
                HyperLogLog if the key does not exist.

        Returns:
            ``True`` if the internal representation changed, ``False`` otherwise.

        Raises:
            ServerError: If the key does not hold a HyperLogLog.
        """
        return await self._get_handle().hyperloglog_pfadd(
            key, [encode(e) for e in elements], source=active_ctx_bytes()
        )

    async def pfmerge(self, destination: str, *sources: str) -> None:
        """Merge ``destination`` and ``sources`` into ``destination``.

        Args:
            destination: The destination key, without an Encore key prefix.
            *sources: Source keys to merge into ``destination``.

        Raises:
            ServerError: If any key does not hold a HyperLogLog.
        """
        await self._get_handle().hyperloglog_pfmerge(
            destination, list(sources), source=active_ctx_bytes()
        )
