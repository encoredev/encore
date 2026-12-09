"""Run the ClickHouse suite in a separately configured runtime.

Against a real server: set ENCORE_CLICKHOUSE_TEST_URL to the HTTP interface
of a user that may create databases, users and roles, such as
http://default:pw@127.0.0.1:8123. Skipped when unset. Everything it creates
is prefixed ch_py_ and dropped after.
"""

import os
import subprocess
import sys
from pathlib import Path

import pytest

from clickhouse_test_support import Server, DATABASE, USERS
from runtime_config import ClickHouse, ClickHouseDatabase, runtime_config


@pytest.fixture(scope="module")
def server():
    raw = os.environ.get("ENCORE_CLICKHOUSE_TEST_URL")
    if not raw:
        pytest.skip("ClickHouse tests need ENCORE_CLICKHOUSE_TEST_URL")
    server = Server(raw)
    server.setup()
    try:
        yield server
    finally:
        server.teardown()


def test_clickhouse_native_suite(server):
    reader, writer, admin = (USERS[level] for level in ("reader", "writer", "admin"))
    config = ClickHouse(
        url=server.url,
        databases=[
            ClickHouseDatabase(
                "ch-py", DATABASE, read=reader, write=writer, admin=admin
            ),
            # Only a read user: write access has none to fall back on.
            ClickHouseDatabase("ch-py-read-only", DATABASE, read=reader),
            # Only an admin user, which reads fall back on, kept read-only.
            ClickHouseDatabase("ch-py-admin-only", DATABASE, admin=admin),
        ],
    )
    env = dict(
        os.environ,
        ENCORE_RUNTIME_CONFIG=runtime_config(clickhouse=config),
        ENCORE_CLICKHOUSE_TEST_URL=server.raw,
    )
    result = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-v",
            "--tb=short",
            "-p",
            "no:cacheprovider",
            str(Path(__file__).with_name("clickhouse_integration_suite.py")),
        ],
        env=env,
        capture_output=True,
        text=True,
        timeout=300,
    )
    assert result.returncode == 0, result.stdout + result.stderr
