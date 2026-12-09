"""Loading the native extension without starting the runtime.

The log handler uses _encore_runtime for encoding before runtime startup.

A gateway program — a service hosting a gateway, where Encore sets
``ENCORE_GATEWAY_LISTEN`` — loads the gateway variant of the runtime
(``_encore_runtime_gateway``), which includes the Gateway Core and the
functions used by ``encore.gateway``. All other processes load the standard
runtime.
"""

from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import sys
import sysconfig
from typing import TYPE_CHECKING


#: Set by Encore for a gateway program, indicating where it serves its gateway.
GATEWAY_LISTEN_ENV = "ENCORE_GATEWAY_LISTEN"


def _gateway_program() -> bool:
    """Whether this process is a gateway program.

    A gateway program loads the gateway variant of the runtime.
    """
    return bool(os.environ.get(GATEWAY_LISTEN_ENV))


def _runtime_relative_path(gateway: bool | None = None) -> Path:
    """Select the runtime library path matching the interpreter ABI.

    Uses the gateway variant when ``gateway`` is true (defaulting to whether
    the environment identifies this process as a gateway program).

    A free-threaded build uses its own ABI even when the GIL is enabled.
    """
    if gateway is None:
        gateway = _gateway_program()
    name = "_encore_runtime_gateway" if gateway else "_encore_runtime"
    if sysconfig.get_config_var("Py_GIL_DISABLED"):
        variant = f"cp{sys.version_info.major}{sys.version_info.minor}t"
        filename = f"{name}.pyd" if sys.platform == "win32" else f"{name}.so"
        return Path(variant) / filename
    return Path(f"{name}.pyd" if sys.platform == "win32" else f"{name}.abi3.so")


def _installed_runtimes() -> Path | None:
    """Return the Encore installation's ``runtimes`` directory, if found.

    Checks ``ENCORE_RUNTIMES_PATH`` first, then looks for ``runtimes`` next to
    the resolved ``encore`` executable on ``PATH`` (resolving symlinks such as
    Homebrew links).
    """
    explicit = os.environ.get("ENCORE_RUNTIMES_PATH")
    if explicit:
        return Path(explicit)
    encore = shutil.which("encore")
    if encore is None:
        return None
    runtimes = Path(encore).resolve().parent.parent / "runtimes"
    return runtimes if runtimes.is_dir() else None


def _component_runtimes(gateway: bool) -> Path | None:
    """Return the runtime component directory reported by the ``encore`` CLI.

    Runs ``encore component path --install`` for ``runtime/python`` (or
    ``runtime/python-gateway`` for a gateway program), using ``ENCORE_BIN`` or
    ``encore`` on ``PATH``.
    """
    encore = os.environ.get("ENCORE_BIN") or shutil.which("encore")
    if not encore:
        return None
    component = "runtime/python-gateway" if gateway else "runtime/python"
    try:
        out = subprocess.run(
            [encore, "component", "path", component, "--install"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            text=True,
            check=True,
        ).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    lines = out.strip().splitlines()
    return Path(lines[-1]) if lines else None


def _load_native():
    explicit = os.environ.get("ENCORE_PYTHON_RUNTIME_LIB")
    root = os.environ.get("ENCORE_PYTHON_RUNTIME_DIR")
    relative = _runtime_relative_path()
    if explicit:
        path = Path(explicit)
    elif root:
        path = Path(root) / relative
    else:
        # Deployment builds preserve an explicit library override separately.
        override = (
            "_encore_runtime_override.pyd"
            if sys.platform == "win32"
            else "_encore_runtime_override.so"
        )
        path = next(
            (
                candidate
                for directory in Path(__file__).resolve().parents
                for base in (directory, directory / "dist")
                for candidate in (base / override, base / relative)
                if candidate.is_file()
            ),
            None,
        )
        # The Encore installation's, for a process Encore did not start: a
        # test runner's, a script's. Kept when it is missing, so that the
        # error names where it was looked for.
        if path is None and (runtimes := _installed_runtimes()) is not None:
            path = runtimes / "python" / relative
        # Else its runtime component.
        if (path is None or not path.is_file()) and (
            component := _component_runtimes(_gateway_program())
        ) is not None:
            path = component / relative
    if path is None or not path.is_file():
        gateway = (
            f" This process is running as a gateway program ({GATEWAY_LISTEN_ENV} "
            "is set), which requires the gateway variant of the runtime."
            if _gateway_program()
            else ""
        )
        raise ImportError(
            f"Could not find the Encore Python runtime for {relative}"
            + (f" at {path}" if path is not None else "")
            + "."
            + gateway
            + " Run through the Encore CLI, ensure `encore` is on PATH "
            "(to automatically install the runtime/python component), or set "
            "ENCORE_RUNTIMES_PATH, ENCORE_PYTHON_RUNTIME_DIR (to a directory "
            "containing the matching ABI), or ENCORE_PYTHON_RUNTIME_LIB (to "
            "the native library directly). For SDK development, run "
            "`cargo xtask build-py-runtime` with the matching --python-runtime."
        )
    spec = importlib.util.spec_from_file_location("_encore_runtime", path)
    if spec is None or spec.loader is None:
        raise ImportError(f"Cannot load the Encore Python runtime from {path}")
    native = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(native)
    sys.modules[spec.name] = native
    return native


if TYPE_CHECKING:
    # Stub-only module; the implementation is loaded dynamically below.
    from . import _native  # pyright: ignore[reportMissingModuleSource]
else:
    _native = _load_native()
