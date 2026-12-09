"""The runtime's own log lines as ``logging`` records."""

from __future__ import annotations

import json
import logging
from typing import Optional

from opentelemetry.trace import SpanContext, TraceFlags

from ..internal._loader import _native
from ._console import RUNTIME_TARGET_ATTR, SPAN_CONTEXT_ATTR

#: The runtime's lines log under ``encore.sdk``, their target an
#: attribute.
LOGGER: str = _native.RUNTIME_LOGGER

#: The runtime's TRACE; ``logging`` has none.
TRACE = 5

# The runtime's levels: 1 ERROR to 5 TRACE.
_LEVELS = (logging.ERROR, logging.WARNING, logging.INFO, logging.DEBUG, TRACE)


def handle_line(
    level: int,
    target: str,
    message: str,
    fields_json: str,
    span_ctx: Optional[bytes],
) -> None:
    """Log one runtime line from the native log-handler callback.

    Records use the encore.sdk logger. The target is stored in the
    RUNTIME_TARGET_ATTR record attribute and fields become record attributes.
    Fields colliding with LogRecord attributes use a raw.<name> key. The
    25-byte span_ctx supplies the record's span.
    """
    levelno = _LEVELS[min(max(level, 1), 5) - 1]
    logger = logging.getLogger(LOGGER)
    if not logger.isEnabledFor(levelno):
        return
    record = logger.makeRecord(LOGGER, levelno, "", 0, message, (), None)
    for key, value in json.loads(fields_json).items():
        while key in record.__dict__ or key in ("message", "asctime"):
            key = "raw." + key
        record.__dict__[key] = value
    record.__dict__[RUNTIME_TARGET_ATTR] = target
    if span_ctx:
        record.__dict__[SPAN_CONTEXT_ATTR] = SpanContext(
            int.from_bytes(span_ctx[:16], "big"),
            int.from_bytes(span_ctx[16:24], "big"),
            is_remote=False,
            trace_flags=TraceFlags(span_ctx[24]),
        )
    logger.handle(record)
