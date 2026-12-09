"""Django database backend loaded for ``"ENGINE": "encore.django"``.

Extends Django's PostgreSQL backend to connect via the Encore runtime proxy.
"""

from __future__ import annotations

from typing import Any, Optional

from django.db.backends.postgresql import base
from psycopg.conninfo import conninfo_to_dict

from ..internal import testscope
from . import _database


class DatabaseWrapper(base.DatabaseWrapper):
    """Django PostgreSQL connection wrapper routed through Encore's runtime proxy."""

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        """Initialize the connection wrapper like Django's PostgreSQL backend."""
        super().__init__(*args, **kwargs)
        # The test the connection was opened in, if any.
        self._encore_test: Optional[testscope.Scope] = None

    def get_connection_params(self) -> dict[str, Any]:
        """Return PostgreSQL connection parameters resolved from the Encore database handle."""
        params = super().get_connection_params()
        ref = _database(self.settings_dict["NAME"])
        params.update(conninfo_to_dict(ref.connection_string))
        return params

    def connect(self) -> None:
        """Open a database connection associated with the active test scope, if any."""
        # Before connecting, which runs queries of its own.
        self._encore_test = testscope.current()
        super().connect()

    def ensure_connection(self) -> None:
        """Ensure a live connection, reconnecting if it belongs to a previous test."""
        # Django keeps a thread's connection from one test to the next; this
        # test's database is another.
        if self.connection is not None and self._encore_test is not testscope.current():
            self.close()
        super().ensure_connection()
