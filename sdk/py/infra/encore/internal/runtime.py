"""The process-wide runtime singleton over the native extension.

This is the Python analogue of ``sdk/ts/infra/internal/runtime/mod.ts``: the
native module wraps ``encore_sdk_core`` over PyO3, and the rest of the ``encore``
package builds an ergonomic API on top of the runtime handle.

The runtime is initialized synchronously when this module is imported, matching
the TypeScript SDK. Encore must supply runtime configuration before application
imports; initialization errors fail startup before requests are served.
"""

from __future__ import annotations

import atexit
import json
import os
import signal
import sys
import threading

from ._loader import _native, _runtime_relative_path  # noqa: F401
from . import testscope

# The native error type, re-exported for callers that want to catch it.
EncoreError = _native.EncoreError

from ..logs._runtime import handle_line as _handle_runtime_line  # noqa: E402

_native.set_runtime_log_handler(_handle_runtime_line)

#: How long the runtime's queued lines may take to reach ``logging`` at exit.
_RUNTIME_LOG_FLUSH = 1.0

#: How long the runtime's threads in Python may take to leave it at exit.
_LEAVE_PYTHON = 1.0


def _exit() -> None:
    """Flush queued runtime log lines to ``logging``, then detach runtime threads.

    After this runs, runtime threads will no longer enter Python, preventing
    crashes during interpreter finalization.
    """
    lost = _native.flush_runtime_log(_RUNTIME_LOG_FLUSH)
    if lost:
        print(f"encore: dropped {lost} runtime log lines on exit", file=sys.stderr)
    _native.exiting(_LEAVE_PYTHON)


# Registered first, so it runs after the exit handlers registered later.
atexit.register(_exit)

# Instrumentations read this at import; Encore records stable semconv (ADR 0004).
os.environ.setdefault("OTEL_SEMCONV_STABILITY_OPT_IN", "http")

_runtime = _native.Runtime(test_runner=testscope.runner())

# What the app's .env files set, for a test run without `encore test`, which
# would have started the process with them: for those it lacks.
for _name, _value in _runtime.test_dotenv():
    os.environ.setdefault(_name, _value)


#: The signals that stop a process unaware of shutdown, skipping atexit: SIGTERM,
#: and on Windows, where no process can send another SIGTERM, Ctrl-Break, the
#: console event a process group of its own can be sent.
_STOP_SIGNALS = (
    (signal.SIGTERM, signal.SIGBREAK) if sys.platform == "win32" else (signal.SIGTERM,)
)

#: The outcome of the shutdown at exit, once run: whether it completed in time.
_shutdown_ok: bool | None = None


def _shutdown() -> bool:
    """Drain infrastructure and flush telemetry once.

    Wait for an existing application-initiated shutdown if one has begun.

    Returns:
        Whether shutdown completed within its deadline.
    """
    global _shutdown_ok
    if _shutdown_ok is not None:
        return _shutdown_ok
    # Imports nothing, and runs no event loop: it runs at exit, and in the
    # SIGTERM handler, which may interrupt an import.
    if threading.current_thread() is threading.main_thread():
        # A repeated SIGTERM must not interrupt the flush.
        for stop in _STOP_SIGNALS:
            signal.signal(stop, signal.SIG_IGN)
    _runtime.begin_shutdown()
    try:
        result = _runtime.wait_completed()
    except EncoreError as exc:
        print(f"encore: shutdown failed: {exc}", file=sys.stderr)
        result = None
    if result == _native.ShutdownResult.Failed:
        print(
            "encore: shutdown failed: Encore resource cleanup failed", file=sys.stderr
        )
    _shutdown_ok = result == _native.ShutdownResult.Success
    return _shutdown_ok


def _shutdown_at_exit() -> None:
    _shutdown()


def _exit_on_sigterm(signum: int, frame: object) -> None:
    """Exit with 0 if shutdown completes in time, or 1 otherwise."""
    # A repeated SIGTERM must not run the exit handlers again.
    for stop in _STOP_SIGNALS:
        signal.signal(stop, signal.SIG_IGN)
    # Encore's shutdown first, as when this handler raised SystemExit: an exit
    # handler that is slow, or never returns, must not hold it back.
    code = 0 if _shutdown() else 1
    # What a normal exit runs and ``os._exit`` skips: the app's exit handlers,
    # ``logging.shutdown``, and the flush of the runtime's queued log lines.
    try:
        atexit._run_exitfuncs()
    except BaseException:
        pass
    for stream in (sys.stdout, sys.stderr):
        try:
            if stream is not None:
                stream.flush()
        except Exception:
            pass
    # Exit directly instead of raising SystemExit: if the signal interrupted a
    # weakref callback or __del__ finalizer, CPython swallows SystemExit as an
    # unraisable exception and leaves the process hanging until SIGKILL.
    os._exit(code)


def _testing() -> bool:
    """Whether the process runs tests, where the test runner owns SIGTERM."""
    meta = json.loads(_runtime.app_meta_json())
    return (meta.get("environment") or {}).get("type") == "test"


#: Whether a thread waits for Encore's stop request.
_listening = False


def listen_stop_request() -> None:
    """On Windows, translate Encore's stop request into SIGBREAK.

    Once a process listens for stop requests, Encore signals shutdown through
    this channel instead of sending Ctrl-Break, so call this only after a
    SIGBREAK handler is installed. When a stop request arrives, a background
    thread raises SIGBREAK so both the signal handler and any wakeup fd see it.
    Subsequent calls are no-ops.
    """
    global _listening
    if sys.platform != "win32" or _listening:
        return
    _listening = True
    threading.Thread(target=_wait_stop_request, daemon=True).start()


def _wait_stop_request() -> None:
    try:
        requested = _runtime.wait_stop_request()
    except OSError as exc:
        print(f"encore: failed to wait for stop request: {exc}", file=sys.stderr)
        return
    if requested and sys.platform == "win32":
        signal.raise_signal(signal.SIGBREAK)


atexit.register(_shutdown_at_exit)

_signals_installed = False


def install_signal_handlers() -> None:
    """Install SIGTERM (and Windows SIGBREAK/stop-request) shutdown handlers.

    Only installs on the main thread outside test environments, and leaves any
    non-default application handler intact. Subsequent calls are no-ops.
    """
    global _signals_installed
    if _signals_installed:
        return
    if threading.current_thread() is not threading.main_thread() or _testing():
        return
    _signals_installed = True
    for stop in _STOP_SIGNALS:
        if signal.getsignal(stop) is signal.SIG_DFL:
            signal.signal(stop, _exit_on_sigterm)
    # And Encore's stop request, if Ctrl-Break now shuts the process down.
    if (
        sys.platform == "win32"
        and signal.getsignal(signal.SIGBREAK) is _exit_on_sigterm
    ):
        listen_stop_request()


def runtime() -> _native.Runtime:
    """Return the process-wide core runtime.

    The runtime is initialized from the ambient ENCORE_* environment when
    this module is imported. Resources are resolved by name using its config.
    """
    return _runtime


def version() -> str:
    """Return the version of the Encore runtime in use."""
    return _native.Runtime.version()
