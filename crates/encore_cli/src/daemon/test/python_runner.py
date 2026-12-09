"""Run pytest for the default Python test strategy.

An empty suite passes. When ENCORE_TEST_COVERAGE is 1, the tests run under
coverage.py, if the service's environment has it, and their line coverage is
written in lcov's format to coverage.lcov in ENCORE_TEST_REPORT_DIR, the
service's report directory. A service opts in to coverage by having
coverage.py: without it, or when no coverage could be written, the reason goes
to coverage-unavailable.txt beside that file, which `encore test` puts in its
manifest. Coverage never decides the exit code: whatever goes wrong
with it, the tests' result is pytest's.
"""

import importlib.util
import os
import sys
from pathlib import Path

# The service's tests, which its coverage leaves out unless it configures
# coverage itself, as Go and vitest leave theirs out.
TEST_FILES = ["*/test_*.py", "*/*_test.py", "*/conftest.py", "*/tests/*"]
# An environment kept inside the service is not its source.
ENVIRONMENTS = ["*/.venv/*", "*/site-packages/*"]
PYTEST_CONFIG = {"conftest.py", "pytest.ini", ".pytest.ini", "pytest.toml", ".pytest.toml"}
PROJECT_CONFIG = {"pyproject.toml", "setup.cfg", "tox.ini"}

# Left in the environment: they are the tests' to read too.
report_dir = os.environ.get("ENCORE_TEST_REPORT_DIR", "")
lcov = (
    os.path.join(report_dir, "coverage.lcov")
    if report_dir and os.environ.get("ENCORE_TEST_COVERAGE") == "1"
    else ""
)


def has_pytest_config(directory, files):
    if PYTEST_CONFIG.intersection(files):
        return True
    for name in PROJECT_CONFIG.intersection(files):
        config = (directory / name).read_bytes()
        if any(section in config for section in (b"[tool.pytest", b"[tool:pytest]", b"[pytest]")):
            return True
    return False


def needs_pytest():
    """Without pytest, only skip implicit discovery in an unconfigured service."""
    args = sys.argv[1:]
    # The default command can request reports even for a service with no tests.
    if args and not (
        report_dir
        and len(args) == 3
        and args[0] == "--junitxml=" + os.path.join(report_dir, "junit.xml")
        and args[1] == "-o"
        and args[2].startswith("junit_suite_name=")
    ):
        return True
    if os.environ.get("PYTEST_ADDOPTS") or os.environ.get("PYTEST_PLUGINS"):
        return True

    def raise_error(error):
        raise error

    # A monorepo can configure custom test names above the service directory.
    config_names = PYTEST_CONFIG | PROJECT_CONFIG
    for parent in Path.cwd().parents:
        if has_pytest_config(parent, [name for name in config_names if (parent / name).is_file()]):
            return True
    for root, dirs, files in os.walk(".", onerror=raise_error):
        if "pyvenv.cfg" in files:
            dirs.clear()
            continue
        dirs[:] = [d for d in dirs if not d.startswith(".") and d != "node_modules"]
        if has_pytest_config(Path(root), files):
            return True
        for name in files:
            if name.endswith("_test.py") or (name.startswith("test_") and name.endswith(".py")):
                return True
    return False


try:
    import pytest
except ModuleNotFoundError as e:
    if e.name != "pytest":
        raise
    if needs_pytest():
        sys.exit(
            "encore: pytest is required to run this service's tests; "
            "add pytest to its dev dependencies"
        )
    print("encore: no Python tests found (pytest is not installed)")
    sys.exit(0)


def coverage_unavailable(reason):
    """Says why there is no coverage, for `encore test`'s manifest."""
    try:
        with open(os.path.join(os.path.dirname(lcov), "coverage-unavailable.txt"), "w") as f:
            f.write(reason + "\n")
    except OSError as e:
        print(f"encore: no coverage: {reason} (recording why failed: {e})", file=sys.stderr)


def start_coverage():
    """A started coverage.py, or None, having said why not."""
    try:
        import coverage
    except ImportError:
        coverage_unavailable(
            "coverage.py is not installed in this service's environment; "
            "add `coverage` to its dev dependencies"
        )
        return None
    # Anything coverage.py raises, such as for a configuration it cannot read,
    # costs the coverage and not the tests.
    try:
        cov = coverage.Coverage(data_file=None)
        if not cov.get_option("run:source"):
            # Every file of the service, so one no test imports counts as
            # not covered rather than not there.
            cov.set_option("run:source", [os.getcwd()])
            if not cov.get_option("run:omit"):
                cov.set_option("run:omit", TEST_FILES)
        cov.set_option("run:omit", (cov.get_option("run:omit") or []) + ENVIRONMENTS)
        # A service without tests is not worth a warning.
        cov.set_option("run:disable_warnings", ["no-data-collected"])
        cov.start()
    except Exception as e:
        coverage_unavailable(f"coverage.py could not start: {e}")
        return None
    return cov


cov = start_coverage() if lcov else None


def encore_plugin():
    """Load Encore's plugin, which gives each test infrastructure of its own,
    when the service's environment has the SDK. pytest loads it through the
    SDK's entry point too, and named so it loads once. Found without importing
    the SDK, which the plugin has to do itself, and left out without it: pytest
    stops at a plugin it cannot import."""
    spec = importlib.util.find_spec("encore")
    for location in (spec and spec.submodule_search_locations) or []:
        if os.path.isfile(os.path.join(location, "testing", "pytest_plugin.py")):
            return ["-p", "encore.testing.pytest_plugin"]
    return []


code = pytest.main([*encore_plugin(), *sys.argv[1:]])

if cov is not None:
    try:
        cov.stop()
        cov.lcov_report(outfile=lcov)
    except Exception as e:
        # What coverage.py wrote before it failed is not a report.
        try:
            os.remove(lcov)
        except OSError:
            pass
        # NoDataError: nothing ran that is measured, which is no coverage to
        # report rather than a fault.
        if type(e).__name__ != "NoDataError":
            coverage_unavailable(f"coverage.py wrote no coverage: {e}")

sys.exit(0 if code == pytest.ExitCode.NO_TESTS_COLLECTED else code)
