"""Invoke arbitrary Redis commands by name when not covered by typed families."""

from __future__ import annotations

from typing import Any, Callable

from ...tracing._context import active_ctx_bytes
from ._values import Value, encode

__all__ = ["CommandInvocation"]


class CommandInvocation:
    """Builder for a raw Redis command created by ``command()``.

    Append arguments in order using :meth:`key` (for Redis keys) and :meth:`arg`
    (for non-key arguments), then run it with :meth:`invoke` or queue it on a
    pipeline or transaction with :meth:`queue`.

    Before sending, the runtime validates the command against Redis's command
    table and raises :class:`CommandRefused` if a key argument was not passed
    via ``key()`` (which applies Encore's key prefix) or if the command breaks
    database isolation, mutates shared connection state, or has a dedicated SDK
    API (such as ``MULTI``, ``SUBSCRIBE``, ``EVAL``, ``SCAN``, or
    ``FLUSHALL``). Read-only handles only allow commands Redis marks as
    non-writing. Unknown commands (such as Redis modules) are sent with keys
    prefixed as marked.
    """

    def __init__(
        self,
        get_handle: Callable[[], Any],
        name: str,
        *,
        queued: Callable[[Any], Any] | None = None,
    ) -> None:
        """Initialize a command builder for ``name``, optionally bound to a batch."""
        self._get_handle = get_handle
        self._name = name
        self._queued = queued
        self._args: list[tuple[bool, bytes]] = []

    def key(self, key: str, /) -> CommandInvocation:
        """Append a key argument (prefixed automatically with the database's Encore prefix)."""
        self._args.append((True, key.encode("utf-8")))
        return self

    def arg(self, arg: Value, /) -> CommandInvocation:
        """Append a non-key argument (encoded and sent without prefixing)."""
        self._args.append((False, encode(arg)))
        return self

    async def invoke(self) -> Any:
        """Send the command and return its reply as Python values.

        Replies are decoded as ``bytes``, ``int``, ``float``, ``list``,
        ``dict``, or ``None``. Keys returned by pop and stream commands have
        their Encore prefix stripped.

        Raises:
            CommandRefused: If the runtime refuses to send the command.
            ServerError: If the Redis server rejects the command.
        """
        return await self._get_handle().command(
            self._name, self._args, source=active_ctx_bytes()
        )

    def queue(self) -> Any:
        """Queue this command on its pipeline or transaction and return a :class:`Queued`.

        Blocking commands cannot be queued.
        """
        if self._queued is None:
            raise TypeError(
                "queue() is only valid on a command created from a pipeline or transaction"
            )
        return self._queued(self.invoke)
