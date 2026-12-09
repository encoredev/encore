"""Application logging through a standard logger with an Encore fallback."""

from __future__ import annotations

import logging
import sys
import threading
from typing import Any

from ._console import StructuredLogHandler, _STANDARD

_lock = threading.RLock()
_root_configured = False


def configure_root_logging() -> None:
    """Attach Encore's structured log handler to the root logger if unconfigured.

    Leaves any existing application root handlers untouched. Subsequent calls
    are no-ops.
    """
    global _root_configured
    with _lock:
        if _root_configured:
            return
        _root_configured = True
        root = logging.getLogger()
        if not root.handlers:
            root.addHandler(StructuredLogHandler())
            if root.level in (logging.NOTSET, logging.WARNING):
                root.setLevel(logging.INFO)


_RESERVED = (
    _STANDARD
    | frozenset(dir(logging.LogRecord))
    | {
        "level",
        "time",
        "message",
        "logger",
        "trace_id",
        "span_id",
        "sampled",
        "service.name",
        "exception.type",
        "exception.message",
        "exception.stacktrace",
        "code.function.name",
        "code.file.path",
        "code.line.number",
        "code.column.number",
        "encore.runtime.target",
    }
)


class _FallbackHandler(StructuredLogHandler):
    """Write only when no application handler can receive the record."""

    def emit(self, record: logging.LogRecord) -> None:
        if _has_application_handler(logging.getLogger(record.name)):
            return
        self.stream = sys.stderr
        super().emit(record)


def _has_application_handler(logger: logging.Logger) -> bool:
    current = logger
    while current is not None:
        if any(not isinstance(h, _FallbackHandler) for h in current.handlers):
            return True
        if not current.propagate:
            break
        current = current.parent
    return False


def _fallback_level(logger: logging.Logger) -> int:
    current = logger
    while current.parent is not None:
        if current.level != logging.NOTSET:
            return current.level
        current = current.parent
    return logging.INFO if current.level == logging.WARNING else current.level


def _log(
    level: int, message: str, fields: dict[str, Any], *, exception: bool = False
) -> None:
    logger = logging.getLogger("encore.logs")
    with _lock:
        if not logger.hasHandlers():
            logger.addHandler(_FallbackHandler())
    if _has_application_handler(logger):
        if not logger.isEnabledFor(level):
            return
    elif (
        logger.disabled
        or logger.manager.disable >= level
        or level < _fallback_level(logger)
    ):
        return
    # The caller is two frames above: application -> public helper -> _log.
    frame = sys._getframe(2)
    record = logger.makeRecord(
        logger.name,
        level,
        frame.f_code.co_filename,
        frame.f_lineno,
        message,
        (),
        sys.exc_info() if exception else None,
        frame.f_code.co_name,
    )
    reserved = _RESERVED | record.__dict__.keys()
    extra = {key: value for key, value in fields.items() if key not in reserved}
    for key, value in fields.items():
        if key in reserved:
            while key in reserved or key in extra:
                key = "raw." + key
            extra[key] = value
    record.__dict__.update(extra)
    logger.handle(record)


def debug(message: str, /, **fields: Any) -> None:
    """Log a debug message with structured fields.

    Args:
        message: The message to log.
        **fields: Structured attributes.
    """
    _log(logging.DEBUG, message, fields)


def info(message: str, /, **fields: Any) -> None:
    """Log an informational message with structured fields.

    Args:
        message: The message to log.
        **fields: Structured attributes.
    """
    _log(logging.INFO, message, fields)


def warning(message: str, /, **fields: Any) -> None:
    """Log a warning with structured fields.

    Args:
        message: The message to log.
        **fields: Structured attributes.
    """
    _log(logging.WARNING, message, fields)


def error(message: str, /, **fields: Any) -> None:
    """Log an error with structured fields.

    Args:
        message: The message to log.
        **fields: Structured attributes.
    """
    _log(logging.ERROR, message, fields)


def critical(message: str, /, **fields: Any) -> None:
    """Log a critical error with structured fields.

    Args:
        message: The message to log.
        **fields: Structured attributes.
    """
    _log(logging.CRITICAL, message, fields)


def exception(message: str, /, **fields: Any) -> None:
    """Log an error with the active exception and structured fields.

    Args:
        message: The message to log.
        **fields: Structured attributes.
    """
    _log(logging.ERROR, message, fields, exception=True)
