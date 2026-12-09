"""System tests: end-to-end tests running against the whole Encore app.

Unlike service tests—which run in isolation as a single service—tests in a
system test suite (a directory with an ``encore.systest.json``) run outside
any service against the full app. Services start on demand when first called,
just as under ``encore run``, using test secrets, test configs, and
session-scoped infrastructure::

    from encore.clients import httpx as clients
    from encore.storage import postgres
    from encore.testing import system

    orders = clients.service_client("orders")
    billing = postgres.Database.named("billing")

    async def test_placing_an_order_charges_the_card():
        response = await orders.post("/orders", json={"sku": "tee", "qty": 2})
        order = response.json()
        # The order's event has been handled by billing's subscription.
        await system.settled()

        row = await billing.query(
            "SELECT amount FROM charges WHERE order_id = $1", order["id"]
        ).one()
        assert row["amount"] == 4000

A system test can call any service and bind any app resource with ``named()``.
Because calls may wait for a service to cold-start, clients from
``encore.clients.httpx`` (like generated clients) disable timeouts by default
unless explicitly configured; custom HTTP clients keep their library defaults
(for example, 5 seconds in httpx).

Each test gets isolated instances of every database, Redis database, and
bucket—migrated and empty—just like a service test. All work services perform
on behalf of the test runs against that test's isolated data, allowing tests to
run concurrently without interfering with one another.

A system test can also start from a ``testing.Fixture``. Its setup runs against
the app, and once all triggered work settles, the resulting state across all
databases, buckets, and Redis databases is snapshotted and copied for each test
that loads the fixture.

Background work that does not originate from a request (such as a worker loop
or polling job) runs against the session's shared data, which isolated tests do
not see. To test such workflows, set ``"data": "shared"`` in
``encore.systest.json`` so tests share that data with services and each other.

Published messages are delivered to subscriptions running in their declaring
services. Use ``settled()`` to wait for delivery rather than
``testing.deliver()``.

Each test receives an ID propagated across every call and message it triggers
so Encore can attribute activity back to the test. Use ``telemetry()`` to
inspect recorded spans and logs; failing tests print their trace tree
automatically.

``settled()`` and ``telemetry()`` are async coroutines; synchronous tests can
call them via ``asyncio.run()``, or use the blocking ``sync_settled()``,
``sync_telemetry()``, and ``sync_browser()`` helpers when another event loop is
already active (such as under Playwright's sync API).

For frontend testing, ``browser()`` starts an Encore-managed headless Chromium
that records page activity and propagates test context automatically. See
``encore.testing.playwright`` for Playwright integration.

Run system tests with ``encore test``, or with ``pytest`` from the suite
directory.
"""

from __future__ import annotations

import asyncio
import json
import sys
from dataclasses import dataclass, field, fields
from types import TracebackType
from typing import TYPE_CHECKING, Any, Literal, Optional, Sequence, Union

from ..internal import testscope
from ..internal.testscope import NOT_SYSTEM
from . import _steps
from . import _test as _current

if TYPE_CHECKING:
    from _typeshed import DataclassInstance

__all__ = [
    "Browser",
    "Delivery",
    "Event",
    "Hop",
    "Link",
    "Log",
    "LostContext",
    "Other",
    "Publish",
    "Query",
    "Request",
    "Span",
    "Step",
    "Telemetry",
    "Test",
    "What",
    "browser",
    "headers",
    "settled",
    "sync_browser",
    "sync_settled",
    "sync_telemetry",
    "telemetry",
    "url",
]


def _test() -> testscope.Scope:
    """Return the active system test scope.

    Raises:
        RuntimeError: If the process is not running system tests or no test is
            currently active.
    """
    if not testscope.testing() or not testscope.system():
        raise RuntimeError(NOT_SYSTEM)
    return _current()


