"""ClickHouse handles without a server: what fails before a request is made.

The suite that queries a server is clickhouse_integration_suite.py.
"""

import pytest

from encore import EncoreError
from encore.storage import clickhouse
from encore.storage.clickhouse import (
    Database,
    DatabaseError,
    ErrorKind,
    NoRowsError,
    TooManyRowsError,
    Typed,
    _settings,
)

db = Database("not-configured")


async def test_a_database_without_config_is_unavailable():
    with pytest.raises(DatabaseError) as caught:
        await db.exec("SELECT 1")
    assert caught.value.kind is ErrorKind.UNAVAILABLE
    assert caught.value.code is None
    assert "not-configured" in str(caught.value)
    with pytest.raises(DatabaseError) as caught:
        await db.read().query("SELECT 1").all()
    assert caught.value.kind is ErrorKind.UNAVAILABLE
    with pytest.raises(DatabaseError):
        _ = db.admin().connection_string


async def test_parameters_are_checked_before_any_request():
    with pytest.raises(DatabaseError, match="query parameter 'x': a set") as caught:
        await db.exec("SELECT {x:String}", {"x": {1}})
    assert caught.value.kind is ErrorKind.INVALID_ARGUMENT
    with pytest.raises(DatabaseError, match="not a ClickHouse type"):
        await db.query("SELECT 1", {"x": Typed(1, "Array(")}).all()
    with pytest.raises(DatabaseError, match="row 0's column 'when'"):
        await db.insert("t", [{"when": Typed(1, "DateTime")}])


async def test_values_that_contain_themselves_are_refused():
    cyclic: list = [1]
    cyclic.append(cyclic)
    with pytest.raises(DatabaseError, match="nests deeper than 64") as caught:
        await db.exec("SELECT {x:Array(Int64)}", {"x": cyclic})
    assert caught.value.kind is ErrorKind.INVALID_ARGUMENT
    deep: list = []
    for _ in range(100):
        deep = [deep]
    with pytest.raises(DatabaseError, match="nests deeper than 64"):
        await db.insert("t", [{"x": deep}])
    # A refused value leaves nothing behind: the next one converts.
    with pytest.raises(DatabaseError) as caught:
        await db.exec("SELECT {x:Array(Int64)}", {"x": [1, 2]})
    assert caught.value.kind is ErrorKind.UNAVAILABLE


async def test_an_insert_of_no_rows_makes_no_request():
    result = await db.insert("t", iter(()))
    assert result == clickhouse.ExecResult(0, 0, 0, "")


def test_errors_are_encore_errors():
    assert isinstance(NoRowsError(), DatabaseError)
    assert isinstance(NoRowsError(), LookupError)
    assert NoRowsError().kind is ErrorKind.NO_ROWS
    assert TooManyRowsError().kind is ErrorKind.TOO_MANY_ROWS
    err = DatabaseError("boom", kind="server", code=60, name="UNKNOWN_TABLE")
    assert isinstance(err, EncoreError)
    assert (err.kind, err.code, err.name, str(err)) == (
        ErrorKind.SERVER,
        60,
        "UNKNOWN_TABLE",
        "boom",
    )


def test_settings_are_sent_as_text():
    assert _settings(None) is None
    assert _settings({"a": True, "b": False, "c": 5, "d": "x"}) == [
        ("a", "1"),
        ("b", "0"),
        ("c", "5"),
        ("d", "x"),
    ]


def test_references_and_names():
    assert Database.named("not-configured").name == "not-configured"
    assert db.read()._access == "reader"
    assert db.write()._access == "writer"
    assert db.admin()._access == "admin"
