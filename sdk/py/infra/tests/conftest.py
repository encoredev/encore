"""Configure the real runtime before test modules import the SDK."""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
from pathlib import Path

import pytest

from runtime_config import runtime_config

#: The configs the runtime is given, as (name, service, schema, value). The
#: process hosts `orders`, whose own config `checkout` is.
# (name, the services it is given to, schema, value)
TEST_CONFIGS: list[tuple[str, list[str], str, str]] = [
    (
        "checkout",
        ["orders"],
        json.dumps(
            {
                "type": "object",
                "properties": {
                    "max_items": {"type": "integer", "minimum": 1},
                    "currencies": {"type": "array", "items": {"type": "string"}},
                    "timeout": {
                        "type": "string",
                        "x-encore-format": "duration",
                        "pattern": "^([0-9]+(\\.[0-9]+)?(ns|us|µs|ms|s|m|h))+$",
                    },
                    "stripe_key": {"x-encore-secret": "StripeKey"},
                },
                "required": ["max_items"],
                "additionalProperties": False,
            }
        ),
        json.dumps({"max_items": 50, "currencies": ["USD"], "timeout": "1m30s"}),
    ),
    (
        "flags",
        ["*"],
        json.dumps(
            {
                "type": "object",
                "properties": {"new_checkout": {"type": "boolean"}},
                "additionalProperties": False,
            }
        ),
        json.dumps({"new_checkout": True}),
    ),
]


#: The Redis server the tests' databases are on, when conftest started it.
_redis: subprocess.Popen[str] | None = None


def pytest_configure() -> None:
    # The file the runtime watches for new config values (see test_config).
    live = os.environ.setdefault(
        "ENCORE_TEST_CONFIG_FILE",
        os.path.join(tempfile.mkdtemp(prefix="encore-config-"), "configs.json"),
    )
    if "ENCORE_RUNTIME_CONFIG" in os.environ:
        return
    os.environ["ENCORE_RUNTIME_CONFIG"] = runtime_config(
        redis_host=os.environ.get("ENCORE_PYTHON_REDIS_TEST_HOST") or _start_redis(),
        redis_databases=("public-redis", "test-redis"),
        configs=TEST_CONFIGS,
        config_file=live,
    )


def pytest_unconfigure() -> None:
    if _redis is not None:
        _redis.terminate()
        _redis.wait(timeout=10)


def _start_redis() -> str:
    """Start encore-miniredis-server, with scripting, and return its address.

    The runtime embeds no Redis of its own, so the tests that use one need a
    server. The crate is built on first use; later runs find it built.
    """
    global _redis
    root = Path(__file__).resolve().parents[4]
    build = subprocess.run(
        [
            "cargo",
            "build",
            "--quiet",
            "--locked",
            "--manifest-path",
            str(root / "Cargo.toml"),
            "--package",
            "encore-miniredis",
            "--features",
            "tls,lua",
            "--bin",
            "encore-miniredis-server",
            "--message-format",
            "json-render-diagnostics",
        ],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    )
    server = next(
        artifact["executable"]
        for artifact in map(json.loads, build.stdout.splitlines())
        if artifact.get("reason") == "compiler-artifact" and artifact.get("executable")
    )
    _redis = subprocess.Popen(
        [server], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
    )
    assert _redis.stdin is not None and _redis.stdout is not None
    _redis.stdin.write("bind 127.0.0.1\n")
    _redis.stdin.close()
    # It prints PORT=<n> once it listens.
    port = _redis.stdout.readline().strip().removeprefix("PORT=")
    return f"127.0.0.1:{port}"


@pytest.fixture(autouse=True)
def _service_discovery(monkeypatch: pytest.MonkeyPatch) -> None:
    """Client tests replace the runtime and reuse service names across servers."""
    from encore import env
    from encore.clients import _propagate

    monkeypatch.setattr(env, "_services", {})
    monkeypatch.setattr(_propagate, "_origins", set())


@pytest.fixture
def backend(monkeypatch: pytest.MonkeyPatch):
    """A fake pipeline behind Encore's tracers."""
    from encore.tracing import TracerProvider, tracer_provider
    from fake_tracing import FakeBackend

    fake = FakeBackend()
    provider = tracer_provider()
    assert isinstance(provider, TracerProvider)
    monkeypatch.setattr(provider, "_backend", fake)
    for tracer in provider._tracers.values():
        monkeypatch.setattr(tracer, "_backend", fake)
    # Tracers created during the test are dropped after it.
    monkeypatch.setattr(provider, "_tracers", dict(provider._tracers))
    return fake
