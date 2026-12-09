"""Verify StructuredLogHandler and runtime output as structured JSON."""

from __future__ import annotations

import io
import json
import logging
import sys
from decimal import Decimal
from typing import Any

from opentelemetry import trace
from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags

from encore.logs import StructuredLogHandler
from encore.logs._console import SPAN_CONTEXT_ATTR, encode
from encore.logs._runtime import handle_line

SPAN = SpanContext(
    0x4BF92F3577B34DA6A3CE929D0E0E4736,
    0x00F067AA0BA902B7,
    is_remote=False,
    trace_flags=TraceFlags(1),
)


def test_line():
    record = logging.LogRecord(
        "billing",
        logging.ERROR,
        "app/billing.py",
        12,
        "charge %s",
        ("failed",),
        (ValueError, ValueError("card declined"), None),
        func="charge",
    )
    record.created = 1_700_000_000.123456
    record.__dict__.update(
        {
            SPAN_CONTEXT_ATTR: SPAN,
            "amount": Decimal("1.10"),
            "inf": float("inf"),
            "level": "loud",
            "raw.level": "kept",
            "exception.type": "mine",
        }
    )
    assert encode(record) == (
        '{"time":"2023-11-14T22:13:20.123456Z","level":"error",'
        '"message":"charge failed","logger":"billing",'
        '"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7",'
        '"sampled":true,"amount":"1.10","code.file.path":"app/billing.py",'
        '"code.function.name":"charge","code.line.number":12,'
        '"exception.message":"card declined","exception.stacktrace":'
        '"ValueError: card declined","exception.type":"ValueError",'
        '"inf":"inf","raw.exception.type":"mine","raw.level":"kept",'
        '"raw.raw.level":"loud"}'
    )


def _logger(stream: io.StringIO, level: int = logging.NOTSET) -> logging.Logger:
    logger = logging.Logger("console-test", 1)
    logger.addHandler(StructuredLogHandler(stream, level))
    return logger


def _lines(stream: io.StringIO) -> list[dict[str, Any]]:
    return [json.loads(line) for line in stream.getvalue().splitlines()]


def test_prints_the_record_under_the_current_span():
    out = io.StringIO()
    with trace.use_span(NonRecordingSpan(SPAN)):
        _logger(out).warning("adding %s", "user", extra={"user": "grace"})
    (line,) = _lines(out)
    assert (line["level"], line["message"]) == ("warn", "adding user")
    assert (line["logger"], line["user"]) == ("console-test", "grace")
    assert line["trace_id"] == "4bf92f3577b34da6a3ce929d0e0e4736"
    assert line["span_id"] == "00f067aa0ba902b7"
    assert line["sampled"] is True
    assert line["code.file.path"] == __file__
    assert line["code.function.name"] == "test_prints_the_record_under_the_current_span"
    assert isinstance(line["code.line.number"], int)
    assert line["time"].endswith("Z")
    assert not any(k.startswith("exception.") for k in line)


def test_direct_handler_retains_valid_reserved_key_overrides():
    out = io.StringIO()
    fields = {
        "level": "fatal",
        "time": "2000-01-01T00:00:00Z",
        "logger": "custom",
        "trace_id": "1" * 32,
        "span_id": "2" * 16,
        "sampled": False,
    }
    with trace.use_span(NonRecordingSpan(SPAN)):
        _logger(out).info("hello", extra=fields)
    (line,) = _lines(out)
    assert line["message"] == "hello"
    for key, value in fields.items():
        assert line[key] == value
        assert "raw." + key not in line


def test_without_a_span():
    out = io.StringIO()
    _logger(out).info("hello")
    (line,) = _lines(out)
    assert not {"trace_id", "span_id", "sampled"} & line.keys()


def test_exception():
    class CardError(Exception):
        pass

    out = io.StringIO()
    try:
        raise CardError("card declined")
    except CardError:
        _logger(out).exception("failed")
    (line,) = _lines(out)
    assert line["level"] == "error"
    assert line["exception.type"] == f"{__name__}.test_exception.<locals>.CardError"
    assert line["exception.message"] == "card declined"
    assert line["exception.stacktrace"].startswith("Traceback")
    assert 'raise CardError("card declined")' in line["exception.stacktrace"]


def test_handler_level_filters():
    out = io.StringIO()
    logger = _logger(out, logging.WARNING)
    logger.info("dropped")
    logger.warning("kept")
    assert [line["message"] for line in _lines(out)] == ["kept"]


def test_a_failing_record_goes_to_handle_error(monkeypatch):
    out = io.StringIO()
    errors = []
    handler = StructuredLogHandler(out)
    monkeypatch.setattr(handler, "handleError", errors.append)
    logger = logging.Logger("console-test", 1)
    logger.addHandler(handler)
    logger.info("%d", "not a number")
    assert out.getvalue() == ""
    assert len(errors) == 1


def test_stderr_by_default():
    assert StructuredLogHandler().stream is sys.stderr


def test_runtime_line():
    out = io.StringIO()
    logger = logging.getLogger("encore.sdk")
    handler = StructuredLogHandler(out)
    logger.addHandler(handler)
    try:
        ctx = SPAN.trace_id.to_bytes(16, "big") + SPAN.span_id.to_bytes(8, "big")
        handle_line(
            2,
            "encore_sdk_core::postgres",
            "slow query",
            '{"db.name":"users","name":"n","exception.message":"boom"}',
            ctx + b"\x01",
        )
        handle_line(5, "", "dropped", "{}", None)
    finally:
        logger.removeHandler(handler)
    (line,) = _lines(out)
    assert line == {
        "time": line["time"],
        "level": "warn",
        "message": "slow query",
        "logger": "encore.sdk",
        "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736",
        "span_id": "00f067aa0ba902b7",
        "sampled": True,
        "encore.runtime.target": "encore_sdk_core::postgres",
        "db.name": "users",
        "raw.name": "n",
        "exception.message": "boom",
    }
