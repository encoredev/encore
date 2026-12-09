"""Encore logging helpers use standard logging without application setup."""

from __future__ import annotations

import io
import json
import logging
import sys
from contextlib import nullcontext

import pytest

import encore
from encore import logs, tracing


@pytest.fixture
def logger(monkeypatch: pytest.MonkeyPatch):
    root = logging.getLogger()
    monkeypatch.setattr(root, "handlers", [])
    monkeypatch.setattr(root, "level", logging.WARNING)
    monkeypatch.setattr(root, "disabled", False)
    monkeypatch.setattr(root, "filters", [])
    monkeypatch.setattr(root.manager, "disable", logging.NOTSET)
    for name in ("encore", "encore.logs"):
        current = logging.getLogger(name)
        monkeypatch.setattr(current, "handlers", [])
        monkeypatch.setattr(current, "filters", [])
        monkeypatch.setattr(current, "level", logging.NOTSET)
        monkeypatch.setattr(current, "propagate", True)
        monkeypatch.setattr(current, "disabled", False)
    root.setLevel(root.level)
    yield logging.getLogger("encore.logs")
    root.setLevel(root.level)


def test_defaults_to_info_without_changing_root(logger, capsys):
    root = logging.getLogger()
    # Pytest installs capture handlers after fixture setup.
    root.handlers.clear()
    logs.debug("hidden")
    logs.info("charged", order_id=42)
    logs.info("paid")
    lines = [json.loads(line) for line in capsys.readouterr().err.splitlines()]
    assert [(line["level"], line["message"]) for line in lines] == [
        ("info", "charged"),
        ("info", "paid"),
    ]
    assert lines[0]["order_id"] == 42
    assert lines[0]["logger"] == "encore.logs"
    assert root.handlers == []
    assert root.level == logging.WARNING
    assert logger.level == logging.NOTSET


def test_root_configuration_after_fallback_controls_levels(logger, capsys):
    root = logging.getLogger()
    root.handlers.clear()
    logs.info("before setup")
    assert len(capsys.readouterr().err.splitlines()) == 1

    out = io.StringIO()
    logging.basicConfig(level=logging.WARNING, stream=out, format="%(message)s")
    logs.info("hidden")
    logs.warning("configured")
    assert out.getvalue() == "configured\n"
    assert capsys.readouterr().err == ""


@pytest.mark.parametrize(
    ("method", "level"),
    [
        ("debug", "debug"),
        ("info", "info"),
        ("warning", "warn"),
        ("error", "error"),
        ("critical", "fatal"),
    ],
)
def test_levels_and_true_caller(logger, capsys, method, level):
    logging.getLogger().handlers.clear()
    logger.setLevel(logging.DEBUG)
    line_number = sys._getframe().f_lineno + 1
    getattr(logs, method)("literal %s", order_id=42)
    (line,) = [json.loads(line) for line in capsys.readouterr().err.splitlines()]
    assert line["level"] == level
    assert line["message"] == "literal %s"
    assert line["order_id"] == 42
    assert line["code.file.path"] == __file__
    assert line["code.function.name"] == "test_levels_and_true_caller"
    assert line["code.line.number"] == line_number


@pytest.mark.parametrize("target", ["", "encore", "encore.logs"])
@pytest.mark.parametrize("configure_first", [True, False])
def test_configured_handler_receives_one_standard_record(
    logger, capsys, target, configure_first
):
    root = logging.getLogger()
    root.handlers.clear()
    records = []

    class Capture(logging.Handler):
        def emit(self, record):
            records.append(record)

    if not configure_first:
        logs.info("fallback")
        assert len(capsys.readouterr().err.splitlines()) == 1
    configured = logging.getLogger(target)
    configured.setLevel(logging.DEBUG)
    configured.addHandler(Capture())
    line_number = sys._getframe().f_lineno + 1
    logs.debug("configured", order_id=42)
    assert len(records) == 1
    assert records[0].name == "encore.logs"
    assert records[0].levelno == logging.DEBUG
    assert records[0].getMessage() == "configured"
    assert records[0].order_id == 42
    assert records[0].pathname == __file__
    assert records[0].funcName == "test_configured_handler_receives_one_standard_record"
    assert records[0].lineno == line_number
    assert capsys.readouterr().err == ""