async def settled(timeout: Optional[float] = None) -> None:
    """Wait until all app work triggered by the current test has finished.

    Blocks until no requests to services or gateways are in flight and no
    Pub/Sub messages are queued, in progress, or awaiting retry::

        await orders.post("/orders", json=order)  # publishes order-placed
        await system.settled()                    # billing has handled it

    Only work carrying the current test's ID is waited on, so concurrent tests
    and unrelated background tasks do not block one another. If a service drops
    request context on an outgoing call, that call loses the test ID, runs
    against shared data, and is not awaited here; check ``telemetry()`` to find
    calls that lost context.

    In suites with ``"data": "shared"``, this waits for all in-flight app work
    across the session instead. Detached background tasks spawned by a service
    after answering a request are not tracked.

    Args:
        timeout: Maximum time to wait in seconds (defaults to 30 when ``None``).

    Raises:
        TimeoutError: If the app does not settle before ``timeout``; the
            message lists what was still in progress.
        RuntimeError: If the process is not running system tests or no test is
            currently active.
    """
    core = _test()._core()
    # The session is asked over the process's connection to the daemon,
    # which answers when it has settled: off the event loop.
    await asyncio.to_thread(core.settled, timeout)


def sync_settled(timeout: Optional[float] = None) -> None:
    """Blocking equivalent of :func:`settled` for synchronous tests.

    Useful when an external event loop is already running (for example, under
    Playwright's sync API)::

        def test_pays_from_the_browser(page):
            page.get_by_role("button", name="Pay").click()
            system.sync_settled()

    Args:
        timeout: Maximum time to wait in seconds (defaults to 30 when ``None``).

    Raises:
        TimeoutError: If the app does not settle before ``timeout``; the
            message lists what was still in progress.
        RuntimeError: If the process is not running system tests or no test is
            currently active.
    """
    _test()._core().settled(timeout)


def url(name: str) -> str:
    """Return the URL of gateway or frontend ``name`` in the test session.

    Intended for custom clients (such as a WebSocket client). Frontends start
    on demand on first connection. Requests made with ``encore.clients`` or
    generated clients propagate test context automatically; for other clients,
    pass :func:`headers`.

    Raises:
        ValueError: If no gateway or frontend with ``name`` exists in the app.
        RuntimeError: If the process is not running system tests.
    """
    if not testscope.testing() or not testscope.system():
        raise RuntimeError(NOT_SYSTEM)
    from ..internal.runtime import runtime

    rt = runtime()
    found = rt.system_test_url(name)
    if found is None:
        known = ", ".join(rt.system_test_gateways()) or "none"
        raise ValueError(
            f"the app has no gateway or frontend named {name!r} (known gateways: {known})"
        )
    return found


def headers() -> dict[str, str]:
    """Return HTTP headers that attach a request to the current system test.

    Includes the Request Context field carrying the test ID and the current
    trace context so custom HTTP clients participate in test isolation and
    tracing::

        async with httpx.AsyncClient(base_url=system.url("api")) as client:
            response = await client.get("/health", headers=system.headers())

    Raises:
        RuntimeError: If the process is not running system tests or no test is
            currently active.
    """
    return dict(_test()._core().headers())


async def telemetry(
    settle: bool = True, *, timeout: Optional[float] = None
) -> Telemetry:
    """Return telemetry recorded by the app for the current test.

    Captures all spans and logs produced by the test across services,
    service-to-service requests, queries, and Pub/Sub publishes and deliveries.
    Inspect ``Span.what`` to assert on structured activity::

        recorded = await system.telemetry()
        assert len(recorded.requests(service="catalog")) == 1
        assert all(d.what.handled for d in recorded.deliveries())
        assert recorded.errors() == []

    ``str(recorded)`` formats the trace tree shown on test failure, and
    ``recorded.shape()`` returns a normalized tree (without IDs or timings)
    suitable for snapshot testing.

    Args:
        settle: Whether to wait for the app to settle first (like
            :func:`settled`). Pass ``False`` to read telemetry recorded so far.
        timeout: Maximum time in seconds to wait when ``settle=True``
            (defaults to 30 when ``None``).

    Raises:
        TimeoutError: If the app does not settle before ``timeout``; the
            message lists what was still in progress.
        RuntimeError: If the process is not running system tests or no test is
            currently active.
    """
    core = _test()._core()
    return Telemetry._from_json(
        await asyncio.to_thread(core.telemetry, settle, timeout)
    )


