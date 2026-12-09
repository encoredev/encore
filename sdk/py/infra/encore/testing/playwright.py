"""Drive a system test's browser with Playwright.

``connect()`` attaches Playwright to the Chromium instance Encore runs for the
current test (see ``encore.testing.system.browser``). Pages reach the app at
its ``encore run`` URLs inside the test session, requests carry the test's
context, and browser activity is recorded::

    from playwright.async_api import async_playwright, expect
    from encore.testing import playwright as browsers, system

    async def test_pays_from_the_browser():
        async with async_playwright() as p:
            browser = await browsers.connect(p.chromium)
            page = await browser.new_page()
            await page.goto((await system.browser()).url("web"))
            await page.get_by_role("button", name="Pay").click()
            await expect(page.get_by_text("Thanks!")).to_be_visible()
            await system.settled()

Use ``sync_connect()`` with Playwright's synchronous API.

Each Playwright call is automatically reported with its source statement and
location, so recordings and test telemetry show which line triggered each
browser action and request::

    page.get_by_role("button", name="Pay").click()   test_checkout.py:14
      click button "Pay"
        POST http://localhost:4000/orders 500
          POST orders /orders 500

Because Playwright drives Encore's Chromium over the Chrome DevTools Protocol
(``connect_over_cdp``), you do not need to run ``playwright install``.

With pytest-playwright
    In a system test suite, the ``page`` and ``context`` fixtures automatically
    use Encore's per-test browser without launching a separate browser::

        import pytest
        from playwright.sync_api import Page, expect

        pytestmark = pytest.mark.encore(frontend="web")  # page.goto("/") opens it

        def test_pays_from_the_browser(page: Page):
            page.goto("/")
            page.get_by_role("button", name="Pay").click()
            expect(page.get_by_text("Thanks!")).to_be_visible()

    Configure behavior with the ``encore`` marker: ``frontend`` sets
    ``base_url`` to that frontend's address, ``record`` controls when
    recordings are saved, and ``browser=False`` falls back to
    pytest-playwright's own browser outside the test session. The
    ``encore_browser`` fixture provides the test's ``system.Browser`` (for
    looking up other frontend or gateway URLs).

This module does not import Playwright; it operates on the instance you pass.
"""

from __future__ import annotations

import asyncio
import inspect
import sys
from typing import (
    Any,
    Awaitable,
    Literal,
    Optional,
    Protocol,
    Sequence,
    TypeVar,
)

from . import _steps, system

__all__ = ["connect", "sync_connect"]

_B = TypeVar("_B", covariant=True)


class _AsyncChromium(Protocol[_B]):
    """Minimal subset of Playwright's async ``chromium`` browser type."""

    def connect_over_cdp(self, endpoint_url: str) -> Awaitable[_B]: ...


class _SyncChromium(Protocol[_B]):
    """Minimal subset of Playwright's sync ``chromium`` browser type."""

    def connect_over_cdp(self, endpoint_url: str) -> _B: ...


async def connect(
    chromium: _AsyncChromium[_B],
    *,
    record: Optional[Literal["failed", "all", "off"]] = None,
    args: Optional[Sequence[str]] = None,
    window: Optional[tuple[int, int]] = None,
    **options: Any,
) -> _B:
    """Connect Playwright's async ``chromium`` to the current test's browser.

    Starts the browser if it is not running yet and returns Playwright's
    ``Browser``. Encore stops the browser when the test ends; closing the
    Playwright handle only disconnects from it.

    Args:
        chromium: Playwright's async ``chromium`` browser type (from
            ``async_playwright()``).
        record: When to keep the browser recording; see ``system.browser``.
        args: Extra command-line arguments for Chromium.
        window: Browser window size as ``(width, height)`` in CSS pixels.
        **options: Additional keyword arguments passed to
            ``connect_over_cdp`` (such as ``slow_mo`` or ``timeout``).

    Raises:
        RuntimeError: If the process is not running system tests, no test is
            active, or the browser could not be started.
    """
    info = await system.browser(record=record, args=args, window=window)
    connect_over_cdp: Any = chromium.connect_over_cdp
    browser = await connect_over_cdp(info.ws_endpoint, **options)
    _report_steps(browser, info)
    return browser