def test_structured_record_collisions_preserve_fields(logger, capsys):
    logging.getLogger().handlers.clear()
    logs.info(
        "charged",
        message="field message",
        name="field name",
        levelno=123,
        exc_info="field exception",
        getMessage="field method",
        **{"raw.message": "kept", "_encore_span_context": "not a context"},
    )
    (line,) = [json.loads(line) for line in capsys.readouterr().err.splitlines()]
    assert line["message"] == "charged"
    assert line["level"] == "info"
    assert line["logger"] == "encore.logs"
    assert line["raw.message"] == "kept"
    assert line["raw.raw.message"] == "field message"
    assert line["raw.name"] == "field name"
    assert line["raw.levelno"] == 123
    assert line["raw.exc_info"] == "field exception"
    assert line["raw.getMessage"] == "field method"
    assert line["raw._encore_span_context"] == "not a context"


@pytest.mark.parametrize("configured", [False, True])
@pytest.mark.parametrize("active_span", [False, True])
def test_output_field_collisions_preserve_metadata(
    logger, capsys, backend, configured, active_span
):
    root = logging.getLogger()
    root.handlers.clear()
    out = io.StringIO()
    if configured:
        root.addHandler(logs.StructuredLogHandler(out))
        root.setLevel(logging.INFO)
    fields = {
        "level": "fatal",
        "time": "2000-01-01T00:00:00Z",
        "logger": "spoofed",
        "trace_id": "1" * 32,
        "span_id": "2" * 16,
        "sampled": False,
    }
    nested = {
        prefix + key: prefix + key for key in fields for prefix in ("raw.", "raw.raw.")
    }
    capsys.readouterr()
    with tracing.span("charge") if active_span else nullcontext() as span:
        logs.info("charged", **fields, **nested)
    output = out.getvalue() if configured else capsys.readouterr().err
    (line,) = [json.loads(value) for value in output.splitlines()]
    assert line["message"] == "charged"
    assert line["level"] == "info"
    assert line["logger"] == "encore.logs"
    assert line["time"] != fields["time"]
    if active_span:
        assert span is not None
        context = span.get_span_context()
        assert line["trace_id"] == f"{context.trace_id:032x}"
        assert line["span_id"] == f"{context.span_id:016x}"
        assert line["sampled"] is True
    else:
        assert not {"trace_id", "span_id", "sampled"} & line.keys()
    for key, value in fields.items():
        assert line["raw.raw.raw." + key] == value
    for key, value in nested.items():
        assert line[key] == value
    if configured:
        assert capsys.readouterr().err == ""


@pytest.mark.parametrize("configured", [False, True])
@pytest.mark.parametrize("active_exception", [False, True])
def test_exception_and_caller_field_collisions(
    logger, capsys, configured, active_exception
):
    root = logging.getLogger()
    root.handlers.clear()
    out = io.StringIO()
    if configured:
        root.addHandler(logs.StructuredLogHandler(out))
        root.setLevel(logging.INFO)
    fields = {
        "exception.type": "SpoofedError",
        "exception.message": "spoofed exception",
        "exception.stacktrace": "spoofed stacktrace",
        "code.function.name": "spoofed_function",
        "code.file.path": "spoofed.py",
        "code.line.number": 999,
        "code.column.number": 99,
        "encore.runtime.target": "spoofed_runtime",
        "service.name": "spoofed_service",
    }
    nested = {
        prefix + key: prefix + key for key in fields for prefix in ("raw.", "raw.raw.")
    }
    if active_exception:
        try:
            raise ValueError("card declined")
        except ValueError:
            line_number = sys._getframe().f_lineno + 1
            logs.exception("charge failed", **fields, **nested)
    else:
        line_number = sys._getframe().f_lineno + 1
        logs.exception("charge failed", **fields, **nested)
    output = out.getvalue() if configured else capsys.readouterr().err
    (line,) = [json.loads(value) for value in output.splitlines()]
    assert line["message"] == "charge failed"
    assert line["level"] == "error"
    assert line["logger"] == "encore.logs"
    assert line["code.file.path"] == __file__
    assert line["code.function.name"] == "test_exception_and_caller_field_collisions"
    assert line["code.line.number"] == line_number
    assert (
        not {"code.column.number", "encore.runtime.target", "service.name"}
        & line.keys()
    )
    if active_exception:
        assert line["exception.type"] == "ValueError"
        assert line["exception.message"] == "card declined"
        assert 'raise ValueError("card declined")' in line["exception.stacktrace"]
    else:
        assert not any(key.startswith("exception.") for key in line)
    for key, value in fields.items():
        assert line["raw.raw.raw." + key] == value
    for key, value in nested.items():
        assert line[key] == value
    if configured:
        assert capsys.readouterr().err == ""


