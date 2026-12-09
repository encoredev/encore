"""Structured application logs.

Use the logging helpers with a positional message and structured keyword
fields::

    from encore import logs

    logs.info("Order placed", order_id=42)

All helpers log through the ``encore.logs`` logger. When no application handler
is configured, records are written to stderr via Encore's
:class:`StructuredLogHandler` at ``INFO`` level (when the root logger is still
at its default ``WARNING`` level with no handlers). To suppress ``INFO`` logs,
set the ``encore.logs`` logger level to ``WARNING`` or attach an application
handler with the desired level. Root handlers and levels are never modified.
Explicit levels, filters, and logger disabling are respected, and configuring
any application handler replaces the fallback (even if that handler filters out
the record).

Reserved field names are ``message``, ``level``, ``time``, ``logger``,
``trace_id``, ``span_id``, ``sampled``, ``service.name``, ``exception.type``,
``exception.message``, ``exception.stacktrace``, ``code.function.name``,
``code.file.path``, ``code.line.number``, ``code.column.number``, and
``encore.runtime.target``, as well as ``LogRecord`` attributes, methods, and
factory-added attributes. Colliding keyword names are prefixed with ``raw.``
(repeatedly if necessary) to avoid overwriting existing fields. ``exception``
logs the active exception at ``ERROR`` level. All keyword arguments are treated
as structured fields, not ``logging`` options.

Python logging
--------------

To emit structured logs from standard ``logging`` calls, attach
:class:`StructuredLogHandler` to the root logger::

    import logging

    from encore.logs import StructuredLogHandler

    logging.basicConfig(level=logging.INFO, handlers=[StructuredLogHandler()])

When using ``StructuredLogHandler`` directly, valid reserved-key attributes on
a ``LogRecord`` override the corresponding output fields. Runtime log lines use
the ``encore.sdk`` logger.

OpenTelemetry
-------------

Encore collects process output and exports it via an out-of-process collector
as OpenTelemetry logs over OTLP. Encore-formatted logs preserve structured
fields, severity, and active trace/span IDs (including those created by
OpenTelemetry instrumentation); all other output is collected as unstructured
text. Use these helpers or ``logging`` with :class:`StructuredLogHandler` for
structured logs. Global OpenTelemetry logger providers are left unchanged.
"""

from ._api import critical, debug, error, exception, info, warning
from ._console import StructuredLogHandler

__all__ = [
    "StructuredLogHandler",
    "debug",
    "info",
    "warning",
    "error",
    "critical",
    "exception",
]
