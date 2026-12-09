"""A system test's browser: what it is asked for, and how its steps are told."""

from __future__ import annotations

import asyncio
import http.server
import json
import os
import textwrap
import threading
from typing import Any, Iterator, Optional

import pytest

from encore.internal import testscope
from encore.testing import _playwright_fixtures, _steps, system
from encore.testing import playwright as browsers
from test_testing import in_system_test, in_test, native  # noqa: F401

pytest_plugins = ("pytester",)

#: What the runtime answers a test that asks for its browser.
ANSWER = {
    "ws_endpoint": "ws://127.0.0.1:53211/devtools/browser/token",
    "urls": {
        "proxy": "http://127.0.0.1:4000",
        "api": "http://127.0.0.1:4001",
        "web": "http://localhost:5173",
    },
    "recording": "/app/.encore/test-artifacts/suite/a-test/recording.html",
    "steps_url": "",
}


@pytest.fixture
def asked(in_system_test) -> list[str]:  # noqa: F811
    """The options each ask for the test's browser was made with."""
    options: list[str] = []

    def browser(said: str = "") -> str:
        options.append(said)
        return json.dumps(ANSWER)

    # The runtime's half of the scope, which the fake has no browser of.
    native(in_system_test).browser = browser  # ty: ignore[unresolved-attribute]
    return options


class Session(http.server.BaseHTTPRequestHandler):
    """The session's end of the steps: it keeps what it is told."""

    told: list[tuple[str, dict[str, Any]]]

    def do_POST(self) -> None:
        length = int(self.headers.get("content-length") or 0)
        params = json.loads(self.rfile.read(length) or b"null")
        command = self.path.rsplit("/", 1)[-1]
        self.told.append((command, params))
        answer = {"id": f"step-{len(self.told)}"} if command == "stepBegin" else {}
        body = json.dumps(answer).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: Any) -> None:
        pass


@pytest.fixture
def session() -> Iterator[tuple[str, list[tuple[str, dict[str, Any]]]]]:
    """A session taking steps: where to tell it, and what it was told."""
    told: list[tuple[str, dict[str, Any]]] = []
    handler = type("Handler", (Session,), {"told": told})
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}/encore/token", told
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def a_browser(steps_url: str) -> system.Browser:
    return system.Browser._from_json(json.dumps({**ANSWER, "steps_url": steps_url}))


# --- asking for it ---------------------------------------------------------


async def test_a_test_s_browser_is_what_the_session_answers(asked):
    browser = await system.browser()
    assert asked == [""]
    assert browser.ws_endpoint == ANSWER["ws_endpoint"]
    assert browser.recording == ANSWER["recording"]
    assert browser.url("web") == "http://localhost:5173"
    assert browser.url("api") == "http://127.0.0.1:4001"
    with pytest.raises(ValueError, match="it has: api, web"):
        browser.url("admin")


def test_a_plain_test_asks_without_a_loop(asked):
    browser = system.sync_browser(record="all", args=["--lang=sv"], window=(800, 600))
    assert browser.url("web") == "http://localhost:5173"
    assert json.loads(asked[0]) == {
        "record": "all",
        "args": ["--lang=sv"],
        "width": 800,
        "height": 600,
    }


def test_a_browser_that_records_nothing_has_no_recording():
    browser = system.Browser._from_json(json.dumps({**ANSWER, "recording": ""}))
    assert browser.recording is None


def test_an_option_that_cannot_be_is_refused(asked):
    with pytest.raises(ValueError, match="'failed' tests, 'all', or is 'off'"):
        system.sync_browser(record="sometimes")  # ty: ignore[invalid-argument-type]
    with pytest.raises(ValueError, match="window has a size"):
        system.sync_browser(window=(0, 600))
    assert asked == []


async def test_a_browser_needs_a_system_test(in_test):  # noqa: F811
    with pytest.raises(RuntimeError, match="not a system test"):
        await system.browser()
    with pytest.raises(RuntimeError, match="not a system test"):
        system.sync_browser()