@pytest.mark.parametrize("configured", [False, True])
def test_fields_preserve_record_factory_attributes(logger, capsys, configured):
    root = logging.getLogger()
    root.handlers.clear()
    out = io.StringIO()
    if configured:
        root.addHandler(logs.StructuredLogHandler(out))
        root.setLevel(logging.INFO)
    original = logging.getLogRecordFactory()
    records = []

    def factory(*args, **kwargs):
        record = original(*args, **kwargs)
        record.request_id = "factory request"
        record.otelTraceID = "factory trace"
        record.__dict__["raw.request_id"] = "factory prefixed"
        records.append(record)
        return record

    logging.setLogRecordFactory(factory)
    try:
        logs.info(
            "charged",
            request_id="field request",
            otelTraceID="field trace",
            **{"raw.raw.request_id": "kept nested"},
        )
        assert logging.getLogRecordFactory() is factory
    finally:
        logging.setLogRecordFactory(original)
    (record,) = records
    assert record.request_id == "factory request"
    assert record.otelTraceID == "factory trace"
    assert record.__dict__["raw.request_id"] == "factory prefixed"
    assert record.__dict__["raw.raw.request_id"] == "kept nested"
    assert record.__dict__["raw.raw.raw.request_id"] == "field request"
    assert record.__dict__["raw.otelTraceID"] == "field trace"
    output = out.getvalue() if configured else capsys.readouterr().err
    (line,) = [json.loads(value) for value in output.splitlines()]
    assert line["message"] == "charged"
    assert line["request_id"] == "factory request"
    assert line["otelTraceID"] == "factory trace"
    assert line["raw.request_id"] == "factory prefixed"
    assert line["raw.raw.request_id"] == "kept nested"
    assert line["raw.raw.raw.request_id"] == "field request"
    assert line["raw.otelTraceID"] == "field trace"
    if configured:
        assert capsys.readouterr().err == ""


def test_exception_records_active_exception_and_caller(logger, capsys):
    logging.getLogger().handlers.clear()
    try:
        raise ValueError("card declined")
    except ValueError:
        line_number = sys._getframe().f_lineno + 1
        logs.exception("charge failed", order_id=42)
    logs.exception("no active exception")
    first, second = [json.loads(line) for line in capsys.readouterr().err.splitlines()]
    assert first["level"] == "error"
    assert first["message"] == "charge failed"
    assert first["order_id"] == 42
    assert first["exception.type"] == "ValueError"
    assert first["exception.message"] == "card declined"
    assert 'raise ValueError("card declined")' in first["exception.stacktrace"]
    assert first["code.file.path"] == __file__
    assert (
        first["code.function.name"]
        == "test_exception_records_active_exception_and_caller"
    )
    assert first["code.line.number"] == line_number
    assert not any(key.startswith("exception.") for key in second)


def test_configured_exception_preserves_exc_info(logger, capsys):
    records = []

    class Capture(logging.Handler):
        def emit(self, record):
            records.append(record)

    root = logging.getLogger()
    root.handlers[:] = [Capture()]
    root.setLevel(logging.INFO)
    try:
        raise ValueError("card declined")
    except ValueError:
        expected = sys.exc_info()
        line_number = sys._getframe().f_lineno + 1
        logs.exception("charge failed", order_id=42)
    (record,) = records
    assert record.exc_info == expected
    assert record.levelno == logging.ERROR
    assert record.getMessage() == "charge failed"
    assert record.order_id == 42
    assert record.pathname == __file__
    assert record.funcName == "test_configured_exception_preserves_exc_info"
    assert record.lineno == line_number
    assert capsys.readouterr().err == ""