class Step:
    """Context manager marking a named browser step in a system test.

    Returned by :meth:`Browser.step`. Supports both ``with`` and
    ``async with``. Any exception raised inside the block marks the step as
    failed and propagates.
    """

    def __init__(
        self, reporter: _steps.Reporter, name: str, file: str, line: int
    ) -> None:
        """Create an unstarted step ``name`` at ``file:line``."""
        self._reporter = reporter
        self._name = name
        self._file = file
        self._line = line
        self._id: Optional[str] = None

    def __enter__(self) -> Step:
        """Report the step as started to the test session."""
        self._id = self._reporter.begin(self._name, self._file, self._line)
        return self

    def __exit__(
        self,
        kind: Optional[type[BaseException]],
        error: Optional[BaseException],
        traceback: Optional[TracebackType],
    ) -> None:
        """Report the step as ended, recording ``error`` if it failed."""
        self._reporter.end(self._id, _steps.said(error) if error is not None else None)

    async def __aenter__(self) -> Step:
        """Report the step as started to the test session."""
        # Off the event loop: the session is asked over HTTP.
        await asyncio.to_thread(self.__enter__)
        return self

    async def __aexit__(
        self,
        kind: Optional[type[BaseException]],
        error: Optional[BaseException],
        traceback: Optional[TracebackType],
    ) -> None:
        """Report the step as ended, recording ``error`` if it failed."""
        await asyncio.to_thread(self.__exit__, kind, error, traceback)


@dataclass(frozen=True)
class Browser:
    """Handle to the current system test's browser; see :func:`browser`."""

    #: WebSocket URL for Chrome DevTools Protocol clients (e.g. Playwright's
    #: ``connect_over_cdp`` or pyppeteer's ``connect``).
    ws_endpoint: str
    #: Path to the HTML recording written when the test ends (replaying pages
    #: alongside test and app telemetry), or ``None`` if recording is disabled.
    recording: Optional[str]
    _urls: dict[str, str] = field(default_factory=dict, repr=False)
    _steps_url: str = field(default="", repr=False)

    @classmethod
    def _from_json(cls, text: str) -> Browser:
        """Decode a ``Browser`` from the runtime's JSON response."""
        data = json.loads(text)
        return cls(
            ws_endpoint=data.get("ws_endpoint", ""),
            recording=data.get("recording") or None,
            _urls=dict(data.get("urls") or {}),
            _steps_url=data.get("steps_url", ""),
        )

    def url(self, name: str) -> str:
        """Return the ``encore run`` URL for gateway or frontend ``name``.

        Browser requests to this URL are routed to the current test session.

        Raises:
            ValueError: If no gateway or frontend with ``name`` exists in the app.
        """
        found = self._urls.get(name)
        if found is None:
            known = ", ".join(sorted(n for n in self._urls if n != "proxy")) or "none"
            raise ValueError(
                f"the app has no gateway or frontend {name!r} (it has: {known})"
            )
        return found

    def step(self, name: str) -> Step:
        """Return a :class:`Step` context manager for grouping browser actions.

        Browser actions and requests triggered inside the block are recorded
        under ``name`` with the calling source location::

            with browser.step("pay"):
                page.click("#pay")

        Use ``async with`` in async tests. Adapters like
        ``encore.testing.playwright`` report individual calls automatically;
        use ``step()`` for other browser tools or to label a group of calls.
        """
        file, line = _steps.caller(sys._getframe(1))
        return Step(self._reporter(), name, file, line)

    def _reporter(self) -> _steps.Reporter:
        """Return a step reporter connected to this browser's session."""
        return _steps.Reporter(self._steps_url)


def _browser_options(
    record: Optional[str],
    args: Optional[Sequence[str]],
    window: Optional[tuple[int, int]],
) -> str:
    """Validate and serialize browser launch options to JSON for the runtime.

    Raises:
        ValueError: If ``record`` or ``window`` is invalid.
    """
    options: dict[str, Any] = {}
    if record is not None:
        if record not in ("failed", "all", "off"):
            raise ValueError(
                f"a browser's recording is kept for 'failed' tests, 'all', or is "
                f"'off': not {record!r}"
            )
        options["record"] = record
    if args:
        options["args"] = [str(arg) for arg in args]
    if window is not None:
        width, height = window
        if width <= 0 or height <= 0:
            raise ValueError(f"a browser's window has a size: not {window!r}")
        options["width"], options["height"] = int(width), int(height)
    return json.dumps(options) if options else ""


