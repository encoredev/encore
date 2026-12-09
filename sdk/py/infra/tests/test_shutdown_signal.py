"""Verify that spans reach the collector when a process receives SIGTERM.

On Windows, Ctrl-Break, which stops a process as SIGTERM does elsewhere. The
application runs in a child process exporting to a local OTLP receiver.
"""

import os
import subprocess
import sys
import time

import pytest

from otlp_receiver import Receiver, runtime_config
from stop_signals import NEW_GROUP, STOP, StopEvent

SPAN = """
from encore import shutdown
from encore.tracing import tracer_provider

shutdown.watch_signals()
tracer_provider().get_tracer("app").start_span("ended before signal").end()
"""

# Serves until stopped, unaware of shutdown.
UNAWARE = """
import time

print("ready", flush=True)
while True:
    time.sleep(1)
"""

# Stops serving on SIGTERM (on Windows, SIGBREAK), then restores the signal's
# previous handler and raises it again, as uvicorn does.
UVICORN = """
import signal, sys, time

sig = signal.SIGBREAK if sys.platform == "win32" else signal.SIGTERM
stop = []
previous = signal.signal(sig, lambda *_: stop.append(1))
print("ready", flush=True)
while not stop:
    time.sleep(0.01)
signal.signal(sig, previous)
signal.raise_signal(sig)
time.sleep(5)
"""


# Begins a cooperative shutdown and never drains: it times out.
STUCK = """
from encore import shutdown

shutdown.watch_signals()
shutdown.begin(cooperative=True)
print("ready", flush=True)
while True:
    time.sleep(1)
"""

# Fails any import, as one the SIGTERM handler interrupted would: Encore's
# tools stop a service as soon as it listens, often mid-import.
IMPORTS_FAIL = """
import sys, time

from encore import shutdown

shutdown.watch_signals()
for name in ("asyncio", "encore.shutdown"):
    sys.modules[name] = None
print("ready", flush=True)
while True:
    time.sleep(1)
"""

# Whether a SIGTERM handler is installed after watch_signals().
HANDLER = """
import signal

from encore import shutdown

before = signal.getsignal(signal.SIGTERM) is signal.SIG_DFL
shutdown.watch_signals()
after = signal.getsignal(signal.SIGTERM) is signal.SIG_DFL
print(f"{before},{after}")
"""

# Whether the process waits for Encore's stop request; with "own", once the
# app has a stop signal handler of its own, which Encore's does not replace.
LISTENS = """
import signal, sys

if sys.argv[1:] == ["own"]:
    signal.signal(getattr(signal, "SIGBREAK", signal.SIGTERM), lambda *_: None)

import encore.internal.runtime as runtime
from encore import shutdown

shutdown.watch_signals()
print(runtime._listening)
"""

# Registers an exit handler, then serves until stopped.
AT_EXIT = """
import atexit, time

from encore import shutdown

atexit.register(lambda: print("exit handler ran", flush=True))
shutdown.watch_signals()
print("ready", flush=True)
while True:
    time.sleep(1)
"""

# Registers an exit handler that never returns, then serves until stopped.
AT_EXIT_BLOCKS = """
import atexit, time

atexit.register(lambda: time.sleep(3600))
print("ready", flush=True)
while True:
    time.sleep(1)
"""

# Environment.Type TEST.
TYPE_TEST = 4


def _env(config: str) -> dict[str, str]:
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("ENCORE_")
    }
    env["ENCORE_RUNTIME_CONFIG"] = config
    return env


def test_a_timed_out_shutdown_exits_1() -> None:
    receiver = Receiver()
    proc = subprocess.Popen(
        [sys.executable, "-c", "import time\nimport encore\n" + STUCK],
        env=_env(runtime_config(receiver.endpoint, total_secs=1)),
        stdout=subprocess.PIPE,
        text=True,
        creationflags=NEW_GROUP,
    )
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            if line.strip() == "ready":
                break
        else:
            pytest.fail(f"app exited before it was ready: {proc.wait()}")
        proc.send_signal(STOP)
        code = proc.wait(timeout=20)
    finally:
        proc.kill()
        receiver.close()
    assert code == 1


def test_no_sigterm_handler_on_import_or_under_tests() -> None:
    receiver = Receiver()
    try:
        for env_type, expected in [(TYPE_TEST, "True,True"), (None, "True,False")]:
            out = subprocess.run(
                [sys.executable, "-c", HANDLER],
                env=_env(runtime_config(receiver.endpoint, env_type=env_type)),
                capture_output=True,
                text=True,
                timeout=20,
            )
            assert out.stdout.strip() == expected, (env_type, out.stderr)
    finally:
        receiver.close()


