"""The signals that stop or interrupt a child process, on each system.

On Unix, SIGTERM stops a process and SIGINT interrupts it. Windows has no
signals for one process to send another: ``Popen.send_signal`` ends the child
outright for SIGTERM, and refuses SIGINT. What it can send is a console event,
Ctrl-Break, to a process group of its own, as Encore does to interrupt a
process: the SDK takes it as an interrupt, as Ctrl-C, and as a stop. Encore
asks a process that waits for it to stop through an event instead:
``StopEvent``.
"""

from __future__ import annotations

import signal
import subprocess
import sys
from typing import Any

if sys.platform == "win32":
    #: The ``creationflags`` of a child to send these to: on Windows, the
    #: first of a process group of its own, which Ctrl-Break is sent to.
    NEW_GROUP = subprocess.CREATE_NEW_PROCESS_GROUP
    #: What ``Popen.send_signal`` takes to stop a child, as Encore does.
    STOP = signal.CTRL_BREAK_EVENT
    #: What ``Popen.send_signal`` takes to interrupt a child, as Ctrl-C does.
    INTERRUPT = signal.CTRL_BREAK_EVENT
else:
    NEW_GROUP = 0
    STOP = signal.SIGTERM
    INTERRUPT = signal.SIGINT


class StopEvent:
    """The stop event Encore gives a child on Windows, as the daemon makes it.

    The child is named it in ``ENCORE_STOP_EVENT``, and sets the event
    ``<name>-listening`` once it waits on it; Encore then asks it to stop by
    setting it, and sends it no Ctrl-Break.
    """

    _kernel32: Any
    _stop: Any
    _listening: Any

    def __init__(self) -> None:
        if sys.platform != "win32":
            raise NotImplementedError("stop events are Windows'")
        import ctypes
        import os
        import uuid
        from ctypes import wintypes

        k = ctypes.WinDLL("kernel32", use_last_error=True)
        k.CreateEventW.restype = wintypes.HANDLE
        k.CreateEventW.argtypes = [
            ctypes.c_void_p,
            wintypes.BOOL,
            wintypes.BOOL,
            wintypes.LPCWSTR,
        ]
        k.SetEvent.argtypes = [wintypes.HANDLE]
        k.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
        k.WaitForSingleObject.restype = wintypes.DWORD
        k.CloseHandle.argtypes = [wintypes.HANDLE]
        self._kernel32 = k
        self.name = f"Local\\encore-stop-test-{os.getpid()}-{uuid.uuid4().hex}"
        # Manual-reset and unset, as the daemon's.
        self._stop = k.CreateEventW(None, True, False, self.name)
        self._listening = k.CreateEventW(None, True, False, self.name + "-listening")
        if not self._stop or not self._listening:
            raise ctypes.WinError(ctypes.get_last_error())

    def listened(self, timeout: float) -> bool:
        """Whether a process waits on the event, within ``timeout`` seconds."""
        ms = int(timeout * 1000)
        return self._kernel32.WaitForSingleObject(self._listening, ms) == 0

    def request(self) -> None:
        """Ask the processes waiting on the event to stop, as Encore does."""
        if not self._kernel32.SetEvent(self._stop):
            raise OSError("SetEvent failed")

    def close(self) -> None:
        self._kernel32.CloseHandle(self._stop)
        self._kernel32.CloseHandle(self._listening)
