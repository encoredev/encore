"""The errors a Redis command fails with, beyond the runtime's own."""

from __future__ import annotations

from ...internal.runtime import EncoreError

__all__ = ["CommandRefused", "ServerError"]


class ServerError(EncoreError):
    """A command the server rejected.

    Typical usage example:

        try:
            await cache.list.rpush("name:1", "x")
        except redis.ServerError as e:
            if e.code == "WRONGTYPE":
                ...
            raise

    Attributes:
        code: The first word of the server's message, such as "WRONGTYPE" or
            "NOSCRIPT".
    """

    code: str

    def __init__(self, message: str, *, code: str) -> None:
        """Make an error; the runtime makes them for what the server rejects.

        Args:
            message: The server's message, such as "WRONGTYPE Operation
                against a key holding the wrong kind of value".
            code: The first word of the message.
        """
        super().__init__(message)
        self.code = code


class CommandRefused(EncoreError):
    """A command the runtime refused to send.

    One named with ``command()`` that Redis's command table says may not be
    sent as it is, or a blocking command where it would hold up a connection.
    """