async def browser(
    *,
    record: Optional[Literal["failed", "all", "off"]] = None,
    args: Optional[Sequence[str]] = None,
    window: Optional[tuple[int, int]] = None,
) -> Browser:
    """Return the current test's browser, starting it on first call.

    Launches a headless Chromium managed by Encore for the duration of the
    test, ready to be driven by any Chrome DevTools Protocol client:

    - Reaches gateways and frontends at their ``encore run`` addresses (such as
      ``http://localhost:4000``), routing traffic to the test session.
    - Propagates the test context on every app request so backend work runs
      against the test's isolated data and is awaited by :func:`settled`.
    - Records browser actions, page requests, console errors, uncaught
      exceptions, and failed requests into :func:`telemetry`.
    - Captures a page recording written to ``Browser.recording`` when enabled.

    Use ``encore.testing.playwright`` for Playwright integration with automatic
    step reporting, or connect directly with any CDP client::

        b = await system.browser()
        browser = await pyppeteer.connect(browserWSEndpoint=b.ws_endpoint)
        page = await browser.newPage()
        await page.goto(b.url("web"))

    Encore downloads the ``browser/chromium`` component automatically on first
    use.

    Args:
        record: When to save the HTML recording: ``"failed"`` (failed tests or
            unknown test outcomes), ``"all"``, or ``"off"``. When ``None``,
            falls back to ``ENCORE_TEST_RECORD`` or ``"failed"``. Only the
            first call in a test takes effect.
        args: Extra command-line arguments passed to Chromium.
        window: Window size as ``(width, height)`` in CSS pixels (defaults to
            ``(1280, 800)``).

    Raises:
        RuntimeError: If the process is not running system tests, no test is
            active, or the browser could not be started.
        ValueError: If ``record`` or ``window`` is invalid.
    """
    core = _test()._core()
    options = _browser_options(record, args, window)
    # The session is asked over the process's connection to the daemon,
    # which answers when the browser has started: off the event loop.
    return Browser._from_json(await asyncio.to_thread(core.browser, options))


def sync_browser(
    *,
    record: Optional[Literal["failed", "all", "off"]] = None,
    args: Optional[Sequence[str]] = None,
    window: Optional[tuple[int, int]] = None,
) -> Browser:
    """Blocking equivalent of :func:`browser` for synchronous tests.

    Useful when an external event loop is already running (for example, under
    Playwright's sync API)::

        def test_pays_from_the_browser():
            b = system.sync_browser()
            ...

    Raises:
        RuntimeError: If the process is not running system tests, no test is
            active, or the browser could not be started.
        ValueError: If ``record`` or ``window`` is invalid.
    """
    core = _test()._core()
    return Browser._from_json(core.browser(_browser_options(record, args, window)))


def sync_telemetry(
    settle: bool = True, *, timeout: Optional[float] = None
) -> Telemetry:
    """Blocking equivalent of :func:`telemetry`; see :func:`sync_settled`.

    Args:
        settle: Whether to wait for the app to settle first.
        timeout: Maximum time in seconds to wait when ``settle=True``
            (defaults to 30 when ``None``).

    Raises:
        TimeoutError: If the app does not settle before ``timeout``; the
            message lists what was still in progress.
        RuntimeError: If the process is not running system tests or no test is
            currently active.
    """
    return Telemetry._from_json(_test()._core().telemetry(settle, timeout))


def _ended(scope: testscope.Scope, outcome: str) -> Optional[str]:
    """Record a test's outcome and return rendered telemetry if it failed.

    Used by test runner integrations. ``outcome`` is ``"passed"``,
    ``"failed"``, or ``"skipped"``. For failed tests, returns the current
    rendered trace tree without waiting to settle (or ``None`` if no telemetry
    was recorded). Returns ``None`` for non-system tests or tests that never
    initialized the runtime.
    """
    core = scope._native
    if core is None or not testscope.system():
        return None
    try:
        core.set_outcome(outcome)
        if outcome != "failed":
            return None
        return str(Telemetry._from_json(core.telemetry(False))) or None
    except RuntimeError:
        # The session did not answer: the test's own failure is what to show.
        return None


@dataclass(frozen=True)
class Test:
    """The root span representing the test itself."""

    # Prevent pytest from collecting this dataclass as a test class.
    __test__ = False

    name: str


