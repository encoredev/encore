"""Exercise native loading in fresh Python processes, using the real extension."""

import os
from pathlib import Path
import shutil
import subprocess
import sys
import sysconfig

import pytest

from encore.internal.runtime import _native, _runtime_relative_path


@pytest.fixture
def isolated_sdk(tmp_path):
    source = Path(__file__).resolve().parents[1] / "encore"
    shutil.copytree(
        source,
        tmp_path / "encore",
        ignore=shutil.ignore_patterns("*.so", "*.pyd", "*.dylib", "__pycache__"),
    )
    return tmp_path


def run_import(
    root,
    explicit=None,
    runtime_dir=None,
    gil=None,
    gateway=False,
    path="",
    runtimes_path=None,
):
    env = dict(os.environ)
    # No Encore installation unless the test gives one.
    env["PATH"] = path
    env.pop("ENCORE_RUNTIMES_PATH", None)
    if runtimes_path is not None:
        env["ENCORE_RUNTIMES_PATH"] = str(runtimes_path)
    if gil is not None:
        env["PYTHON_GIL"] = gil
    env.pop("PYTHONPATH", None)
    env.pop("ENCORE_GATEWAY_LISTEN", None)
    if gateway:
        # Encore tells a gateway program where to serve its gateway.
        env["ENCORE_GATEWAY_LISTEN"] = "tcp:127.0.0.1:0"
    env.pop("ENCORE_PYTHON_RUNTIME_LIB", None)
    env.pop("ENCORE_PYTHON_RUNTIME_DIR", None)
    if runtime_dir is not None:
        env["ENCORE_PYTHON_RUNTIME_DIR"] = str(runtime_dir)
    if explicit is not None:
        env["ENCORE_PYTHON_RUNTIME_LIB"] = str(explicit)
    return subprocess.run(
        [
            sys.executable,
            "-c",
            "import sys; "
            "gil_enabled = getattr(sys, '_is_gil_enabled', lambda: True)(); "
            "from encore.internal.runtime import _native; "
            "assert gil_enabled or not sys._is_gil_enabled(); "
            "print(_native.__file__)",
        ],
        cwd=root,
        env=env,
        capture_output=True,
        text=True,
    )


def test_explicit_runtime_path(isolated_sdk):
    runtime = Path(_native.__file__).resolve()
    result = run_import(isolated_sdk, runtime)
    assert result.returncode == 0, result.stderr
    assert Path(result.stdout.strip()).resolve() == runtime


def test_local_runtime_without_pythonpath(isolated_sdk):
    runtime = Path(_native.__file__).resolve()
    local = isolated_sdk / "encore" / _runtime_relative_path()
    local.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(runtime, local)
    result = run_import(isolated_sdk)
    assert result.returncode == 0, result.stderr
    assert Path(result.stdout.strip()).resolve() == local.resolve()


def test_explicit_path_does_not_fall_back(isolated_sdk):
    runtime = Path(_native.__file__).resolve()
    shutil.copy2(runtime, isolated_sdk / "encore" / runtime.name)
    result = run_import(isolated_sdk, isolated_sdk / runtime.name)
    assert result.returncode != 0
    assert str(isolated_sdk / runtime.name) in result.stderr


def test_missing_runtime_explains_setup(isolated_sdk):
    result = run_import(isolated_sdk)
    assert result.returncode != 0
    assert "ENCORE_PYTHON_RUNTIME_LIB" in result.stderr
    assert "cargo xtask build-py-runtime" in result.stderr


def installation(tmp_path) -> tuple[Path, Path]:
    """An Encore installation with the runtime, and a directory linking its encore."""
    root = tmp_path / "installation"
    library = root / "runtimes" / "python" / _runtime_relative_path()
    library.parent.mkdir(parents=True)
    shutil.copy2(_native.__file__, library)
    (root / "bin").mkdir()
    (root / "bin" / "encore").write_text("#!/bin/sh\n")
    (root / "bin" / "encore").chmod(0o755)
    links = tmp_path / "links"
    links.mkdir()
    (links / "encore").symlink_to(root / "bin" / "encore")
    return library, links


@pytest.mark.skipif(sys.platform == "win32", reason="links encore with a symlink")
def test_runtime_from_the_installation_of_the_encore_on_path(isolated_sdk, tmp_path):
    library, links = installation(tmp_path)
    result = run_import(isolated_sdk, path=str(links))
    assert result.returncode == 0, result.stderr
    assert Path(result.stdout.strip()).resolve() == library.resolve()