def test_logs_correlate_with_helper_span(logger, capsys, backend):
    capsys.readouterr()
    logging.getLogger().handlers.clear()
    with tracing.span("charge") as span:
        logs.info("charged")
    logs.info("outside")
    inside, outside = [
        json.loads(line) for line in capsys.readouterr().err.splitlines()
    ]
    context = span.get_span_context()
    assert inside["trace_id"] == f"{context.trace_id:032x}"
    assert inside["span_id"] == f"{context.span_id:016x}"
    assert inside["sampled"] is True
    assert not {"trace_id", "span_id", "sampled"} & outside.keys()


@pytest.mark.parametrize("target", ["", "encore", "encore.logs"])
@pytest.mark.parametrize("level", [logging.DEBUG, logging.ERROR])
def test_explicit_levels_without_handlers(logger, capsys, target, level):
    logging.getLogger().handlers.clear()
    logging.getLogger(target).setLevel(level)
    logs.debug("debug")
    logs.info("info")
    logs.error("error")
    messages = [
        json.loads(line)["message"] for line in capsys.readouterr().err.splitlines()
    ]
    assert messages == (
        ["debug", "info", "error"] if level == logging.DEBUG else ["error"]
    )


@pytest.mark.parametrize("configure_first", [True, False])
@pytest.mark.parametrize("handler_kind", ["level", "filter", "null"])
def test_handler_suppression_does_not_enable_fallback(
    logger, capsys, configure_first, handler_kind
):
    root = logging.getLogger()
    root.handlers.clear()
    if not configure_first:
        logs.info("fallback")
        capsys.readouterr()
    out = io.StringIO()
    if handler_kind == "null":
        handler = logging.NullHandler()
    else:
        handler = logs.StructuredLogHandler(out)
        if handler_kind == "level":
            handler.setLevel(logging.ERROR)
        else:
            handler.addFilter(lambda record: False)
    root.addHandler(handler)
    root.setLevel(logging.DEBUG)
    logs.info("suppressed")
    assert out.getvalue() == ""
    assert capsys.readouterr().err == ""


@pytest.mark.parametrize("disabled", ["logger", "global", "filter"])
def test_logging_suppression_is_respected_by_fallback(logger, capsys, disabled):
    logging.getLogger().handlers.clear()
    if disabled == "logger":
        logger.disabled = True
    elif disabled == "global":
        logging.disable(logging.CRITICAL)
    else:
        logger.addFilter(lambda record: False)
    logs.info("suppressed")
    logs.critical("also suppressed")
    assert capsys.readouterr().err == ""


def test_fallback_respects_propagation_boundary(logger, capsys):
    root = logging.getLogger()
    root.handlers.clear()
    out = io.StringIO()
    root.addHandler(logs.StructuredLogHandler(out))
    logger.propagate = False
    logs.info("isolated")
    (line,) = [json.loads(line) for line in capsys.readouterr().err.splitlines()]
    assert line["message"] == "isolated"
    assert out.getvalue() == ""


def test_fallback_returns_when_application_handlers_are_removed(logger, capsys):
    root = logging.getLogger()
    root.handlers[:] = [logging.NullHandler()]
    root.setLevel(logging.INFO)
    logs.info("suppressed")
    assert capsys.readouterr().err == ""
    root.handlers.clear()
    logs.info("fallback")
    (line,) = [json.loads(line) for line in capsys.readouterr().err.splitlines()]
    assert line["message"] == "fallback"


def test_telemetry_entry_points_are_exported():
    assert {"logs", "tracing"} <= set(encore.__all__)
    assert {"logs", "tracing"} <= set(dir(encore))
    assert {
        "debug",
        "info",
        "warning",
        "error",
        "critical",
        "exception",
        "StructuredLogHandler",
    } <= set(logs.__all__)
    assert {"span", "tracer_provider", "TracerProvider"} <= set(tracing.__all__)
