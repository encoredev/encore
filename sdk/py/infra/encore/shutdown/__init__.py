"""Start Encore shutdown and observe its progress."""

from __future__ import annotations

from enum import Enum
import threading
from typing import Callable

from ..internal.runtime import (
    EncoreError,
    _native,
    install_signal_handlers,
    runtime,
)

_begin_lock = threading.Lock()
_begin_listeners: list[Callable[[], None]] = []


def _on_begin(callback: Callable[[], None]) -> Callable[[], None]:
    """Register a one-shot callback invoked when ``begin()`` is called."""
    with _begin_lock:
        if phase() is not ShutdownPhase.NOT_STARTED:
            callback()
            return lambda: None
        _begin_listeners.append(callback)

    def remove() -> None:
        with _begin_lock:
            try:
                _begin_listeners.remove(callback)
            except ValueError:
                pass

    return remove


class ShutdownError(EncoreError):
    """Encore cleanup failed or shutdown progress could not be observed."""


class ShutdownPhase(Enum):
    """A phase of the Encore runtime's shutdown process.

    Attributes:
        NOT_STARTED: Shutdown has not started.
        STARTED: Pub/Sub intake is stopping and active work is draining.
            The host remains responsible for its HTTP server.
        CLEANUP: Encore is cleaning up resources and flushing telemetry.
        COMPLETED: Cleanup has finished, including if it failed. Inspect
            the result or exception to determine the outcome.
    """

    NOT_STARTED = "NOT_STARTED"
    STARTED = "started"
    CLEANUP = "cleanup"
    COMPLETED = "completed"

    @classmethod
    def _from_native(cls, native: _native.ShutdownPhase) -> "ShutdownPhase":
        if native == _native.ShutdownPhase.NotStarted:
            return cls.NOT_STARTED
        if native == _native.ShutdownPhase.Started:
            return cls.STARTED
        if native == _native.ShutdownPhase.Cleanup:
            return cls.CLEANUP
        if native == _native.ShutdownPhase.Completed:
            return cls.COMPLETED
        raise ValueError(f"Unknown shutdown phase: {native!r}")


class ShutdownResult(Enum):
    """The outcome of completed shutdown.

    Native cleanup failures raise ShutdownError.

    Attributes:
        SUCCESS: Cleanup finished before the deadline.
        TIMEOUT: The deadline expired before cleanup finished.
        FAILED: A failure value; native failures raise ShutdownError instead.
    """

    SUCCESS = "success"
    TIMEOUT = "timeout"
    FAILED = "failed"

    def code(self) -> int:
        """Return 0 for success or 1 for any other outcome."""
        return 0 if self is ShutdownResult.SUCCESS else 1

    @classmethod
    def _from_native(cls, native: _native.ShutdownResult) -> "ShutdownResult":
        if native == _native.ShutdownResult.Success:
            return cls.SUCCESS
        if native == _native.ShutdownResult.Timeout:
            return cls.TIMEOUT
        if native == _native.ShutdownResult.Failed:
            raise ShutdownError("Encore resource cleanup failed")

        raise ValueError(f"Unknown shutdown result: {native!r}")


def begin(cooperative: bool = False) -> None:
    """Start shutdown and stop accepting new Pub/Sub messages.

    All callers share one shutdown process. Calls are safe concurrently and
    idempotent: the first call chooses the mode, and later calls do not restart
    shutdown or reset its deadline.

    Args:
        cooperative: Whether to wait for mark_application_drained() before
            entering CLEANUP, unless the shutdown deadline expires first.
    """
    runtime().begin_shutdown(cooperative=cooperative)
    with _begin_lock:
        listeners = list(_begin_listeners)
        _begin_listeners.clear()
    for cb in listeners:
        cb()


def watch_signals() -> None:
    """Install Encore's SIGTERM (and Windows SIGBREAK/stop-request) handlers.

    Opt in to Encore-managed shutdown signals when bringing your own server
    instead of using ``encore.run()``. Leaves non-default application signal
    handlers intact and does nothing in tests.
    """
    install_signal_handlers()


async def finish() -> ShutdownResult:
    """Finish graceful shutdown and wait for Encore cleanup to complete.

    If shutdown has not begun yet, begins a non-cooperative shutdown. If a
    cooperative shutdown is already in progress, marks the application as
    drained. Returns the final :class:`ShutdownResult` once cleanup finishes.
    """
    if phase() is ShutdownPhase.NOT_STARTED:
        begin(cooperative=False)
    else:
        mark_application_drained()
    return await completed()


async def completed() -> ShutdownResult:
    """Wait for actual cleanup completion, even after a timeout.

    Call begin() first. Cancelling this wait does not cancel shutdown.

    Returns:
        The shared shutdown outcome after cleanup has finished. A timeout
        remains a timeout even if cleanup later finishes successfully.

    Raises:
        ShutdownError: Shutdown has not begun, cleanup fails, or completion
            cannot be observed.
    """
    try:
        result = await runtime().completed()
    except EncoreError as exc:
        raise ShutdownError(str(exc)) from exc
    return ShutdownResult._from_native(result)


def phase() -> ShutdownPhase:
    """Return the current shutdown phase, including before shutdown begins."""
    return ShutdownPhase._from_native(runtime().phase())


async def started() -> None:
    """Wait until shutdown has reached or passed STARTED.

    Call begin() first. Cancelling this wait does not cancel shutdown.

    Raises:
        ShutdownError: Shutdown has not begun or progress cannot be observed.
    """
    try:
        await runtime().started()
    except EncoreError as exc:
        raise ShutdownError(str(exc)) from exc


async def cleanup() -> None:
    """Wait until shutdown has reached or passed CLEANUP.

    Call begin() first. Cancelling this wait does not cancel shutdown.

    Raises:
        ShutdownError: Shutdown has not begun or progress cannot be observed.
    """
    try:
        await runtime().cleanup()
    except EncoreError as exc:
        raise ShutdownError(str(exc)) from exc


def force_cleanup() -> None:
    """Request CLEANUP without waiting for active work to drain.

    Call begin() first. Repeated calls are harmless. Await cleanup() to
    observe the transition and completed() to await completion. Active
    handlers are not terminated and may lose access to closing resources.
    Forcing cleanup alone does not change the result to TIMEOUT.

    Raises:
        ShutdownError: Shutdown has not begun or cleanup cannot be forced.
    """
    try:
        runtime().force_cleanup()
    except EncoreError as exc:
        raise ShutdownError(str(exc)) from exc


def mark_application_drained() -> None:
    """Notify Encore that all application-initiated work has completed.

    This includes work such as processing incoming HTTP requests. Call this
    when begin(cooperative=True) was used to advance from STARTED to CLEANUP
    without waiting for the deadline. Repeated calls are harmless.
    """
    runtime().mark_application_drained()
