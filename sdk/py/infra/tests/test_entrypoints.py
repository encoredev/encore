"""Tests for unified entrypoints: listen_addr, start, run options, and shutdown.finish."""

from __future__ import annotations

import os
import subprocess
import sys

import pytest

from runtime_config import runtime_config


def _clean_env(config: str | None = None) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith("ENCORE_") and k != "PORT"
    }
    env["ENCORE_RUNTIME_CONFIG"] = config or runtime_config()
    return env


def test_listen_addr(monkeypatch: pytest.MonkeyPatch) -> None:
    import encore

    monkeypatch.delenv("ENCORE_LISTEN_ADDR", raising=False)
    monkeypatch.delenv("PORT", raising=False)
    assert encore.listen_addr() == "0.0.0.0:8000"

    monkeypatch.setenv("PORT", "9001")
    assert encore.listen_addr() == "0.0.0.0:9001"

    monkeypatch.setenv("ENCORE_LISTEN_ADDR", "127.0.0.1:4321")
    assert encore.listen_addr() == "127.0.0.1:4321"


def test_start_options_logging_and_no_signals() -> None:
    script = """
import asyncio, logging, signal
import encore
from encore.logs import StructuredLogHandler

assert signal.getsignal(signal.SIGTERM) is signal.SIG_DFL
assert not any(isinstance(h, StructuredLogHandler) for h in logging.getLogger().handlers)

async def main():
    await encore.start(logging=False, subscriptions=False)
    assert signal.getsignal(signal.SIGTERM) is signal.SIG_DFL
    assert not any(isinstance(h, StructuredLogHandler) for h in logging.getLogger().handlers)

    await encore.start()
    assert signal.getsignal(signal.SIGTERM) is signal.SIG_DFL
    assert any(isinstance(h, StructuredLogHandler) for h in logging.getLogger().handlers)

    res = await encore.shutdown.finish()
    assert res.code() == 0

asyncio.run(main())
"""
    res = subprocess.run(
        [sys.executable, "-c", script],
        env=_clean_env(),
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert res.returncode == 0, res.stderr


def test_run_without_signals_stops_on_shutdown_begin() -> None:
    script = """
import signal, threading, time
import encore
from encore import shutdown

def trigger():
    time.sleep(0.2)
    assert signal.getsignal(signal.SIGTERM) is signal.SIG_DFL
    shutdown.begin(cooperative=True)

threading.Thread(target=trigger, daemon=True).start()
encore.run(signals=False, logging=False, subscriptions=False)
"""
    res = subprocess.run(
        [sys.executable, "-c", script],
        env=_clean_env(),
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert res.returncode == 0, res.stderr