def test_a_test_with_no_loop_of_its_own_waits_and_reads(in_system_test):  # noqa: F811
    core = native(in_system_test)
    system.sync_settled(5)
    assert core.waits == [5]
    core.recorded = json.dumps({"test_id": "abc", "rendered": "test a"})
    recorded = system.sync_telemetry(False, timeout=2)
    assert core.reads == [(False, 2)]
    assert (recorded.test_id, str(recorded)) == ("abc", "test a")


# --- steps -----------------------------------------------------------------


def test_a_step_is_told_before_its_statement_runs(session):
    url, told = session
    browser = a_browser(url)
    with browser.step("pay"):
        # The session has it by now.
        assert [command for command, _ in told] == ["stepBegin"]
    assert told[0][1]["name"] == "pay"
    assert told[0][1]["file"] == __file__
    assert told[0][1]["line"] > 0
    assert told[1] == ("stepEnd", {"id": "step-1"})


async def test_a_step_of_a_coroutine_s(session):
    url, told = session
    async with a_browser(url).step("pay"):
        await asyncio.sleep(0)
    assert [command for command, _ in told] == ["stepBegin", "stepEnd"]
    assert told[0][1]["file"] == __file__


def test_a_step_that_fails_says_why_and_the_failure_goes_on(session):
    url, told = session
    with pytest.raises(LookupError):
        with a_browser(url).step("pay"):
            raise LookupError("no such button\nCall log:\n  - waiting")
    assert told[1] == ("stepEnd", {"id": "step-1", "error": "no such button"})


def test_a_session_that_does_not_answer_fails_no_test():
    # Nothing listens there.
    reporter = _steps.Reporter("http://127.0.0.1:9/encore/token")
    assert reporter.begin("pay") is None
    reporter.end(None)
    # And is not asked again.
    assert reporter._gone
    ran = []
    with a_browser("").step("pay"):
        ran.append(True)
    assert ran == [True]


def test_a_statement_is_named_as_it_is_written(tmp_path):
    source = tmp_path / "test_shop.py"
    source.write_text(
        textwrap.dedent(
            """\
            async def test_pays(page):
                await page.goto("/")
                await page.get_by_role(
                    "button",
                    name="Pay",
                ).click()
                with page.expect_response("**/orders") as response:
                    page.click("#pay")
                order = response.value
            """
        )
    )
    at = lambda line: _steps.statement(str(source), line)  # noqa: E731
    assert at(2) == 'page.goto("/")'
    # A statement over several lines, from any of them.
    assert at(3) == at(6) == 'page.get_by_role("button", name="Pay").click()'
    # One that holds others is the part before them.
    assert at(7) == 'with page.expect_response("**/orders") as response:'
    assert at(8) == 'page.click("#pay")'
    assert at(9) == "order = response.value"
    assert _steps.statement(str(tmp_path / "gone.py"), 1) is None


def test_a_long_statement_is_cut(tmp_path):
    source = tmp_path / "test_long.py"
    source.write_text(f"page.fill('#note', '{'x' * 300}')\n")
    named = _steps.statement(str(source), 1)
    assert named is not None and len(named) == 120 and named.endswith("…")


def site_packages(*parts: str) -> str:
    """A path in an installed package, spelled as this system spells paths."""
    return os.path.join(os.sep, "site-packages", *parts)


def test_only_a_test_s_own_code_is_where_a_step_is():
    assert _steps.is_test_code(__file__)
    assert not _steps.is_test_code(_steps.__file__)
    assert not _steps.is_test_code(
        site_packages("playwright", "sync_api", "_generated.py")
    )
    assert not _steps.is_test_code(site_packages("pytest_playwright", "plugin.py"))
    assert not _steps.is_test_code("<string>")


# --- Playwright ------------------------------------------------------------


class Connection:
    """A Playwright's connection, of the kind that has listeners to its calls."""

    def __init__(self) -> None:
        self.listeners: list[Any] = []
        self._instrumentation = self

    def add_listener(self, listener: Any) -> None:
        self.listeners.append(listener)


