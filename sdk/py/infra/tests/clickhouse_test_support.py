"""A ClickHouse server's setup for the ClickHouse suite: its database, roles and users."""

from __future__ import annotations

import base64
import urllib.error
import urllib.parse
import urllib.request

#: The database the suite queries, on the server.
DATABASE = "ch_py_db"

#: Each access level's user, as Encore's role hierarchy has them: a user
#: holds only the role of its level, which holds the grants.
USERS = {
    "reader": ("ch_py_reader", "ch-py-r"),
    "writer": ("ch_py_writer", "ch-py-w"),
    "admin": ("ch_py_admin", "ch-py-a"),
}

#: Each level's grants on the database, as the design's table has them.
GRANTS = {
    "reader": "SELECT, SHOW",
    "writer": "SELECT, SHOW, INSERT, ALTER UPDATE, ALTER DELETE",
    "admin": "ALL",
}


class Server:
    """A server reached as a user that may create databases, users and roles."""

    def __init__(self, raw: str) -> None:
        self.raw = raw
        parts = urllib.parse.urlsplit(raw)
        self.user = urllib.parse.unquote(parts.username or "default")
        self.password = urllib.parse.unquote(parts.password or "")
        netloc = parts.hostname or "127.0.0.1"
        if parts.port:
            netloc += f":{parts.port}"
        self.url = urllib.parse.urlunsplit((parts.scheme, netloc, "/", "", ""))

    def run(self, sql: str) -> str:
        """Run a statement as the admin user and return the response body."""
        request = urllib.request.Request(self.url, data=sql.encode(), method="POST")
        auth = base64.b64encode(f"{self.user}:{self.password}".encode()).decode()
        request.add_header("Authorization", f"Basic {auth}")
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                return response.read().decode()
        except urllib.error.HTTPError as e:
            raise RuntimeError(f"{sql}: {e.read().decode()}") from e

    def setup(self) -> None:
        self.teardown()
        self.run(f"CREATE DATABASE {DATABASE}")
        for level, (user, password) in USERS.items():
            role = f"{DATABASE}_{level}"
            self.run(f"CREATE ROLE {role}")
            self.run(f"GRANT {GRANTS[level]} ON {DATABASE}.* TO {role}")
            self.run(f"CREATE USER {user} IDENTIFIED BY '{password}'")
            self.run(f"GRANT {role} TO {user}")

    def teardown(self) -> None:
        users = ", ".join(user for user, _ in USERS.values())
        roles = ", ".join(f"{DATABASE}_{level}" for level in USERS)
        self.run(f"DROP USER IF EXISTS {users}")
        self.run(f"DROP ROLE IF EXISTS {roles}")
        self.run(f"DROP DATABASE IF EXISTS {DATABASE} SYNC")
