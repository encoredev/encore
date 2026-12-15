"""HTTP/ASGI server bridge for ``encore.run``.

Wraps the native ``HttpServer`` (powered by ``hyper`` on Encore's Tokio runtime)
and drives an ASGI application across one or more asyncio worker loops,
managing request scopes, ``receive``/``send`` channels, and ASGI lifespan
events. Lifecycle orchestration is controlled by ``encore.run``.
"""

from __future__ import annotations

import asyncio
import concurrent.futures
import socket
import sys
import threading
import traceback
from typing import (
    Any,
    Awaitable,
    Callable,
    Dict,
    MutableMapping,
    Optional,
    Set,
    Tuple,
)

from opentelemetry import context as context_api
from opentelemetry import trace

from ..internal._instrumentation import sdk_logger
from ..internal import reqfields
from ..internal.runtime import _native
from ..tracing._context import span_context_from_bytes
from ._span import RequestSpan

_log = sdk_logger("encore.server")

Scope = MutableMapping[str, Any]
Message = MutableMapping[str, Any]
ASGIApp = Callable[..., Awaitable[None]]

_HTTP_ASGI = {"version": "3.0", "spec_version": "2.4"}
_LIFESPAN_ASGI = {"version": "3.0", "spec_version": "2.0"}

#: Python 3.12+ supports eager task start so non-suspending handlers finish inline.
_EAGER = sys.version_info >= (3, 12)


class Server:
    """ASGI HTTP server backed by Encore's native runtime and worker loops.

    Binds its listening socket during initialization so address conflicts fail
    immediately; begins accepting requests only when ``listen()`` is called
    after ``start()`` completes lifespan startup.
    """

    def __init__(
        self,
        app: ASGIApp,
        *,
        host: str,
        port: int,
        threads: int,
        tracing: bool,
        server_spans: bool,
        max_concurrency: Optional[int],
        read_timeout: float,
    ) -> None:
        if threads < 1:
            raise ValueError("threads must be at least 1")
        if threads > 1 and _gil_enabled():
            raise ValueError(
                "encore.run: threads > 1 requires free-threaded Python with the GIL "
                "disabled (e.g., python3.14t); with the GIL enabled, worker threads "
                "cannot run Python code in parallel"
            )
        self._native = _native.HttpServer(
            host,
            port,
            max_concurrency=max_concurrency,
            tracing=tracing and server_spans,
            read_timeout=read_timeout,
        )
        options = _Options(skip_framework_spans=tracing and server_spans)
        self._main = _Worker(self._native, app, options)
        self._threads = [
            _WorkerThread(_Worker(self._native, app, options))
            for _ in range(threads - 1)
        ]

    @property
    def address(self) -> Tuple[str, int]:
        """The bound ``(host, port)`` address."""
        return self._native.address

    @property
    def inflight(self) -> int:
        """Number of HTTP requests currently being handled."""
        return self._native.inflight

    async def start(self) -> bool:
        """Run ASGI lifespan startup on all workers.

        Returns ``True`` if every worker started successfully; otherwise stops
        any workers that did start and returns ``False``.
        """
        for thread in self._threads:
            thread.start()
        started = await self._main.start()
        others = await asyncio.gather(
            *(asyncio.wrap_future(t.started) for t in self._threads)
        )
        if started and all(others):
            return True
        for thread in self._threads:
            thread.request_stop()
        await self._main.stop()
        await asyncio.gather(*(asyncio.to_thread(t.join) for t in self._threads))
        return False

    def listen(self) -> None:
        """Start accepting connections and dispatching requests to the app."""
        self._native.start()

    def shutdown(self) -> None:
        """Stop accepting new connections and close existing ones once idle.

        Requests awaiting client disconnect are notified immediately.
        """
        self._native.shutdown()

    async def drained(self) -> None:
        """Wait until all active requests finish and all connections close."""
        await self._native.drained()

    def abort(self) -> None:
        """Forcefully close all active connections immediately."""
        self._native.abort()

    async def stop(self) -> None:
        """Cancel remaining request tasks and run ASGI lifespan shutdown on all workers."""
        stops = [
            self._main.stop(),
            *(asyncio.wrap_future(t.request_stop()) for t in self._threads),
        ]
        await asyncio.gather(*stops, return_exceptions=True)

    async def join(self, timeout: float) -> None:
        """Wait off-loop for all worker threads to exit."""
        await asyncio.gather(
            *(asyncio.to_thread(t.join, timeout) for t in self._threads)
        )


