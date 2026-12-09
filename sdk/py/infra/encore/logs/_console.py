"""Logging handler that emits structured Encore JSON log records."""

from __future__ import annotations

import json
import logging
import math
import traceback
from typing import Any, Optional, TextIO

from opentelemetry import trace

from ..internal._instrumentation import RUNTIME_TARGET_ATTR
from ..internal._loader import _native

#: The record attribute holding the ``SpanContext`` a record belongs to, over
#: the current span's.
SPAN_CONTEXT_ATTR = "_encore_span_context"

#: Attributes every ``LogRecord`` has; the rest come from ``extra``.
_STANDARD = frozenset(
    logging.LogRecord("", 0, "", 0, "", (), None).__dict__.keys()
    | {"message", "asctime", "taskName", SPAN_CONTEXT_ATTR, RUNTIME_TARGET_ATTR}
)


class StructuredLogHandler(logging.StreamHandler):
    """A logging handler that writes one structured JSON line per record.

    Writes records to ``stream`` (or ``sys.stderr`` by default). Each line
    includes the timestamp, severity level, message, logger name, caller
    location (``code.*``), exception details (``exception.*``), ``extra``
    attributes, and the active span's trace/span IDs and sampled flag. Encoding
    is handled by the native library without requiring the full runtime. Custom
    ``Formatter`` instances are ignored.

    An ``extra`` attribute matching a reserved key (such as ``message`` or
    ``trace_id``) overrides that field if its value is valid for that key;
    invalid values and attributes colliding with caller or exception keys are
    written under ``raw.<key>``.
    """

    def __init__(
        self, stream: Optional[TextIO] = None, level: int | str = logging.NOTSET
    ) -> None:
        """Initialize an Encore structured log handler.

        Args:
            stream: The text stream to write to, or ``None`` to use ``sys.stderr``.
            level: The minimum logging level as a number or logging level name.
        """
        super().__init__(stream)
        self.setLevel(level)

    def format(self, record: logging.LogRecord) -> str:
        """Return the record as one Encore log line without a trailing newline.

        Custom logging formatters are ignored.

        Args:
            record: The log record to encode.
        """
        return encode(record)


def encode(record: logging.LogRecord) -> str:
    """Return a record as one Encore log line without a trailing newline.

    Args:
        record: The record to encode. An explicit span context takes precedence
            over the current OpenTelemetry span.
    """
    sc = getattr(record, SPAN_CONTEXT_ATTR, None)
    if sc is None:
        sc = trace.get_current_span().get_span_context()
    span = None
    if sc.is_valid:
        span = (
            sc.trace_id.to_bytes(16, "big")
            + sc.span_id.to_bytes(8, "big")
            + bytes((sc.trace_flags,))
        )
    exception_type = exception_message = exception_stacktrace = None
    exc = record.exc_info
    if exc and exc[0] is not None:
        exception_type = _type_name(exc[0])
        exception_message = str(exc[1])
        exception_stacktrace = "".join(traceback.format_exception(*exc)).rstrip("\n")
    return _native.encode_log(
        _severity(record.levelno),
        round(record.created * 1_000_000) * 1000,
        record.getMessage(),
        logger=record.name or None,
        span_ctx=span,
        exception_type=exception_type,
        exception_message=exception_message,
        exception_stacktrace=exception_stacktrace,
        code_function=record.funcName or None,
        code_file=record.pathname or None,
        code_line=record.lineno or 0,
        runtime_target=getattr(record, RUNTIME_TARGET_ATTR, None),
        attrs_json=json.dumps(
            _attributes(record), separators=(",", ":"), allow_nan=False
        ),
    )


def _severity(levelno: int) -> int:
    """Return the OpenTelemetry severity number for Python logging level ``levelno``."""
    if levelno < logging.DEBUG:
        return 1
    if levelno < logging.INFO:
        return 5
    if levelno < logging.WARNING:
        return 9
    if levelno < logging.ERROR:
        return 13
    if levelno < logging.CRITICAL:
        return 17
    return 21


def _attributes(record: logging.LogRecord) -> dict[str, Any]:
    """Return the ``extra`` attributes of ``record``."""
    return {
        key: _json(value)
        for key, value in record.__dict__.items()
        if key not in _STANDARD
    }


def _type_name(t: type) -> str:
    if t.__module__ == "builtins":
        return t.__qualname__
    return f"{t.__module__}.{t.__qualname__}"


def _json(v: object) -> Any:
    """Return JSON-compatible values, converting unsupported values to strings.

    Non-finite floats are also converted to strings.
    """
    if v is None or isinstance(v, (str, bool, int)):
        return v
    if isinstance(v, float):
        return v if math.isfinite(v) else str(v)
    if isinstance(v, (list, tuple)):
        return [_json(x) for x in v]
    if isinstance(v, dict):
        return {str(k): _json(x) for k, x in v.items()}
    return str(v)
