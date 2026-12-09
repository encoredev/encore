"""Run the native Postgres suite in a separately configured runtime."""

import os
import shutil
import subprocess
import sys
from pathlib import Path
from uuid import uuid4

import pytest

from runtime_config import runtime_config


@pytest.fixture(scope="session")
def postgres_host(request):
    """Provide an external server or a disposable local Postgres container."""
    host = os.environ.get("ENCORE_PYTHON_POSTGRES_TEST_HOST")
    if host:
        yield host
        return
    if not shutil.which("docker"):
        if os.environ.get("CI"):
            pytest.fail(
                "Postgres tests require Docker or ENCORE_PYTHON_POSTGRES_TEST_HOST"
            )
        pytest.skip("Postgres tests require Docker or ENCORE_PYTHON_POSTGRES_TEST_HOST")
    name = "encore-python-postgres-" + uuid4().hex
    request.addfinalizer(
        lambda: subprocess.run(
            ["docker", "rm", "--force", name], capture_output=True, timeout=30
        )
    )
    subprocess.run(
        [
            "docker",
            "run",
            "--detach",
            "--rm",
            "--name",
            name,
            "--publish",
            "127.0.0.1::5432",
            "--env",
            "POSTGRES_PASSWORD=encore-test",
            "--health-cmd",
            "pg_isready -U postgres",
            "--health-interval",
            "1s",
            "--health-timeout",
            "3s",
            "--health-retries",
            "30",
            "postgres:17",
        ],
        check=True,
        capture_output=True,
        text=True,
        timeout=120,
    )
    # Docker's health check handles readiness without starting the SDK runtime.
    import time

    deadline = time.monotonic() + 45
    while time.monotonic() < deadline:
        status = subprocess.check_output(
            ["docker", "inspect", "--format", "{{.State.Health.Status}}", name],
            text=True,
            timeout=10,
        ).strip()
        if status == "healthy":
            break
        if status == "unhealthy":
            pytest.fail("Postgres container failed its health check")
        time.sleep(0.2)
    else:
        pytest.fail("Postgres container did not become healthy")
    yield subprocess.check_output(
        ["docker", "port", name, "5432/tcp"],
        text=True,
        timeout=10,
    ).strip()


def test_postgres_native_suite(postgres_host):
    env = dict(
        os.environ, ENCORE_RUNTIME_CONFIG=runtime_config(postgres_host=postgres_host)
    )
    try:
        result = subprocess.run(
            [
                sys.executable,
                "-m",
                "pytest",
                "-v",
                "--tb=short",
                # A test stuck this long dumps every thread's stack, which
                # the timeout below reports.
                "-o",
                "faulthandler_timeout=60",
                str(Path(__file__).with_name("postgres_integration_suite.py")),
            ],
            env=env,
            capture_output=True,
            text=True,
            timeout=300,
        )
    except subprocess.TimeoutExpired as e:
        pytest.fail(f"the suite timed out:\n{_text(e.stdout)}{_text(e.stderr)}")
    assert result.returncode == 0, result.stdout + result.stderr


def _text(output):
    """The output of a timed-out run, which is bytes even with text=True."""
    if isinstance(output, bytes):
        return output.decode(errors="replace")
    return output or ""