class _Options:
    """Per-worker request handling options."""

    def __init__(self, *, skip_framework_spans: bool) -> None:
        #: Suppress FastAPI's built-in spans when the server already records request spans.
        self.skip_framework_spans = skip_framework_spans


def _gil_enabled() -> bool:
    check = getattr(sys, "_is_gil_enabled", None)
    return True if check is None else bool(check())


def _new_loop() -> asyncio.AbstractEventLoop:
    # Workers watch a wakeup socket via `add_reader`, which Windows' ProactorEventLoop lacks.
    if sys.platform == "win32":
        return asyncio.SelectorEventLoop()
    return asyncio.new_event_loop()


class _Worker:
    """Single event-loop worker managing its own ASGI lifespan and request tasks."""

    def __init__(self, server: Any, app: ASGIApp, options: _Options) -> None:
        self.native, fd = server.add_worker()
        self.sock = socket.socket(fileno=fd)
        self.sock.setblocking(False)
        self.app = app
        self.options = options
        self.state: Dict[str, Any] = {}
        self.lifespan = _Lifespan(app, self.state)
        self.tasks: Set[asyncio.Task] = set()
        self.loop: Optional[asyncio.AbstractEventLoop] = None

    async def start(self) -> bool:
        """Run lifespan startup and begin listening for wakeup notifications."""
        self.loop = asyncio.get_running_loop()
        if not await self.lifespan.startup():
            self.sock.close()
            return False
        self.loop.add_reader(self.sock.fileno(), self._wake)
        return True

    async def stop(self) -> None:
        """Stop accepting requests, cancel in-flight tasks, and run lifespan shutdown."""
        assert self.loop is not None
        if not self.sock._closed:  # type: ignore[attr-defined]
            self.loop.remove_reader(self.sock.fileno())
            self.sock.close()
        for task in list(self.tasks):
            task.cancel()
        if self.tasks:
            await asyncio.gather(*self.tasks, return_exceptions=True)
        await self.lifespan.shutdown()

    def _wake(self) -> None:
        try:
            while self.sock.recv(4096):
                pass
        except (BlockingIOError, InterruptedError):
            pass
        assert self.loop is not None
        for request in self.native.take():
            coro = _handle(self.app, request, self.state, self.options)
            if _EAGER:
                task = asyncio.Task(coro, loop=self.loop, eager_start=True)  # type: ignore[call-arg]
            else:
                task = self.loop.create_task(coro)
            if not task.done():
                self.tasks.add(task)
                task.add_done_callback(self.tasks.discard)


class _WorkerThread(threading.Thread):
    """Dedicated thread running a single ``_Worker`` event loop."""

    def __init__(self, worker: _Worker) -> None:
        super().__init__(name="encore-server-worker", daemon=True)
        self.worker = worker
        #: Resolves to ``True`` if lifespan startup succeeded, ``False`` otherwise.
        self.started: concurrent.futures.Future = concurrent.futures.Future()
        #: Resolves once lifespan shutdown finishes.
        self.stopped: concurrent.futures.Future = concurrent.futures.Future()
        self._loop: Optional[asyncio.AbstractEventLoop] = None
        self._stop: Optional[asyncio.Event] = None

    def run(self) -> None:
        loop = _new_loop()
        asyncio.set_event_loop(loop)
        try:
            loop.run_until_complete(self._main())
            loop.run_until_complete(loop.shutdown_asyncgens())
        finally:
            loop.close()

    async def _main(self) -> None:
        self._loop = asyncio.get_running_loop()
        self._stop = asyncio.Event()
        try:
            ok = await self.worker.start()
        except BaseException as error:
            self.started.set_exception(error)
            raise
        self.started.set_result(ok)
        try:
            if ok:
                await self._stop.wait()
                await self.worker.stop()
        finally:
            if not self.stopped.done():
                self.stopped.set_result(None)

    def request_stop(self) -> concurrent.futures.Future:
        """Signal the worker to stop and return a future that resolves when done."""
        if self._loop is not None and self._stop is not None:
            self._loop.call_soon_threadsafe(self._stop.set)
        return self.stopped