@pytest.mark.parametrize("app", [UNAWARE, UVICORN], ids=["unaware", "uvicorn"])
def test_sigterm_flushes_ended_spans(app: str) -> None:
    receiver = Receiver()
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("ENCORE_")
    }
    env["ENCORE_RUNTIME_CONFIG"] = runtime_config(receiver.endpoint)
    # Nothing is exported on a timer while the test runs.
    env["OTEL_BSP_SCHEDULE_DELAY"] = "60000"
    proc = subprocess.Popen(
        [sys.executable, "-c", SPAN + app],
        env=env,
        stdout=subprocess.PIPE,
        text=True,
        creationflags=NEW_GROUP,
    )
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            if line.strip() == "ready":
                break
        else:
            pytest.fail(f"app exited before it was ready: {proc.wait()}")
        proc.send_signal(STOP)
        code = proc.wait(timeout=20)
    finally:
        proc.kill()
        receiver.close()
    assert ("ended before signal", True) in receiver.spans, f"span lost; exit {code}"
    assert code == 0


def test_sigterm_runs_the_exit_handlers() -> None:
    receiver = Receiver()
    proc = subprocess.Popen(
        [sys.executable, "-c", AT_EXIT],
        env=_env(runtime_config(receiver.endpoint)),
        stdout=subprocess.PIPE,
        text=True,
        creationflags=NEW_GROUP,
    )
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            if line.strip() == "ready":
                break
        else:
            pytest.fail(f"app exited before it was ready: {proc.wait()}")
        proc.send_signal(STOP)
        out, _ = proc.communicate(timeout=20)
    finally:
        proc.kill()
        receiver.close()
    assert "exit handler ran" in out
    assert proc.returncode == 0


def test_an_exit_handler_that_blocks_does_not_hold_back_the_flush() -> None:
    receiver = Receiver()
    env = _env(runtime_config(receiver.endpoint))
    # Nothing is exported on a timer while the test runs.
    env["OTEL_BSP_SCHEDULE_DELAY"] = "60000"
    proc = subprocess.Popen(
        [sys.executable, "-c", SPAN + AT_EXIT_BLOCKS],
        env=env,
        stdout=subprocess.PIPE,
        text=True,
        creationflags=NEW_GROUP,
    )
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            if line.strip() == "ready":
                break
        else:
            pytest.fail(f"app exited before it was ready: {proc.wait()}")
        proc.send_signal(STOP)
        deadline = time.monotonic() + 10
        while not receiver.spans and time.monotonic() < deadline:
            time.sleep(0.05)
        exited = proc.poll()
    finally:
        proc.kill()
        receiver.close()
    assert ("ended before signal", True) in receiver.spans
    assert exited is None, "the exit handler still runs"


def test_the_sigterm_handler_imports_nothing() -> None:
    receiver = Receiver()
    proc = subprocess.Popen(
        [sys.executable, "-c", IMPORTS_FAIL],
        env=_env(runtime_config(receiver.endpoint)),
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
            pytest.fail(f"app exited before it was ready: {proc.wait()}")
        proc.send_signal(STOP)
        _, stderr = proc.communicate(timeout=20)
    finally:
        proc.kill()
        receiver.close()
    assert proc.returncode == 0, stderr
    assert "Traceback" not in stderr, stderr


def test_without_a_stop_event_nothing_waits_for_the_stop_request() -> None:
    from encore.internal.runtime import runtime

    assert runtime().wait_stop_request() is False


def test_only_a_process_stopped_on_ctrl_break_waits_for_the_stop_request() -> None:
    # On Windows, where the request replaces Ctrl-Break, and the stop signal
    # handler is Encore's; never under tests.
    listens = str(sys.platform == "win32")
    receiver = Receiver()
    try:
        for env_type, args, expected in [
            (None, [], listens),
            (TYPE_TEST, [], "False"),
            (None, ["own"], "False"),
        ]:
            out = subprocess.run(
                [sys.executable, "-c", LISTENS, *args],
                env=_env(runtime_config(receiver.endpoint, env_type=env_type)),
                capture_output=True,
                text=True,
                timeout=20,
            )
            assert out.stdout.strip() == expected, (env_type, args, out.stderr)
    finally:
        receiver.close()


@pytest.mark.skipif(sys.platform != "win32", reason="Encore's stop event is Windows'")
def test_a_stop_request_flushes_ended_spans() -> None:
    receiver = Receiver()
    event = StopEvent()
    env = _env(runtime_config(receiver.endpoint))
    env["ENCORE_STOP_EVENT"] = event.name
    # Nothing is exported on a timer while the test runs.
    env["OTEL_BSP_SCHEDULE_DELAY"] = "60000"
    proc = subprocess.Popen(
        [sys.executable, "-c", SPAN + UNAWARE],
        env=env,
        stdout=subprocess.PIPE,
        text=True,
        creationflags=NEW_GROUP,
    )
    try:
        assert proc.stdout is not None
        for line in proc.stdout:
            if line.strip() == "ready":
                break
        else:
            pytest.fail(f"app exited before it was ready: {proc.wait()}")
        assert event.listened(10)
        # As Encore asks a process waiting for it: no Ctrl-Break.
        event.request()
        code = proc.wait(timeout=20)
    finally:
        proc.kill()
        receiver.close()
        event.close()
    assert ("ended before signal", True) in receiver.spans, f"span lost; exit {code}"
    assert code == 0