@dataclass(frozen=True)
class Request:
    """An HTTP or RPC request handled by a service or gateway.

    Recorded by Encore's proxy or gateway regardless of whether the service
    emits its own request spans.
    """

    #: Target service or gateway name.
    service: str
    method: str
    path: str
    #: HTTP status code, or 0 if no response was sent.
    status: int
    #: Matched route template from the service's API spec, if available.
    route: Optional[str] = None
    #: Matched endpoint name, if known.
    endpoint: Optional[str] = None
    #: Calling service name, ``"test"`` for the test itself, or ``None`` if unknown.
    caller: Optional[str] = None
    #: Time spent waiting for the service to cold-start, in nanoseconds.
    cold_start_nanos: Optional[int] = None
    #: Context propagation status for inter-service calls (e.g. ``"propagated"``).
    propagation: Optional[str] = None


@dataclass(frozen=True)
class Query:
    """A database query executed by a service or the test."""

    database: str
    #: Short operation summary (for example, ``INSERT charges``).
    summary: str
    statement: str


@dataclass(frozen=True)
class Publish:
    """A message published to a Pub/Sub topic."""

    topic: str
    message_id: str


@dataclass(frozen=True)
class Delivery:
    """A single delivery attempt of a message to a Pub/Sub subscription."""

    topic: str
    subscription: str
    message_id: str
    #: Delivery attempt number (1 for the first attempt).
    attempt: int
    #: Whether the subscription handler succeeded.
    handled: bool


@dataclass(frozen=True)
class Hop:
    """A proxy or gateway routing step (such as forwarding or cold-start wait)."""


@dataclass(frozen=True)
class Other:
    """Any other span (such as a custom app span, cache command, or connection)."""


#: Union of typed span payloads attached to :attr:`Span.what`.
What = Union[Test, Request, Query, Publish, Delivery, Hop, Other]

_WHAT: dict[str, type[DataclassInstance]] = {
    "test": Test,
    "request": Request,
    "query": Query,
    "publish": Publish,
    "delivery": Delivery,
    "hop": Hop,
    "other": Other,
}


def _what(data: dict[str, Any]) -> What:
    """Decode ``Span.what`` from runtime JSON, falling back to ``Other``."""
    cls = _WHAT.get(data.get("type", ""), Other)
    return _build(cls, data)


def _build(cls: type[DataclassInstance], data: dict[str, Any]) -> Any:
    """Construct ``cls`` from matching keys in ``data``, ignoring unknown fields."""
    names = {f.name for f in fields(cls)}
    return cls(**{name: value for name, value in data.items() if name in names})


@dataclass(frozen=True)
class Event:
    """An event recorded on a span."""

    name: str
    time_unix_nanos: int
    attributes: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class Link:
    """A link from one span to another."""

    trace_id: str
    span_id: str


@dataclass(frozen=True)
class Span:
    """A recorded trace span."""

    trace_id: str
    span_id: str
    name: str
    kind: Literal["internal", "server", "client", "producer", "consumer"]
    #: Service that recorded the span (or the app name for the test's own spans).
    service: str
    #: Instrumentation scope that recorded the span.
    scope: str
    start_unix_nanos: int
    end_unix_nanos: int
    status: Literal["unset", "ok", "error"]
    #: Structured classification of the span.
    what: What
    parent_span_id: Optional[str] = None
    status_message: str = ""
    attributes: dict[str, Any] = field(default_factory=dict)
    events: list[Event] = field(default_factory=list)
    #: Linked spans (for example, a delivery span linked to its publish span).
    links: list[Link] = field(default_factory=list)

    @property
    def duration_nanos(self) -> int:
        """Span duration in nanoseconds."""
        return max(self.end_unix_nanos - self.start_unix_nanos, 0)

    @classmethod
    def _from(cls, data: dict[str, Any]) -> Span:
        return _build(
            cls,
            {
                **data,
                "what": _what(data.get("what") or {}),
                "events": [_build(Event, e) for e in data.get("events") or ()],
                "links": [_build(Link, link) for link in data.get("links") or ()],
            },
        )


@dataclass(frozen=True)
class Log:
    """A log line emitted by a service or a request event captured by Encore."""

    time_unix_nanos: int
    #: ``"error"``, ``"warn"``, ``"info"``, ``"debug"``, or ``"trace"`` (empty if unknown).
    level: str
    body: str
    service: str
    trace_id: str = ""
    span_id: str = ""
    #: Event name for structured capture events rather than plain log lines.
    event_name: str = ""
    attributes: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class LostContext:
    """An inter-service call that failed to propagate request context.

    Because the test ID was lost, the target service ran against shared
    session data rather than the test's isolated data.
    """

    #: Target service name.
    service: str
    method: str
    path: str
    #: Reason context was lost: ``"context_dropped"`` (same trace without
    #: Request Context), ``"detached"`` (new trace), or ``"untraced"``.
    verdict: str
    #: ``True`` if the call belonged to this test's trace; ``False`` if it was
    #: only observed concurrently and may belong to another test.
    of_test: bool
    #: Calling service name, if known.
    caller: Optional[str] = None


