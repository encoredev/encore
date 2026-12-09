"""A process with subscriptions exits cleanly, whatever loop they ran on.

A subscription's consumer resolves when Encore shuts down, which can be
after the loop it was started on has closed.
"""

from __future__ import annotations

import os
import subprocess
import sys

import pytest

from runtime_config import runtime_config
from stop_signals import NEW_GROUP, STOP

SUBSCRIPTIONS = """
import asyncio, sys

import encore
from encore import pubsub

topic = pubsub.Topic("orders")


async def handle(message):
    pass


subscriptions = [
    pubsub.Subscription(topic, f"sub-{i}", handler=handle) for i in range(3)
]
"""

# Starts the subscriptions on a loop of its own, as an app served by
# uvicorn does, and exits once that loop has closed.
OWN_LOOP = (
    SUBSCRIPTIONS
    + """

async def main():
    await encore.start()


asyncio.run(main())
"""
)

# Runs under encore.run until SIGTERM, saying when the subscriptions have
# started.
RUN = (
    SUBSCRIPTIONS
    + """
import encore.internal.startup as startup

start = startup.start


async def started(**options):
    await start(**options)
    print("ready", flush=True)


startup.start = started
encore.run()
"""
)


def _env() -> dict[str, str]:
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("ENCORE_")
    }
    env["ENCORE_RUNTIME_CONFIG"] = runtime_config()
    return env


def test_exiting_after_the_subscriptions_loop_closed_is_quiet() -> None:
    for _ in range(3):
        out = subprocess.run(
            [sys.executable, "-c", OWN_LOOP],
            env=_env(),
            capture_output=True,
            text=True,
            timeout=30,
        )
        assert out.returncode == 0, out.stderr
        assert "Traceback" not in out.stderr, out.stderr


def test_encore_run_ends_its_subscriptions_before_closing_its_loop() -> None:
    proc = subprocess.Popen(
        [sys.executable, "-c", RUN],
        env=_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        creationflags=NEW_GROUP,
    )
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            if line.strip() == "ready":
                break
        else:
            pytest.fail(f"exited before it was ready: {proc.wait()}")
        proc.send_signal(STOP)
        _, stderr = proc.communicate(timeout=30)
    finally:
        proc.kill()
    assert proc.returncode == 0, stderr
    assert "Traceback" not in stderr, stderr


# A FastAPI app starting Encore in its lifespan, tested with TestClient,
# whose every `with` runs the lifespan on a loop of its own, closed after.
TEST_CLIENT = (
    SUBSCRIPTIONS
    + """
from contextlib import asynccontextmanager

from fastapi import FastAPI
from fastapi.testclient import TestClient


@asynccontextmanager
async def lifespan(app):
    await encore.start()
    yield


app = FastAPI(lifespan=lifespan)


@app.get("/")
async def root():
    return {"ok": True}


for _ in range(3):
    with TestClient(app) as client:
        assert client.get("/").json() == {"ok": True}
"""
)


def test_a_test_client_s_lifespans_start_encore_on_each_of_their_loops() -> None:
    pytest.importorskip("fastapi")
    out = subprocess.run(
        [sys.executable, "-W", "ignore::DeprecationWarning", "-c", TEST_CLIENT],
        env=_env(),
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert out.returncode == 0, out.stderr
    assert "Traceback" not in out.stderr, out.stderr
