"""Tests for the application metadata API.

Two halves. The decoder tests drive `encore.env._decode` on literal documents —
no backend operations — and pin the JSON contract the core
emits. `test_app_meta_end_to_end` then boots the real core through PyO3 with a
runtime config in the environment, proving the two sides agree.
"""

from __future__ import annotations

import datetime
from dataclasses import FrozenInstanceError
import os
import subprocess
import sys
import textwrap

import pytest

from runtime_config import runtime_config

from encore.env import _decode, _parse_time

RAW = {
    "app_id": "app-id-opaque",
    "app_slug": "my-app",
    "environment": {"name": "staging", "type": "development", "cloud": "gcp"},
    "build": {"revision": "abc123"},
    "deploy": {
        "id": "deploy-1",
        "deploy_time": "2026-08-11T09:30:00Z",
        "hosted_services": [{"name": "orders"}, {"name": "users"}],
    },
}


def test_decode_full_document() -> None:
    md = _decode(RAW)

    assert md.app_id == "app-id-opaque"
    assert md.app_slug == "my-app"
    assert md.environment.name == "staging"
    assert md.environment.type == "development"
    assert md.environment.cloud == "gcp"
    assert md.build.revision == "abc123"
    assert md.deploy.id == "deploy-1"
    assert md.deploy.time == datetime.datetime(
        2026, 8, 11, 9, 30, tzinfo=datetime.timezone.utc
    )
    assert [s.name for s in md.deploy.hosted_services] == ["orders", "users"]
    assert md.deploy.worker is None


def test_decode_the_worker_a_process_runs() -> None:
    deploy = {
        "id": "deploy-1",
        "deploy_time": "2026-08-11T09:30:00Z",
        "hosted_services": [{"name": "orders"}],
        "worker": "indexer",
    }
    md = _decode({**RAW, "deploy": deploy})
    assert md.deploy.worker == "indexer"


def test_metadata_is_frozen() -> None:
    md = _decode(RAW)
    with pytest.raises(FrozenInstanceError):
        md.app_slug = "other"  # type: ignore[misc]  # ty: ignore[invalid-assignment]


@pytest.mark.parametrize(
    "value,want",
    [
        # A bare RFC 3339 timestamp, as the core emits for a whole second.
        (
            "2026-08-11T09:30:00Z",
            datetime.datetime(2026, 8, 11, 9, 30, tzinfo=datetime.timezone.utc),
        ),
        # Nanosecond precision: truncated to the microseconds datetime supports.
        (
            "2026-08-11T09:30:00.123456789Z",
            datetime.datetime(
                2026, 8, 11, 9, 30, 0, 123456, tzinfo=datetime.timezone.utc
            ),
        ),
        # Fewer than six fractional digits are padded, not misread as microseconds.
        (
            "2026-08-11T09:30:00.5Z",
            datetime.datetime(
                2026, 8, 11, 9, 30, 0, 500000, tzinfo=datetime.timezone.utc
            ),
        ),
        # A non-UTC offset is preserved.
        (
            "2026-08-11T09:30:00+02:00",
            datetime.datetime(
                2026,
                8,
                11,
                9,
                30,
                tzinfo=datetime.timezone(datetime.timedelta(hours=2)),
            ),
        ),
    ],
)
def test_parse_time(value: str, want: datetime.datetime) -> None:
    assert _parse_time(value) == want


def test_parse_time_falls_back_on_garbage() -> None:
    """An unparseable timestamp must not take down metadata lookup."""
    assert _parse_time("not a time") == datetime.datetime.fromtimestamp(
        0, tz=datetime.timezone.utc
    )
    assert _parse_time(None) == datetime.datetime.fromtimestamp(
        0, tz=datetime.timezone.utc
    )


# The core is a process-wide singleton built from the environment on first use, so
# this runs in a subprocess: it must not fix the runtime config for every other
# test in the session.
END_TO_END = textwrap.dedent(
    """
    from encore.env import app_meta

    md = app_meta()
    assert md.app_id == "app-id-opaque", md.app_id
    assert md.app_slug == "my-app", md.app_slug
    assert md.environment.name == "staging", md.environment.name
    assert md.environment.type == "development", md.environment.type
    assert md.environment.cloud == "gcp", md.environment.cloud
    assert md.deploy.id == "deploy-1", md.deploy.id
    assert md.build.revision == "abc123", md.build.revision
    assert [s.name for s in md.deploy.hosted_services] == ["orders"], md.deploy.hosted_services

    # Cached: the same object every call.
    assert app_meta() is app_meta()

    # The components it looks up come from the core's components document.
    from encore import env

    api = env.gateway("api")
    assert (api.name, api.url) == ("api", "https://api.example.com"), api
    assert api.origins == ["https://api.example.com", "*"], api
    assert env.gateway("admin").url == "https://admin.example.com"
    assert env.frontend("web").url == "https://example.com"
    assert env.gateway("api") is api
    print("ok")
    """
)


def test_app_meta_end_to_end(tmp_path) -> None:
    """Boot the real core over PyO3 and read metadata back out of it."""
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("ENCORE_")
    }
    env["ENCORE_RUNTIME_CONFIG"] = runtime_config()
    # Run from the package root so `import encore` finds the in-place extension.
    cwd = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

    proc = subprocess.run(
        [sys.executable, "-c", END_TO_END],
        env=env,
        cwd=cwd,
        capture_output=True,
        text=True,
    )
    assert proc.returncode == 0, f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
    assert "ok" in proc.stdout
