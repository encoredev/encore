"""Lua scripts executed on a Redis database."""

from __future__ import annotations

import hashlib
from typing import Any, Callable

from ...tracing._context import active_ctx_bytes
from ._values import Value, encode

__all__ = ["Script", "Invocation"]


class Script:
    """A Lua script declared at module scope for execution on Redis.

    Runs by SHA-1 digest (``EVALSHA``) once cached on the server, falling back
    to sending the source (``EVAL``) the first time a server sees it::

        RELEASE = redis.Script(
            'if redis.call("get", KEYS[1]) == ARGV[1] then '
            'return redis.call("del", KEYS[1]) end return 0'
        )
        released = await LOCKS.script(RELEASE).key(f"lock:{job}").arg(token).invoke()

    Only keys passed via ``key()`` (exposed to Lua as ``KEYS``) receive
    Encore's database key prefix. Script source and ``ARGV`` are sent verbatim,
    and Redis does not enforce that scripts only touch ``KEYS``—any hardcoded
    key name bypasses database isolation. Always pass every key the script
    accesses through ``key()``.
    """

    def __init__(self, source: str, /, *, read_only: bool = False) -> None:
        """Declare a Lua script.

        Args:
            source: The Lua script source code.
            read_only: Whether the script only reads data. When ``True``,
                Redis enforces read-only execution (``EVALSHA_RO``/``EVAL_RO``)
                and the script can be run on read-only database handles.
        """
        self.source = source
        self.read_only = read_only
        self._hash = hashlib.sha1(source.encode("utf-8")).hexdigest()

    def _run(
        self,
        get_handle: Callable[[], Any],
        keys: list[str],
        args: list[Value],
        by_hash: bool,
    ) -> Any:
        body = (self._hash if by_hash else self.source).encode("utf-8")
        return get_handle().script(
            body,
            keys,
            [encode(a) for a in args],
            by_hash=by_hash,
            read_only=self.read_only,
            source=active_ctx_bytes(),
        )


class Invocation:
    """Builder for running a :class:`Script`.

    Supply keys with :meth:`key` and arguments with :meth:`arg`, then execute
    with :meth:`invoke` or queue on a pipeline or transaction with :meth:`queue`.
    """

    def __init__(
        self,
        get_handle: Callable[[], Any],
        script: Script,
        *,
        read_only_handle: bool = False,
        queued: Callable[[Any], Any] | None = None,
    ) -> None:
        """Initialize an invocation of ``script``, optionally bound to a batch."""
        self._get_handle = get_handle
        self._script = script
        self._read_only_handle = read_only_handle
        self._queued = queued
        self._keys: list[str] = []
        self._args: list[Value] = []

    def key(self, key: str, /) -> Invocation:
        """Append the next key (exposed to Lua in ``KEYS`` with Encore's key prefix)."""
        self._keys.append(key)
        return self

    def arg(self, arg: Value, /) -> Invocation:
        """Append the next argument (exposed to Lua in ``ARGV`` without prefixing)."""
        self._args.append(arg)
        return self

    async def invoke(self) -> Any:
        """Run the script and return its reply as Python values.

        Replies are decoded as ``bytes``, ``int``, ``float``, ``list``,
        ``dict``, or ``None``.

        Raises:
            EncoreError: If called on a read-only handle with a script not
                declared with ``read_only=True``.
            ServerError: If the Redis server rejects or fails to run the script.
        """
        from . import ServerError

        if self._read_only_handle and not self._script.read_only:
            from ...internal.runtime import EncoreError

            raise EncoreError(
                "read-only handles can only run scripts declared with read_only=True"
            )
        try:
            return await self._script._run(
                self._get_handle, self._keys, self._args, True
            )
        except ServerError as err:
            # The server has not seen the script: send it, which caches it.
            if err.code != "NOSCRIPT":
                raise
        return await self._script._run(self._get_handle, self._keys, self._args, False)

    def queue(self) -> Any:
        """Queue this script call on its pipeline or transaction and return a :class:`Queued`.

        Queued scripts are sent by source (``EVAL``) rather than by digest so
        the batch cannot fail midway on ``NOSCRIPT``.
        """
        if self._queued is None:
            raise TypeError(
                "queue() is only valid on a script invocation created from a pipeline or transaction"
            )
        script, keys, args, get_handle = (
            self._script,
            self._keys,
            self._args,
            self._get_handle,
        )

        async def run() -> Any:
            return await script._run(get_handle, keys, args, False)

        return self._queued(run)