@dataclass(frozen=True)
class Telemetry:
    """Telemetry recorded by the test session for a single test.

    ``str(telemetry)`` formats the trace tree displayed on test failure.
    """

    #: Unique identifier of the test.
    test_id: str
    #: All spans across traces triggered by the test, ordered by start time.
    spans: list[Span]
    #: Service log lines and captured request events from those traces, ordered by time.
    logs: list[Log]
    _rendered: str = field(default="", repr=False)
    _shape: str = field(default="", repr=False)
    _errors: list[str] = field(default_factory=list, repr=False)
    _lost: list[LostContext] = field(default_factory=list, repr=False)

    @classmethod
    def _from_json(cls, text: str) -> Telemetry:
        """Decode ``Telemetry`` from the runtime's JSON payload.

        The runtime classifies spans and computes the rendered tree, shape,
        and error summaries consistently across all SDKs.
        """
        data = json.loads(text)
        return cls(
            test_id=data.get("test_id", ""),
            spans=[Span._from(span) for span in data.get("spans") or ()],
            logs=[_build(Log, line) for line in data.get("logs") or ()],
            _rendered=data.get("rendered", ""),
            _shape=data.get("shape", ""),
            _errors=list(data.get("errors") or ()),
            _lost=[
                _build(LostContext, lost) for lost in data.get("lost_context") or ()
            ],
        )

    def requests(
        self,
        *,
        service: Optional[str] = None,
        endpoint: Optional[str] = None,
        caller: Optional[str] = None,
    ) -> list[Span]:
        """Return request spans handled by services and gateways, in order.

        Args:
            service: Filter to requests handled by this service or gateway.
            endpoint: Filter to requests matching this endpoint name.
            caller: Filter to requests made by this service (or ``"test"`` for
                the test itself).
        """
        return self._of(Request, service=service, endpoint=endpoint, caller=caller)

    def queries(self, *, database: Optional[str] = None) -> list[Span]:
        """Return database query spans, in order.

        Args:
            database: Filter to queries run on this database.
        """
        return self._of(Query, database=database)

    def publishes(self, *, topic: Optional[str] = None) -> list[Span]:
        """Return Pub/Sub publish spans, in order.

        Args:
            topic: Filter to messages published to this topic.
        """
        return self._of(Publish, topic=topic)

    def deliveries(
        self, *, topic: Optional[str] = None, subscription: Optional[str] = None
    ) -> list[Span]:
        """Return Pub/Sub delivery spans (one per attempt), in order.

        Args:
            topic: Filter to deliveries for this topic.
            subscription: Filter to deliveries for this subscription.
        """
        return self._of(Delivery, topic=topic, subscription=subscription)

    def _of(self, kind: type, **filters: Optional[str]) -> list[Span]:
        """Return spans whose ``what`` is an instance of ``kind`` matching ``filters``."""
        wanted = {name: value for name, value in filters.items() if value is not None}
        return [
            span
            for span in self.spans
            if isinstance(span.what, kind)
            and all(getattr(span.what, name) == value for name, value in wanted.items())
        ]

    def errors(self) -> list[str]:
        """Return a summary line for each error observed during the test.

        Includes 5xx responses, failed spans, unhandled deliveries,
        inter-service calls that lost request context, and error-level logs.
        """
        return list(self._errors)

    def lost_context(self) -> list[LostContext]:
        """Return inter-service calls that failed to propagate the test context.

        Lists calls known to belong to the test's trace first, followed by
        concurrent calls that may belong to another test (deduplicated by
        call). These are also summarized below the trace tree in ``str()``.
        """
        return list(self._lost)

    def shape(self) -> str:
        """Return a deterministic trace tree without IDs, timestamps, or durations.

        Useful for snapshot testing which services and resources a flow touches.
        """
        return self._shape

    def __str__(self) -> str:
        """Return the formatted trace tree shown when a test fails."""
        return self._rendered