def sync_connect(
    chromium: _SyncChromium[_B],
    *,
    record: Optional[Literal["failed", "all", "off"]] = None,
    args: Optional[Sequence[str]] = None,
    window: Optional[tuple[int, int]] = None,
    **options: Any,
) -> _B:
    """Connect Playwright's sync ``chromium`` to the current test's browser.

    Blocking equivalent of :func:`connect` for Playwright's synchronous API::

        from playwright.sync_api import sync_playwright

        def test_pays_from_the_browser():
            with sync_playwright() as p:
                browser = browsers.sync_connect(p.chromium)
                page = browser.new_page()
                ...

    Args:
        chromium: Playwright's sync ``chromium`` browser type (from
            ``sync_playwright()``).
        record: When to keep the browser recording; see ``system.browser``.
        args: Extra command-line arguments for Chromium.
        window: Browser window size as ``(width, height)`` in CSS pixels.
        **options: Additional keyword arguments passed to
            ``connect_over_cdp``.

    Raises:
        RuntimeError: If the process is not running system tests, no test is
            active, or the browser could not be started.
    """
    info = system.sync_browser(record=record, args=args, window=window)
    return _sync_connect_to(chromium, info, **options)


def _sync_connect_to(
    chromium: _SyncChromium[_B], info: system.Browser, **options: Any
) -> _B:
    """Connect ``chromium`` to ``info`` and attach step reporting."""
    connect_over_cdp: Any = chromium.connect_over_cdp
    browser = connect_over_cdp(info.ws_endpoint, **options)
    _report_steps(browser, info)
    return browser


# What follows reads Playwright's own account of each call a test makes on
# it, which it keeps for its tracing: the call's name, and the stack it was
# made from. That is no public API of Playwright's, and differs between its
# versions, so every use of it is guarded: a Playwright it does not fit is
# one whose calls are not reported, and nothing else. The browser's actions
# and requests are recorded all the same, by Encore.

#: Playwright API calls that are lifecycle/plumbing rather than test steps.
_NOT_STEPS = frozenset(
    {
        "BrowserType.connect_over_cdp",
        "Browser.new_context",
        "Browser.new_page",
        "Browser.close",
        "Browser.new_browser_cdp_session",
        "BrowserContext.new_page",
        "BrowserContext.close",
        "BrowserContext.new_cdp_session",
        "Page.close",
        "CDPSession.send",
        "CDPSession.detach",
        "Tracing.start",
        "Tracing.start_chunk",
        "Tracing.stop",
        "Tracing.stop_chunk",
        "Tracing.group",
        "Tracing.group_end",
    }
)

#: Attribute name storing ``_Steps`` on a Playwright connection.
_ATTRIBUTE = "_encore_steps"


class _Steps:
    """Report Playwright API calls on a connection as test steps.

    A single Playwright connection may connect to multiple test browsers over
    its lifetime; calls are reported to the most recently connected browser
    that is still open (tests run sequentially within a process).
    """

    def __init__(self) -> None:
        #: Connected browsers (oldest first) paired with their step reporters.
        self.browsers: list[tuple[Any, _steps.Reporter]] = []
        #: In-flight steps keyed by Playwright's call object ID.
        self.under_way: dict[int, tuple[_steps.Reporter, Optional[str]]] = {}

    def reporter(self) -> Optional[_steps.Reporter]:
        return self.browsers[-1][1] if self.browsers else None

    def add(self, browser: Any, reporter: _steps.Reporter) -> None:
        self.browsers.append((browser, reporter))

    def remove(self, browser: Any) -> None:
        self.browsers = [(b, r) for b, r in self.browsers if b is not browser]

    def begin(self, key: int, api_name: str, file: str, line: int) -> None:
        """Record the start of a Playwright call unless it is excluded."""
        reporter = self.reporter()
        if reporter is None or not file or api_name in _NOT_STEPS:
            return
        name = _steps.statement(file, line) or api_name or "a call"
        self.under_way[key] = (reporter, reporter.begin(name, file, line))

    def end(self, key: int, error: Optional[BaseException]) -> None:
        """Record the end of call ``key``, including ``error`` if it failed."""
        found = self.under_way.pop(key, None)
        if found is None:
            return
        reporter, id = found
        reporter.end(id, _steps.said(error) if error is not None else None)

    # What Playwright calls, where it has a list of listeners to call
    # (`ClientInstrumentation`): just before a call is sent, and once it is
    # answered. Each is told of every call of the connection.

    def on_api_call_begin(self, api_call: Any, channel: Any = None) -> None:
        try:
            file, line = "", 0
            for frame in getattr(api_call, "frames", None) or ():
                if _steps.is_test_code(frame.get("file", "")):
                    file, line = frame["file"], int(frame.get("line") or 0)
                    break
            self.begin(
                id(api_call), getattr(api_call, "api_name", "") or "", file, line
            )
        except Exception:
            # Never a test's failure.
            pass

    def on_api_call_end(self, api_call: Any) -> None:
        try:
            self.end(id(api_call), getattr(api_call, "error", None))
        except Exception:
            pass


