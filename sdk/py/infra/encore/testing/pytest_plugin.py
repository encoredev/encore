"""Encore's pytest plugin: each test has infrastructure of its own.

pytest loads it wherever the SDK is installed (the ``pytest11`` entry
point), and ``encore test`` with ``-p``. It says the process is a test
runner's, which puts the runtime in test mode when it is built; begins each
test before any other function-scoped fixture, and ends it at teardown,
releasing its infrastructure; and loads the fixture the ``encore`` marker
names: ``@pytest.mark.encore(fixture=SEEDED)``.

In a system test suite it also tells the test session how each test ended,
and adds what a failed test caused in the app to its report, as a section
under the failure: see ``encore.testing.system``. Where pytest-playwright is
installed, its ``page`` and ``context`` are there of the browser Encore runs
for the test: see ``encore.testing.playwright``.

It builds no runtime itself: a test that uses no Encore resource costs
nothing.
"""

from __future__ import annotations

import threading
from typing import Any, Generator, Iterator, Optional

import pytest

from ..internal import testscope
from . import Fixture, system

# Before the runtime is built: an app's conftest.py may build it as it is
# imported, which is before pytest_configure.
testscope.mark_runner()

#: The fixture that begins each test.
_FIXTURE = "encore_test"

#: The test the fixture began for an item, for the item's reports.
_SCOPE = pytest.StashKey[testscope.Scope]()

#: The section of a failed system test's report that says what it caused.
_CAUSED = "What this test caused in the app:"


def pytest_configure(config: pytest.Config) -> None:
    """Register the ``encore`` marker, and a suite's browser fixtures."""
    config.addinivalue_line(
        "markers",
        "encore(fixture=None, frontend=None, record=None, browser=True): "
        "fixture is the testing.Fixture the test starts from, None for none: "
        "the closest marker wins. For a system test with pytest-playwright: "
        "frontend names the frontend whose address is the base_url, record "
        "says when the browser's recording is kept ('failed', 'all', 'off'), "
        "and browser=False leaves the test pytest-playwright's own browser: "
        "for each, the closest marker that says it.",
    )
    # After every plugin is loaded, so that these stand in for
    # pytest-playwright's by being registered after it. Nothing of
    # Playwright's is imported for it.
    from . import _playwright_fixtures

    if _playwright_fixtures.wanted(config):
        config.pluginmanager.register(
            _playwright_fixtures.Fixtures(), "encore-playwright"
        )


def pytest_collection_modifyitems(items: list[pytest.Item]) -> None:
    """Begin each test before its other function-scoped fixtures.

    After the fixtures of wider scopes, which run outside any test.
    """
    for item in items:
        names: Optional[list[str]] = getattr(item, "fixturenames", None)
        info = getattr(item, "_fixtureinfo", None)
        if names is None or info is None or _FIXTURE not in names:
            continue
        names.remove(_FIXTURE)
        at = next(
            (
                i
                for i, name in enumerate(names)
                if (defs := info.name2fixturedefs.get(name))
                and defs[-1].scope == "function"
            ),
            len(names),
        )
        names.insert(at, _FIXTURE)


@pytest.hookimpl(hookwrapper=True, tryfirst=True)
def pytest_runtest_makereport(item: pytest.Item) -> Generator[None, Any, None]:
    """Say how a system test ended, and under one that failed, what it caused.

    As pytest reports it, once its other plugins have had their say: a test
    that failed as expected was skipped. What a failed test caused in the
    app is a section of the report of its failure, which pytest prints
    under it.
    """
    outcome = yield
    report: pytest.TestReport = outcome.get_result()
    scope = item.stash.get(_SCOPE, None)
    # The test's own run says how it ended, unless it never got that far.
    # By its teardown's report it has ended.
    if scope is None or report.when == "teardown":
        return
    if report.when == "setup" and report.passed:
        return
    caused = system._ended(scope, report.outcome)
    if caused:
        tree = "\n".join(f"  {line}" for line in caused.splitlines())
        report.sections.append((_CAUSED, tree))


@pytest.fixture(autouse=True)
def encore_test(request: pytest.FixtureRequest) -> Iterator[testscope.Scope]:
    """Begin the test, and end it once it is done, releasing its infrastructure.

    Its infrastructure is provisioned as the test first uses each resource.
    """
    scope = testscope.begin(request.node.nodeid)
    request.node.stash[_SCOPE] = scope
    try:
        marker = request.node.get_closest_marker("encore")
        fixture = marker.kwargs.get("fixture") if marker is not None else None
        if fixture is not None and not isinstance(fixture, Fixture):
            raise TypeError(
                f"pytest.mark.encore(fixture=...) takes a testing.Fixture or None, "
                f"not {fixture!r}"
            )
        # Only in test mode: anywhere else there is nothing to load it into.
        if fixture is not None and testscope.testing():
            _off_thread(lambda: fixture._load(scope))
        yield scope
    finally:
        testscope.end(scope)


def _off_thread(work: Any) -> None:
    """Run ``work`` on a thread of its own, which has no event loop.

    Building a fixture runs its setup on an event loop, and waits for the
    daemon.
    """
    failed: list[BaseException] = []

    def run() -> None:
        try:
            work()
        except BaseException as err:
            failed.append(err)

    thread = threading.Thread(target=run, name="encore-fixture")
    thread.start()
    thread.join()
    if failed:
        raise failed[0]