async def _handle(
    app: ASGIApp, request: Any, state: Dict[str, Any], options: _Options
) -> None:
    """Handle a single HTTP request by invoking ``app``."""
    method, path, raw_path, query, headers, version, client, server, _ = request.head()
    scope: Dict[str, Any] = {
        "type": "http",
        "asgi": _HTTP_ASGI,
        "http_version": version,
        "method": method,
        "scheme": "http",
        "path": path,
        "raw_path": raw_path,
        "query_string": query,
        "root_path": "",
        "headers": headers,
        "client": client,
        "server": server,
        # Shallow copy of the worker's lifespan state, per the ASGI spec.
        "state": state.copy(),
    }
    # HTTP/2 supports trailers on any response (required for gRPC).
    trailers = version == "2"
    if trailers:
        scope["extensions"] = {"http.response.trailers": {}}

    # Attach the server-managed request span and incoming Request Context fields.
    ctx = context_api.Context()
    traced = request.span_context()
    span_ctx = span_context_from_bytes(*traced) if traced is not None else None
    sampled = span_ctx is not None and span_ctx.trace_flags.sampled
    if span_ctx is not None:
        # Keep the parent for downstream calls without building events and
        # attributes that the native span would discard.
        span = (
            RequestSpan(request, span_ctx)
            if sampled
            else trace.NonRecordingSpan(span_ctx)
        )
        ctx = trace.set_span_in_context(span, ctx)
    fields = request.fields()
    if fields:
        ctx = reqfields.with_fields(dict(fields), ctx)
        if sampled:
            for key, value in reqfields.span_attributes(ctx).items():
                request.span_set_attribute(key, value)
    if options.skip_framework_spans:
        # Tell FastAPI that telemetry is already handled externally.
        scope["fastapi.telemetry"] = None

    body = request.take_body()
    body_done = False

    async def receive() -> Message:
        nonlocal body, body_done
        if not body_done:
            if body is not None:
                chunk, more, body = body, False, None
            else:
                received = await request.receive_body()
                if received is None:
                    # The client disconnected before the body finished.
                    body_done = True
                    return {"type": "http.disconnect"}
                chunk, more = received
            body_done = not more
            return {"type": "http.request", "body": chunk, "more_body": more}
        await request.wait_disconnect()
        return {"type": "http.disconnect"}

    async def send(message: Message) -> None:
        kind = message["type"]
        if kind == "http.response.start":
            # ASGI allows each header pair as a sequence of bytes-like objects.
            headers = [(bytes(k), bytes(v)) for k, v in message.get("headers") or ()]
            request.start_response(
                message["status"],
                headers,
                trailers and bool(message.get("trailers", False)),
            )
        elif kind == "http.response.body":
            data = message.get("body", b"")
            if type(data) is not bytes:
                data = bytes(data)
            more = bool(message.get("more_body", False))
            if not request.send_body(data, more):
                await request.send_body_wait(bytes(data), more)
        elif kind == "http.response.trailers" and trailers:
            headers = [(bytes(k), bytes(v)) for k, v in message.get("headers") or ()]
            request.send_trailers(headers, bool(message.get("more_trailers", False)))
        else:
            raise RuntimeError(
                f"ASGI: unexpected message type {kind!r} for an HTTP request"
            )

    token = context_api.attach(ctx)
    try:
        await app(scope, receive, send)
    except BaseException as error:
        if isinstance(error, Exception):
            if request.disconnected:
                _log.debug(
                    "encore: ASGI application raised an error after the client disconnected",
                    exc_info=True,
                )
            else:
                _log.exception("encore: unhandled exception in ASGI application")
        # Logging above is independent of the exception event on the span.
        if sampled:
            stack = "".join(
                traceback.format_exception(type(error), error, error.__traceback__)
            )
            request.fail(type(error).__qualname__, str(error), stack)
        else:
            request.fail(type(error).__qualname__, "", "")
        if not isinstance(error, Exception):
            raise
    else:
        if not request.started:
            _log.error(
                "encore: ASGI application returned without starting an HTTP response"
            )
        request.finish()
    finally:
        context_api.detach(token)