def _report_steps(browser: Any, info: system.Browser) -> None:
    """Attach step reporting to ``browser``'s Playwright connection.

    Reports calls to ``info``'s session while ``browser`` remains connected.
    Silently no-ops if Playwright's internal structure is unrecognized.
    """
    try:
        connection = getattr(getattr(browser, "_impl_obj", None), "_connection", None)
        if connection is None:
            return
        steps = getattr(connection, _ATTRIBUTE, None)
        if steps is None:
            steps = _Steps()
            if not _listen(connection, steps):
                return
            setattr(connection, _ATTRIBUTE, steps)
        steps.add(browser, info._reporter())
        browser.on("disconnected", lambda *_: steps.remove(browser))
    except Exception:
        # A Playwright that is not as expected: its calls go unreported.
        return


def _listen(connection: Any, steps: _Steps) -> bool:
    """Register ``steps`` to observe API calls on ``connection``.

    Returns ``False`` if ``connection`` does not match any supported Playwright
    version.
    """
    # A Playwright with listeners to its calls.
    instrumentation = getattr(connection, "_instrumentation", None)
    add_listener = getattr(instrumentation, "add_listener", None)
    if callable(add_listener):
        add_listener(steps)
        return True
    # One before it, where every call goes through one coroutine of the
    # connection's, which works out the call's name and stack itself.
    original = getattr(connection, "wrap_api_call", None)
    zone = getattr(connection, "_api_zone", None)
    if not inspect.iscoroutinefunction(original) or not hasattr(zone, "get"):
        return False

    async def wrap_api_call(
        cb: Any, is_internal: bool = False, *rest: Any, **more: Any
    ) -> Any:
        # A call made inside another is part of that one.
        if is_internal or zone.get():
            return await original(cb, is_internal, *rest, **more)
        key = 0
        try:
            api_name, file, line = _called_from(sys._getframe(1))
            key = id(cb)
            steps.begin(key, api_name, file, line)
        except Exception:
            pass
        try:
            result = await original(cb, is_internal, *rest, **more)
        except BaseException as error:
            steps.end(key, error)
            raise
        steps.end(key, None)
        return result

    connection.wrap_api_call = wrap_api_call
    return True


def _called_from(frame: Any) -> tuple[str, str, int]:
    """Identify the Playwright API call and the test location that triggered it.

    Walks ``frame`` (or Playwright's stored task stack under the sync API) to
    find the outermost Playwright method name (such as ``Page.goto``) and the
    calling test file and line number.
    """
    task = None
    try:
        task = asyncio.current_task()
    except RuntimeError:
        pass
    kept = getattr(task, "__pw_stack__", None)
    frames: list[Any] = []
    if kept:
        frames = [info.frame for info in kept]
    else:
        while frame is not None:
            frames.append(frame)
            frame = frame.f_back
    api_name = ""
    for at in frames:
        file = at.f_code.co_filename
        if _steps.is_test_code(file):
            return api_name, file, at.f_lineno
        owner = at.f_locals.get("self")
        name = at.f_code.co_name
        api_name = f"{type(owner).__name__}.{name}" if owner is not None else name
    return api_name, "", 0
