"""``encore.errs`` against the error tables the SDK core holds."""

from __future__ import annotations

import json
from pathlib import Path

from encore.errs import ErrCode

TABLES = (
    Path(__file__).resolve().parents[4]
    / "crates/encore_sdk_core/src/api/testdata/error_tables.json"
)


def test_http_status_is_the_cores() -> None:
    """Every code is the core's, with the HTTP status the core gives it."""
    want = json.loads(TABLES.read_text())["http_status"]
    assert {code.value: code.http_status for code in ErrCode} == want