class Browser:
    """Playwright's ``Browser``, as far as the adapter goes."""

    def __init__(self, connection: Any, endpoint: str, options: dict[str, Any]) -> None:
        self.endpoint = endpoint
        self.options = options
        self._impl_obj = type("Impl", (), {"_connection": connection})()
        self.handlers: dict[str, Any] = {}

    def on(self, event: str, handler: Any) -> None:
        self.handlers[event] = handler


class Chromium:
    def __init__(self, connection: Any) -> None:
        self.connection = connection

    def connect_over_cdp(self, endpoint_url: str, **options: Any) -> Browser:
        return Browser(self.connection, endpoint_url, options)


class AsyncChromium(Chromium):
    async def connect_over_cdp(  # ty: ignore[invalid-method-override]
        self, endpoint_url: str, **options: Any
    ) -> Browser:
        return Browser(self.connection, endpoint_url, options)


class Call:
    """A call, as Playwright describes one to its listeners."""

    def __init__(self, api_name: str, file: str, line: int = 1) -> None:
        self.api_name = api_name
        self.frames = [
            {
                "file": site_packages("pytest_playwright", "pytest_playwright.py"),
                "line": 9,
            },
            {"file": file, "line": line},
        ]
        self.error: Optional[Exception] = None


def test_playwright_is_connected_to_the_test_s_browser(asked):
    browser = browsers.sync_connect(Chromium(Connection()), record="all", slow_mo=50)
    assert browser.endpoint == ANSWER["ws_endpoint"]
    assert browser.options == {"slow_mo": 50}
    assert json.loads(asked[0]) == {"record": "all"}


async def test_playwright_s_async_api_is_connected_too(asked):
    browser = await browsers.connect(AsyncChromium(Connection()), window=(800, 600))
    assert browser.endpoint == ANSWER["ws_endpoint"]
    assert json.loads(asked[0]) == {"width": 800, "height": 600}


def test_each_call_a_test_makes_on_playwright_is_a_step(session, tmp_path):
    url, told = session
    source = tmp_path / "test_shop.py"
    source.write_text('page.goto("/")\npage.click("#pay")\n')
    connection = Connection()
    browser = Browser(connection, "ws://x", {})
    browsers._report_steps(browser, a_browser(url))
    (steps,) = connection.listeners

    goto = Call("Page.goto", str(source), 1)
    steps.on_api_call_begin(goto, {"type": "Frame", "method": "goto"})
    assert told == [
        ("stepBegin", {"name": 'page.goto("/")', "file": str(source), "line": 1})
    ]
    steps.on_api_call_end(goto)
    assert told[1] == ("stepEnd", {"id": "step-1"})

    click = Call("Page.click", str(source), 2)
    click.error = TimeoutError("Timeout 300ms exceeded.\nCall log:")
    steps.on_api_call_begin(click, {})
    steps.on_api_call_end(click)
    assert told[2][1]["name"] == 'page.click("#pay")'
    assert told[3] == ("stepEnd", {"id": "step-3", "error": "Timeout 300ms exceeded."})

    # What is no statement about a page, and what no test's code called.
    del told[:]
    steps.on_api_call_begin(Call("Browser.new_context", str(source)), {})
    steps.on_api_call_begin(Call("Page.goto", site_packages("playwright", "x.py")), {})
    assert told == []


def test_a_call_is_told_to_the_browser_connected_last(session):
    url, told = session
    connection = Connection()
    first = Browser(connection, "ws://first", {})
    browsers._report_steps(first, a_browser("http://127.0.0.1:9/encore/first"))
    second = Browser(connection, "ws://second", {})
    browsers._report_steps(second, a_browser(url))
    # One listener, however many browsers its Playwright is connected to.
    (steps,) = connection.listeners

    steps.on_api_call_begin(Call("Page.goto", __file__), {})
    assert len(told) == 1
    # Once it is disconnected nothing is told there.
    second.handlers["disconnected"]()
    first.handlers["disconnected"]()
    steps.on_api_call_begin(Call("Page.goto", __file__), {})
    assert len(told) == 1