@pytest.mark.skipif(sys.platform == "win32", reason="links encore with a symlink")
def test_runtimes_path_overrides_the_installation(isolated_sdk, tmp_path):
    _, links = installation(tmp_path)
    missing = tmp_path / "elsewhere"
    result = run_import(isolated_sdk, path=str(links), runtimes_path=missing)
    assert result.returncode != 0
    assert str(missing / "python" / _runtime_relative_path()) in result.stderr


def test_runtime_directory(isolated_sdk, tmp_path):
    root = tmp_path / "runtimes"
    library = root / _runtime_relative_path()
    library.parent.mkdir(parents=True)
    shutil.copy2(_native.__file__, library)
    result = run_import(isolated_sdk, runtime_dir=root)
    assert result.returncode == 0, result.stderr
    assert Path(result.stdout.strip()).resolve() == library.resolve()


def test_explicit_library_overrides_directory(isolated_sdk):
    runtime = Path(_native.__file__).resolve()
    result = run_import(
        isolated_sdk, explicit=runtime, runtime_dir=isolated_sdk / "missing"
    )
    assert result.returncode == 0, result.stderr
    assert Path(result.stdout.strip()).resolve() == runtime


def test_missing_directory_does_not_fall_back(isolated_sdk):
    local = isolated_sdk / "encore" / _runtime_relative_path()
    local.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(_native.__file__, local)
    result = run_import(isolated_sdk, runtime_dir=isolated_sdk / "missing")
    assert result.returncode != 0
    assert str(isolated_sdk / "missing" / _runtime_relative_path()) in result.stderr


def test_packaged_library_override(isolated_sdk):
    filename = (
        "_encore_runtime_override.pyd"
        if sys.platform == "win32"
        else "_encore_runtime_override.so"
    )
    library = isolated_sdk / filename
    shutil.copy2(_native.__file__, library)
    result = run_import(isolated_sdk)
    assert result.returncode == 0, result.stderr
    assert Path(result.stdout.strip()).resolve() == library.resolve()


def test_other_abi_does_not_fall_back(isolated_sdk):
    root = isolated_sdk / "runtimes"
    other = (
        Path(
            "_encore_runtime.pyd"
            if sys.platform == "win32"
            else "_encore_runtime.abi3.so"
        )
        if sysconfig.get_config_var("Py_GIL_DISABLED")
        else Path("cp314t")
        / ("_encore_runtime.pyd" if sys.platform == "win32" else "_encore_runtime.so")
    )
    library = root / other
    library.parent.mkdir(parents=True)
    shutil.copy2(_native.__file__, library)
    result = run_import(isolated_sdk, runtime_dir=root)
    assert result.returncode != 0
    assert (
        f"Could not find the Encore Python runtime for {_runtime_relative_path()}"
        in result.stderr
    )


@pytest.mark.skipif(
    not sysconfig.get_config_var("Py_GIL_DISABLED"),
    reason="Requires a free-threaded interpreter",
)
def test_free_threaded_build_with_gil_enabled(isolated_sdk):
    library = isolated_sdk / "encore" / _runtime_relative_path()
    library.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(_native.__file__, library)
    result = run_import(isolated_sdk, gil="1")
    assert result.returncode == 0, result.stderr
    assert Path(result.stdout.strip()).resolve() == library.resolve()


GATEWAY_VARIANT = (
    Path(__file__).resolve().parents[1]
    / "encore"
    / _runtime_relative_path(gateway=True)
)


@pytest.mark.skipif(
    not GATEWAY_VARIANT.is_file(),
    reason="no gateway variant of the runtime: run `cargo xtask build-py-runtime`",
)
def test_a_gateway_program_loads_the_gateway_variant(isolated_sdk, tmp_path):
    root = tmp_path / "runtimes"
    plain = root / _runtime_relative_path(gateway=False)
    variant = root / _runtime_relative_path(gateway=True)
    plain.parent.mkdir(parents=True)
    shutil.copy2(_native.__file__, plain)
    shutil.copy2(GATEWAY_VARIANT, variant)

    result = run_import(isolated_sdk, runtime_dir=root, gateway=True)
    assert result.returncode == 0, result.stderr
    assert Path(result.stdout.strip()).resolve() == variant.resolve()

    result = run_import(isolated_sdk, runtime_dir=root)
    assert result.returncode == 0, result.stderr
    assert Path(result.stdout.strip()).resolve() == plain.resolve()


def test_a_gateway_program_without_the_gateway_variant_says_so(isolated_sdk, tmp_path):
    root = tmp_path / "runtimes"
    plain = root / _runtime_relative_path(gateway=False)
    plain.parent.mkdir(parents=True)
    shutil.copy2(_native.__file__, plain)
    result = run_import(isolated_sdk, runtime_dir=root, gateway=True)
    assert result.returncode != 0
    assert str(root / _runtime_relative_path(gateway=True)) in result.stderr
    assert "gateway program" in result.stderr
