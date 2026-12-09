"""pytest-playwright fixture overrides backed by Encore's system-test browser.

By default, pytest-playwright launches a single browser for the test session
and creates ``context`` and ``page`` fixtures from it. In a system test suite,
Encore's pytest plugin registers these fixtures after pytest-playwright's so
each test gets its own Encore-managed browser (``encore.testing.system.browser``):

- ``browser`` returns Playwright's ``Browser`` connected to the test's Encore
  browser. pytest-playwright builds ``context`` and ``page`` from it using the
  suite's ``browser_context_args`` without launching a separate browser.
- ``encore_browser`` returns the test's ``system.Browser`` handle.

Configure behavior per test, class, or module via ``@pytest.mark.encore(...)``
with ``frontend``, ``record``, and ``browser`` options (see
``encore.testing.playwright``).

Active only when pytest-playwright is installed and tests are run from a system
test suite directory; otherwise pytest-playwright's fixtures are untouched.
"""

from __future__ import annotations

import os
from typing import Any, Iterator, Optional

import pytest

from ..internal import testscope
from . import playwright as adapter
from . import system

#: Plugin names under which pytest-playwright registers itself.
PLUGINS = ("playwright",)

#: Marker file identifying a system test suite directory.
_SUITE = "encore.systest.json"

_UNSET: Any = object()


def in_suite(directory: str) -> bool:
    """Return whether ``directory`` is inside a system test suite."""
    at = os.path.abspath(directory)
    while True:
        if os.path.isfile(os.path.join(at, _SUITE)):
            return True
        parent = os.path.dirname(at)
        if parent == at:
            return False
        at = parent


def wanted(config: pytest.Config) -> bool:
    """Return whether to register Encore's pytest-playwright fixture overrides.

    Enabled when pytest-playwright is loaded, tests are invoked from a system
    test suite directory, and ``ENCORE_TEST`` is not ``"0"``.
    """
    if os.environ.get("ENCORE_TEST") == "0":
        return False
    if not any(config.pluginmanager.has_plugin(name) for name in PLUGINS):
        return False
    return in_suite(str(config.invocation_params.dir))


def option(node: pytest.Item, name: str, default: Any = None) -> Any:
    """Return ``name`` from the closest ``encore`` marker on ``node``, or ``default``."""
    for marker in node.iter_markers("encore"):
        if name in marker.kwargs:
            return marker.kwargs[name]
    return default


class Fixtures:
    """Pytest plugin providing Encore-backed Playwright fixtures."""

    @pytest.fixture
    def encore_browser(
        self, request: pytest.FixtureRequest, encore_test: testscope.Scope
    ) -> system.Browser:
        """Return the current test's ``system.Browser``, starting it if needed.

        Provides gateway and frontend URLs via ``url()`` and named step
        grouping via ``step()``.
        """
        record = option(request.node, "record")
        return system.sync_browser(record=record)

    @pytest.fixture
    def browser(
        self, request: pytest.FixtureRequest, encore_test: testscope.Scope
    ) -> Iterator[Any]:
        """Return Playwright's ``Browser`` connected to Encore's per-test browser.

        Overrides pytest-playwright's ``browser`` fixture in system test suites
        so ``context`` and ``page`` use Encore's browser. Tests marked with
        ``@pytest.mark.encore(browser=False)`` receive a normal browser
        launched by pytest-playwright outside the test session.
        """
        ours = option(request.node, "browser", True) is not False
        if not ours or not (testscope.testing() and testscope.system()):
            # pytest-playwright's own, launched for this test alone: the
            # one it keeps for a session is behind this fixture's name.
            launched = request.getfixturevalue("launch_browser")()
            try:
                yield launched
            finally:
                launched.close()
            return

        name: Optional[str] = request.getfixturevalue("browser_name")
        if name not in (None, "chromium"):
            raise pytest.UsageError(
                f"system tests use the Chromium Encore runs, not {name}: "
                "run the suite without --browser, or mark tests that need "
                f"{name} outside the test session with "
                "@pytest.mark.encore(browser=False)"
            )
        info: system.Browser = request.getfixturevalue("encore_browser")
        frontend = option(request.node, "frontend", _UNSET)
        if frontend is not _UNSET and frontend is not None:
            _base_url(request.node, info.url(frontend))
        playwright = request.getfixturevalue("playwright")
        connected = adapter._sync_connect_to(playwright.chromium, info)
        try:
            yield connected
        finally:
            try:
                # Lets go of it: the browser ends with the test.
                connected.close()
            except Exception:
                pass


def _base_url(node: pytest.Item, url: str) -> None:
    """Set ``base_url`` on ``node``'s ``browser_context_args`` marker.

    Preserves any existing kwargs from the closest ``browser_context_args``
    marker (including an explicit ``base_url`` override).
    """
    closest = next(node.iter_markers("browser_context_args"), None)
    kwargs = {"base_url": url, **(closest.kwargs if closest is not None else {})}
    node.add_marker(pytest.mark.browser_context_args(**kwargs), append=False)