class _Lifespan:
    """Manages an ASGI application's lifespan protocol on a single worker loop."""

    def __init__(self, app: ASGIApp, state: Dict[str, Any]) -> None:
        self.app = app
        self.state = state
        self.supported = True
        self.task: Optional[asyncio.Task] = None
        self.queue: Optional[asyncio.Queue[Message]] = None
        self.started: Optional[asyncio.Future] = None
        self.stopped: Optional[asyncio.Future] = None
        self.failed: Optional[str] = None

    async def startup(self) -> bool:
        """Run lifespan startup, returning ``True`` if it succeeds or lifespan is unsupported."""
        loop = asyncio.get_running_loop()
        self.queue = asyncio.Queue[Message]()
        self.started = loop.create_future()
        self.stopped = loop.create_future()
        scope = {"type": "lifespan", "asgi": _LIFESPAN_ASGI, "state": self.state}
        self.task = loop.create_task(self._main(scope))
        await self.queue.put({"type": "lifespan.startup"})
        await asyncio.wait(
            {self.started, self.task}, return_when=asyncio.FIRST_COMPLETED
        )
        if not self.supported:
            return True
        if self.started.done():
            return self.started.result()
        return False

    async def shutdown(self) -> None:
        """Run lifespan shutdown if the application supports the lifespan protocol."""
        if not self.supported or self.task is None or self.task.done():
            return
        assert self.queue is not None and self.stopped is not None
        await self.queue.put({"type": "lifespan.shutdown"})
        await asyncio.wait(
            {self.stopped, self.task}, return_when=asyncio.FIRST_COMPLETED
        )

    async def _main(self, scope: Scope) -> None:
        assert (
            self.queue is not None
            and self.started is not None
            and self.stopped is not None
        )
        queue = self.queue
        try:
            await self.app(scope, queue.get, self._send)
        except BaseException as error:  # noqa: BLE001 - reported as the lifespan's outcome
            if not self.started.done():
                # Apps without lifespan support raise on the lifespan scope; continue without it.
                self.supported = False
                _log.debug(
                    "encore: ASGI application does not support lifespan: %r", error
                )
            else:
                _log.exception("encore: unhandled exception in ASGI lifespan")
        finally:
            if not self.started.done():
                self.supported = False
                self.started.set_result(True)
            if not self.stopped.done():
                self.stopped.set_result(None)

    async def _send(self, message: Message) -> None:
        assert self.started is not None and self.stopped is not None
        kind = message["type"]
        if kind == "lifespan.startup.complete":
            self.started.set_result(True)
        elif kind == "lifespan.startup.failed":
            if message.get("message"):
                _log.error(
                    "encore: ASGI application startup failed: %s", message["message"]
                )
            self.started.set_result(False)
        elif kind in ("lifespan.shutdown.complete", "lifespan.shutdown.failed"):
            if kind.endswith("failed") and message.get("message"):
                _log.error(
                    "encore: ASGI application shutdown failed: %s", message["message"]
                )
            if not self.stopped.done():
                self.stopped.set_result(None)
        else:
            raise RuntimeError(f"ASGI: unexpected lifespan message type {kind!r}")
