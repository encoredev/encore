"""encore.django's backend.

Django's PostgreSQL backend, connecting where the Encore database is when it
connects.
"""

from __future__ import annotations

from typing import Any, cast

import pytest

pytest.importorskip("django")

from django.conf import settings  # noqa: E402
from django.db.utils import ConnectionHandler  # noqa: E402

from encore.django import database  # noqa: E402
from encore.django.base import DatabaseWrapper  # noqa: E402
from encore.internal import testscope  # noqa: E402
from encore.storage.postgres import DatabaseRef  # noqa: E402

if not settings.configured:
    settings.configure()


class FakeRef:
    """A database handle whose connection string a test sets."""

    connection_string = "postgresql://writer:secret@127.0.0.1:5433/app?sslmode=disable"


def connection(ref: Any) -> DatabaseWrapper:
    """The Django connection of a database whose settings `database` gave."""
    handler = ConnectionHandler({"default": database(cast(DatabaseRef, ref))})
    return cast(DatabaseWrapper, handler["default"])


def test_it_connects_where_the_database_is() -> None:
    params = connection(FakeRef()).get_connection_params()
    assert {k: params[k] for k in ("dbname", "user", "password", "host", "port")} == {
        "dbname": "app",
        "user": "writer",
        "password": "secret",
        "host": "127.0.0.1",
        "port": "5433",
    }
    assert params["sslmode"] == "disable"


def test_it_finds_the_database_when_it_connects() -> None:
    ref = FakeRef()
    conn = connection(ref)
    ref.connection_string = "postgresql://writer@127.0.0.1:5433/the_tests_own"
    assert conn.get_connection_params()["dbname"] == "the_tests_own"


def test_a_connection_of_another_test_is_opened_again(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    conn = connection(FakeRef())
    events: list[str] = []

    def close() -> None:
        events.append("close")
        conn.connection = None

    def connect() -> None:
        events.append("connect")
        conn.connection = object()

    monkeypatch.setattr(conn, "close", close)
    monkeypatch.setattr(conn, "connect", connect)
    first, second = object(), object()

    conn.connection = object()
    conn._encore_test = cast(testscope.Scope, first)
    monkeypatch.setattr(testscope, "current", lambda: first)
    conn.ensure_connection()
    assert events == []

    monkeypatch.setattr(testscope, "current", lambda: second)
    conn.ensure_connection()
    assert events == ["close", "connect"]