async def test_an_older_playwright_s_calls_are_steps_too(session):
    url, told = session

    class Zone:
        value: Any = None

        def get(self) -> Any:
            return self.value

    class OldConnection:
        """One where every call goes through a coroutine of the connection."""

        def __init__(self) -> None:
            self._api_zone = Zone()

        async def wrap_api_call(self, cb: Any, is_internal: bool = False) -> Any:
            return await cb()

    connection = OldConnection()
    browsers._report_steps(Browser(connection, "ws://old", {}), a_browser(url))

    async def answered() -> str:
        return "ok"

    async def failed() -> None:
        raise LookupError("no such button")

    assert await connection.wrap_api_call(answered) == "ok"
    assert [command for command, _ in told] == ["stepBegin", "stepEnd"]
    assert told[0][1]["file"] == __file__
    assert (
        told[0][1]["name"] == 'assert await connection.wrap_api_call(answered) == "ok"'
    )

    with pytest.raises(LookupError):
        await connection.wrap_api_call(failed)
    assert told[3][1]["error"] == "no such button"

    # A call made inside another, and one of Playwright's own, are no steps.
    del told[:]
    await connection.wrap_api_call(answered, True)
    connection._api_zone.value = {"apiName": "Page.goto"}
    await connection.wrap_api_call(answered)
    assert told == []


def test_a_playwright_that_is_not_as_expected_is_left_alone():
    # No connection, no listeners, nothing to patch: nothing is raised.
    browsers._report_steps(object(), a_browser(""))
    browsers._report_steps(Browser(object(), "ws://x", {}), a_browser(""))


# --- with pytest-playwright ------------------------------------------------

#: pytest-playwright's fixtures, as far as a suite's stand in for them.
FAKE_PLUGIN = """
import pytest

launched = []

class Page:
    def __init__(self, context):
        self.context = context

class Context:
    def __init__(self, browser, options):
        self.browser = browser
        self.options = options
    def new_page(self):
        return Page(self)
    def close(self):
        pass

class Browser:
    def __init__(self, endpoint=None, options=None):
        self.endpoint = endpoint
        self.options = options
        self.closed = False
        self._impl_obj = None
    def new_context(self, **options):
        return Context(self, options)
    def on(self, event, handler):
        pass
    def close(self):
        self.closed = True

class Chromium:
    def connect_over_cdp(self, endpoint_url, **options):
        return Browser(endpoint_url, options)

class Playwright:
    chromium = Chromium()

def pytest_addoption(parser):
    parser.addoption("--browser", default="chromium")

def pytest_configure(config):
    config.addinivalue_line("markers", "browser_context_args(**kwargs): a test's")

@pytest.fixture(scope="session")
def playwright():
    return Playwright()

@pytest.fixture(scope="session")
def browser_name(pytestconfig):
    return pytestconfig.getoption("--browser")

@pytest.fixture(scope="session")
def launch_browser():
    def launch(**kwargs):
        launched.append(kwargs)
        return Browser()
    return launch

@pytest.fixture(scope="session")
def browser(launch_browser):
    browser = launch_browser()
    yield browser
    browser.close()

@pytest.fixture(scope="session")
def browser_context_args():
    return {"locale": "en-GB"}

@pytest.fixture
def new_context(browser, browser_context_args, request):
    args = dict(browser_context_args)
    marker = next(request.node.iter_markers("browser_context_args"), None)
    args.update(marker.kwargs if marker else {})
    return lambda **kwargs: browser.new_context(**args, **kwargs)

@pytest.fixture
def context(new_context):
    return new_context()

@pytest.fixture
def page(context):
    return context.new_page()
"""


