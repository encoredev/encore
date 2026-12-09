"""Django database backend for Encore PostgreSQL databases.

Configure a Django database to use an Encore database with :func:`database`::

    from encore.django import database
    from storage.resources import db

    DATABASES = {"default": database(db.write())}

Django connects using ``psycopg`` just like any PostgreSQL database, except
the connection parameters are resolved when connecting rather than when
settings are loaded. Under ``encore test``, each test gets its own isolated
database that is created when the test starts: connections target the active
test's database, and connections left over from an earlier test are closed and
reopened automatically.
"""

from __future__ import annotations

import threading
from typing import Any

from ..storage.postgres import DatabaseRef

_lock = threading.Lock()
# The databases settings name, by the NAME they have there.
_databases: dict[str, DatabaseRef] = {}


def database(ref: DatabaseRef, **settings: Any) -> dict[str, Any]:
    """Build a Django ``DATABASES`` entry backed by an Encore database handle.

    Args:
        ref: A database handle obtained from ``db.write()`` or ``db.read()``
            (which also determines the service's granted access level).
        **settings: Additional Django database settings, such as
            ``CONN_MAX_AGE`` or ``OPTIONS``.

    Returns:
        A dictionary suitable for Django's ``DATABASES`` setting.
    """
    with _lock:
        name = f"encore-{len(_databases)}"
        _databases[name] = ref
    return {**settings, "ENGINE": "encore.django", "NAME": name}


def _database(name: str) -> DatabaseRef:
    """Look up the database handle registered under Django settings NAME ``name``."""
    try:
        return _databases[name]
    except KeyError:
        raise LookupError(
            f"unknown Encore database {name!r} in Django settings: configure it "
            "with encore.django.database(db.write()) instead of setting ENGINE/NAME manually"
        ) from None
