"""The runtime's queued lines reach ``logging`` before the process exits."""

import os
import subprocess
import sys

from runtime_config import runtime_config

# Handles each record slowly, so the runtime's lines are still queued when
# the script ends.
APP = """
import logging, sys, time

class Slow(logging.StreamHandler):
    def emit(self, record):
        time.sleep(0.1)
        super().emit(record)

logging.basicConfig(
    level=logging.DEBUG, handlers=[Slow(sys.stdout)], format="%(name)s %(message)s"
)
import encore.internal.runtime
"""


def test_queued_runtime_lines_are_handled_at_exit() -> None:
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("ENCORE_")
    }
    env["ENCORE_RUNTIME_CONFIG"] = runtime_config()
    env["ENCORE_RUNTIME_LOG"] = "debug"
    out = subprocess.run(
        [sys.executable, "-c", APP],
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert out.returncode == 0, out.stderr
    lines = out.stdout.splitlines()
    assert "encore.sdk encore runtime successfully initialized" in lines, lines
