"""The errors of ``encore.storage.postgres``, against the core's table."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from encore import EncoreError
from encore.storage.postgres import (
    DatabaseError,
    ErrorCode,
    NoRowsError,
    TooManyRowsError,
)

CODES = (
    Path(__file__).resolve().parents[4]
    / "crates/encore_sdk_core/src/postgres/testdata/error_codes.json"
)


def test_error_codes_are_the_cores() -> None:
    """Every code is one the core spells, and the core has no other."""
    want = json.loads(CODES.read_text())["codes"]
    assert [code.value for code in ErrorCode] == want


def test_error_codes_are_strings() -> None:
    assert ErrorCode.UNIQUE_VIOLATION == "unique_violation"
    assert ErrorCode("read_only_transaction") is ErrorCode.READ_ONLY_TRANSACTION


def test_database_error_is_an_encore_error() -> None:
    assert issubclass(DatabaseError, EncoreError)
    assert issubclass(DatabaseError, RuntimeError)


def test_no_rows_is_an_encore_error_and_a_lookup_error() -> None:
    assert issubclass(NoRowsError, EncoreError)
    assert issubclass(NoRowsError, LookupError)
    with pytest.raises(LookupError, match="no rows"):
        raise NoRowsError("query returned no rows")


def test_too_many_rows_is_an_encore_error() -> None:
    assert issubclass(TooManyRowsError, EncoreError)
    assert not issubclass(TooManyRowsError, NoRowsError)


def test_database_error_holds_its_fields() -> None:
    display = (
        'ERROR: duplicate key value violates unique constraint "users_pkey" '
        "(Code unique_violation: SQLSTATE 23505)"
    )
    err = DatabaseError(
        display,
        code="unique_violation",
        sql_state="23505",
        severity="ERROR",
        message='duplicate key value violates unique constraint "users_pkey"',
        detail="Key (id)=(1) already exists.",
        table_name="users",
        constraint_name="users_pkey",
    )
    assert str(err) == display
    assert err.code is ErrorCode.UNIQUE_VIOLATION
    assert err.sql_state == "23505"
    assert err.detail == "Key (id)=(1) already exists."
    assert err.hint is None
    assert err.schema_name is None
    assert err.table_name == "users"
    assert err.column_name is None
    assert err.data_type_name is None
    assert err.constraint_name == "users_pkey"