@pytest.fixture
def suite(pytester: pytest.Pytester, monkeypatch) -> pytest.Pytester:
    """A suite's directory, where pytest-playwright is installed."""
    (pytester.path / "encore.systest.json").write_text("{}")
    pytester.makepyfile(fake_playwright=FAKE_PLUGIN)
    pytester.syspathinsert()
    monkeypatch.setattr(_playwright_fixtures, "PLUGINS", ("fake_playwright",))
    monkeypatch.delenv("ENCORE_TEST", raising=False)
    # As a system test's process, with a session that answers for a browser.
    monkeypatch.setattr(testscope, "_testing", True)
    monkeypatch.setattr(testscope, "_system", True)
    asked: list[dict[str, Any]] = []

    def sync_browser(**options: Any) -> system.Browser:
        asked.append(options)
        return a_browser("")

    monkeypatch.setattr(system, "sync_browser", sync_browser)
    monkeypatch.setattr(system, "_asked", asked, raising=False)
    return pytester


def run(suite: pytest.Pytester, *args: str) -> pytest.RunResult:
    return suite.runpytest_inprocess(
        "-p", "fake_playwright", "-p", "encore.testing.pytest_plugin", *args
    )


def test_a_suite_s_page_is_of_encore_s_browser(suite):
    suite.makepyfile(
        """
        import pytest
        import fake_playwright
        from encore.testing import system

        pytestmark = pytest.mark.encore(frontend="web")

        def test_the_page(page, encore_browser):
            browser = page.context.browser
            assert browser.endpoint == encore_browser.ws_endpoint
            # The suite's own arguments, and the frontend's address.
            assert page.context.options == {
                "locale": "en-GB",
                "base_url": "http://localhost:5173",
            }

        @pytest.mark.browser_context_args(color_scheme="dark")
        @pytest.mark.encore(record="all")
        def test_what_the_test_says_of_its_context_stands(context):
            assert context.options == {
                "locale": "en-GB",
                "base_url": "http://localhost:5173",
                "color_scheme": "dark",
            }
            assert system._asked[-1] == {"record": "all"}

        @pytest.mark.browser_context_args(base_url="http://elsewhere")
        def test_a_base_url_of_the_test_s_own_stands(context):
            assert context.options["base_url"] == "http://elsewhere"

        @pytest.mark.encore(frontend=None)
        def test_no_frontend_no_base_url(context):
            assert "base_url" not in context.options

        def test_no_browser_was_launched(browser):
            assert fake_playwright.launched == []
            assert not browser.closed

        @pytest.mark.encore(browser=False)
        def test_a_test_can_have_pytest_playwright_s_own(browser, context):
            assert browser.endpoint is None
            assert len(fake_playwright.launched) == 1
            assert "base_url" not in context.options
        """
    )
    run(suite).assert_outcomes(passed=6)


def test_another_browser_is_not_encore_s_to_run(suite):
    suite.makepyfile("def test_the_page(page): pass")
    result = run(suite, "--browser", "firefox")
    result.assert_outcomes(errors=1)
    result.stdout.fnmatch_lines(["*the Chromium Encore runs, not firefox*"])


def test_pytest_playwright_is_left_alone_outside_a_suite(suite):
    (suite.path / "encore.systest.json").unlink()
    suite.makepyfile(
        """
        import fake_playwright

        def test_the_page(page, browser):
            assert browser.endpoint is None
            assert len(fake_playwright.launched) == 1

        def test_the_session_s_browser_is_shared(browser):
            assert len(fake_playwright.launched) == 1
        """
    )
    run(suite).assert_outcomes(passed=2)


def test_pytest_playwright_is_left_alone_when_encore_s_tests_are_off(
    suite, monkeypatch
):
    suite.makepyfile(
        "def test_the_page(page): assert page.context.browser.endpoint is None"
    )
    monkeypatch.setenv("ENCORE_TEST", "0")
    run(suite).assert_outcomes(passed=1)


def test_a_directory_below_a_suite_s_is_in_it(tmp_path):
    (tmp_path / "encore.systest.json").write_text("{}")
    below = tmp_path / "checkout" / "flows"
    below.mkdir(parents=True)
    assert _playwright_fixtures.in_suite(str(below))
    assert _playwright_fixtures.in_suite(str(tmp_path))
    assert not _playwright_fixtures.in_suite(str(tmp_path.parent))
