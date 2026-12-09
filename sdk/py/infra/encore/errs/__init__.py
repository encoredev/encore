"""Encore error codes and structured API errors.

An :class:`APIError` produces a standard Encore error response with the HTTP
status code for its :class:`ErrCode` and a JSON body that Encore clients decode
automatically::

    {"code": "unauthenticated", "message": "missing token", "details": null}

Typical usage in gateway middleware::

    from encore.errs import APIError, ErrCode

    async def on_request(self, req):
        if req.header("authorization") is None:
            raise APIError(ErrCode.UNAUTHENTICATED, "missing token")
"""

from __future__ import annotations

from enum import Enum

__all__ = ["APIError", "ErrCode"]


class ErrCode(Enum):
    """Standard Encore error codes and their HTTP status mappings.

    Enum values match the wire representation used in Encore JSON error bodies.
    """

    CANCELED = "canceled"
    UNKNOWN = "unknown"
    INVALID_ARGUMENT = "invalid_argument"
    DEADLINE_EXCEEDED = "deadline_exceeded"
    NOT_FOUND = "not_found"
    ALREADY_EXISTS = "already_exists"
    PERMISSION_DENIED = "permission_denied"
    RESOURCE_EXHAUSTED = "resource_exhausted"
    FAILED_PRECONDITION = "failed_precondition"
    ABORTED = "aborted"
    OUT_OF_RANGE = "out_of_range"
    UNIMPLEMENTED = "unimplemented"
    INTERNAL = "internal"
    UNAVAILABLE = "unavailable"
    DATA_LOSS = "data_loss"
    UNAUTHENTICATED = "unauthenticated"

    @property
    def http_status(self) -> int:
        """The HTTP status code corresponding to this error code.

        For example, 401 for ``UNAUTHENTICATED`` and 404 for ``NOT_FOUND``.
        """
        return _HTTP_STATUS[self]


_HTTP_STATUS = {
    ErrCode.CANCELED: 499,
    ErrCode.UNKNOWN: 500,
    ErrCode.INVALID_ARGUMENT: 400,
    ErrCode.DEADLINE_EXCEEDED: 504,
    ErrCode.NOT_FOUND: 404,
    ErrCode.ALREADY_EXISTS: 409,
    ErrCode.PERMISSION_DENIED: 403,
    ErrCode.RESOURCE_EXHAUSTED: 429,
    ErrCode.FAILED_PRECONDITION: 400,
    ErrCode.ABORTED: 409,
    ErrCode.OUT_OF_RANGE: 400,
    ErrCode.UNIMPLEMENTED: 501,
    ErrCode.INTERNAL: 500,
    ErrCode.UNAVAILABLE: 503,
    ErrCode.DATA_LOSS: 500,
    ErrCode.UNAUTHENTICATED: 401,
}


class APIError(Exception):
    """An error with an Encore error code and client-facing message.

    Attributes:
        code: The Encore error code.
        message: A human-readable message returned to the client.
    """

    def __init__(self, code: ErrCode, message: str) -> None:
        """Create an API error with the given ``code`` and ``message``."""
        if not isinstance(code, ErrCode):
            raise TypeError(f"code must be an ErrCode, not {type(code).__name__}")
        super().__init__(f"{code.value}: {message}")
        self.code = code
        self.message = message
