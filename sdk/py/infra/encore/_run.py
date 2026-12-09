"""``encore.run``: manage a service's lifecycle from startup to graceful shutdown.

When given an ASGI app, ``encore.run`` serves it with Encore's HTTP server on
the address Encore assigns and starts Encore's Pub/Sub subscriptions. On
SIGTERM or SIGINT (Ctrl-C or Ctrl-Break on Windows), it shuts down gracefully
with Encore: in-flight requests finish, the app shuts down, and Encore cleans
up its resources within the shutdown deadline.
"""

from __future__ import annotations

import asyncio
import os
import signal
import socket
import sys
import threading
from typing import Any, Awaitable, Callable, Dict, List, Optional, Tuple

from .internal._instrumentation import sdk_logger

_log = sdk_logger("encore")


def listen_addr() -> str:
    """Return the ``host:port`` address the service should listen on.

    Reads ``ENCORE_LISTEN_ADDR`` when set by Encore, otherwise ``0.0.0.0:PORT``
    (defaulting ``PORT`` to ``8000``).
    """
    listen = os.environ.get("ENCORE_LISTEN_ADDR")
    if listen:
        return listen
    return f"0.0.0.0:{os.environ.get('PORT', '8000')}"


def run(
    app: Optional[Callable[..., Awaitable[None]]] = None,
    *,
    host: Optional[str] = None,
    port: Optional[int] = None,
    threads: int = 1,
    logging: bool = True,
    tracing: bool = True,
    server_spans: bool = True,
    signals: bool = True,
    subscriptions: bool = True,
    max_concurrency: Optional[int] = None,
    read_timeout: float = 30.0,
) -> None:
    """Run the service until Encore shuts it down.

    When given an ASGI ``app`` (such as FastAPI or Starlette), serves it with
    Encore's HTTP server over HTTP/1.1 and HTTP/2 (``h2c``) on the address
    Encore assigns. Each request receives its Request Context and, when
    ``tracing`` is enabled, a ``SERVER`` span continuing the incoming trace,
    recorded from arrival to response and named using the deployed route when
    available. When ``app`` is omitted (for example, in a service that only
    consumes Pub/Sub messages), runs the lifecycle and subscriptions without
    starting an HTTP server.

    On startup, runs the app's lifespan startup, begins listening for requests,
    and starts Encore's Pub/Sub subscriptions (via ``encore.start()``). On
    SIGTERM or SIGINT, initiates graceful shutdown with Encore: stops accepting
    new connections and Pub/Sub messages, waits for in-flight requests to
    finish, runs the app's lifespan shutdown, and lets Encore clean up
    resources within its shutdown deadline. A second SIGINT (Ctrl-C) stops
    waiting for the app. On Windows, Ctrl-Break acts like Ctrl-C.

    FastAPI can record its own server, dependency, endpoint, and serialization
    spans when configured with a tracer provider. By default, ``encore.run``
    disables those spans so each request has a single server span. Pass
    ``server_spans=False`` to leave span recording to your framework, which
    records through Encore's tracer provider once it is OpenTelemetry's
    global one.

    With ``tracing`` enabled, ``encore.run`` registers Encore's tracer
    provider as OpenTelemetry's global tracer provider and adds Request
    Context extraction to the global propagator, as ``encore.start()`` does,
    once the app's lifespan startup has run: a provider or propagator the app
    registered by then is kept. Encore leaves the global meter and logger
    providers unchanged.

    Args:
        app: The ASGI application (such as a FastAPI or Starlette ``app``).
        host: Host address to bind. Defaults to ``ENCORE_LISTEN_ADDR`` (set by
            Encore), or ``0.0.0.0``.
        port: Port to listen on. Defaults to the port in
            ``ENCORE_LISTEN_ADDR``, ``PORT``, or ``8000``.
        threads: Number of event loops handling requests, each running on its
            own thread with its own lifespan ``state``. Values greater than 1
            require free-threaded Python with the GIL disabled.
        logging: Whether to attach Encore's ``StructuredLogHandler`` to the
            root ``logging`` logger if it has no handlers yet.
        tracing: Whether to record a span for each request using Encore's
            tracer provider, to register that provider as OpenTelemetry's
            global tracer provider if the app has registered none, and to add
            Request Context extraction to the global propagator.
        server_spans: Whether Encore's server records each request's span and
            suppresses FastAPI's built-in spans. Set to ``False`` to delegate
            span recording to a framework configured with a tracer provider.
        signals: Whether to install ``SIGTERM``/``SIGINT`` (and Windows
            ``SIGBREAK``/stop-request) handlers to drive graceful shutdown.
            When ``False``, call ``encore.shutdown.begin()`` to stop the
            service.
        subscriptions: Whether to start registered Pub/Sub subscriptions.
        max_concurrency: Maximum number of concurrent requests to handle;
            additional requests wait until a slot is free. ``None`` imposes no
            limit.
        read_timeout: Maximum time, in seconds, a client may take to send
            request headers, a small body up to 64 KiB (buffered before calling
            the app, returning 408 on timeout), or each chunk of a larger body
            (signaling client disconnect on timeout).

    Raises:
        SystemExit: If the app's lifespan startup fails, or if Encore's
            shutdown does not complete in time.
        ValueError: If ``threads > 1`` on a Python build with the GIL enabled.
        OSError: If the listen address cannot be bound.
    """
    http: Any = None
    if app is not None:
        from .server._serve import Server

        host, port = _address(host, port)
        http = Server(
            app,
            host=host,
            port=port,
            threads=threads,
            tracing=tracing,
            server_spans=server_spans,
            max_concurrency=max_concurrency,
            read_timeout=read_timeout,
        )

    from .server._serve import _new_loop

    loop = _new_loop()
    try:
        code = loop.run_until_complete(
            _lifecycle(
                http,
                logging=logging,
                tracing=tracing,
                signals=signals,
                subscriptions=subscriptions,
            )
        )
    finally:
        try:
            loop.run_until_complete(loop.shutdown_asyncgens())
        finally:
            loop.close()
    if code:
        raise SystemExit(code)


def _address(host: Optional[str], port: Optional[int]) -> Tuple[str, int]:
    """The address to listen on: the arguments, else the one Encore assigns."""
    assigned_host, _, assigned_port = listen_addr().rpartition(":")
    assigned_host = assigned_host.strip("[]") or "0.0.0.0"
    return (
        host if host is not None else assigned_host,
        port if port is not None else int(assigned_port),
    )


async def _lifecycle(
    http: Any,
    *,
    logging: bool = True,
    tracing: bool = True,
    signals: bool = True,
    subscriptions: bool = True,
) -> int:
    """Start the service, wait for a stop signal, and shut it down: the exit code."""
    if logging:
        from .logs._api import configure_root_logging

        configure_root_logging()

    if http is not None and not await http.start():
        _log.error("encore: application startup failed; exiting")
        return 1

    from .internal.startup import start as start_encore

    # Before the subscriptions start and the service says it serves: a stop
    # signal sent once either has must shut it down, not interrupt it.
    loop = asyncio.get_running_loop()
    stop = asyncio.Event()
    force = asyncio.Event()
    if signals:
        restore = _on_signals(loop, stop, force)
    else:
        from . import shutdown

        def _wake() -> None:
            loop.call_soon_threadsafe(stop.set)

        restore = shutdown._on_begin(_wake)
    try:
        await start_encore(logging=False, tracing=tracing, subscriptions=subscriptions)
        if http is not None:
            http.listen()
            bound_host, bound_port = http.address
            _log.info("encore: serving on http://%s:%s", bound_host, bound_port)
        await stop.wait()
        return await _shutdown(http, force)
    finally:
        restore()


async def _shutdown(http: Any, force: asyncio.Event) -> int:
    from . import shutdown
    from .internal.startup import stopped as subscriptions_stopped

    # Cooperative: Encore cleans up the resources the app uses once the app
    # says it is done (its requests answered, its lifespan shut down), or at
    # its deadline. A second interrupt stops waiting for the app at once.
    shutdown.begin(cooperative=True)
    if http is not None:
        http.shutdown()
        deadline = asyncio.ensure_future(shutdown.cleanup())
        forced = asyncio.ensure_future(force.wait())

        async def within(awaitable: Awaitable[Any]) -> bool:
            """Await ``awaitable`` until Encore's deadline or a second interrupt."""
            task = asyncio.ensure_future(awaitable)
            await asyncio.wait(
                {task, deadline, forced}, return_when=asyncio.FIRST_COMPLETED
            )
            if task.done():
                return True
            task.cancel()
            # Read what it ends with, so asyncio has nothing to warn of.
            task.add_done_callback(lambda t: t.cancelled() or t.exception())
            return False

        try:
            if not await within(http.drained()):
                _log.warning(
                    "encore: shutting down with %d unfinished requests", http.inflight
                )
                http.abort()
            if not await within(http.stop()):
                _log.warning("encore: application shutdown did not finish in time")
        finally:
            deadline.cancel()
            forced.cancel()
    shutdown.mark_application_drained()
    if http is not None:
        # Off this loop, which Encore's cleanup may still need.
        await http.join(1.0)

    result = await shutdown.completed()
    # Before the loop closes: the subscriptions' consumers ended as the
    # shutdown began.
    await subscriptions_stopped(_CONSUMERS_STOP)
    return result.code()


#: How long the subscriptions' consumers may take to end once shutdown has
#: completed.
_CONSUMERS_STOP = 1.0


#: How long after the first signal the same one again is a new one, not the
#: first delivered twice.
_REPEAT_SECS = 1.0


def _on_signals(
    loop: asyncio.AbstractEventLoop, stop: asyncio.Event, force: asyncio.Event
) -> Callable[[], None]:
    """Stop on SIGTERM and SIGINT; a second SIGINT abandons the requests in flight.

    A stop signal often arrives twice: sent to the process group, and
    forwarded by a wrapper in it, as `uv run`. So SIGTERM again changes
    nothing, and SIGINT again forces only as a second interrupt, a second
    Ctrl-C, some time after the first.

    On Windows, where no process can send another SIGTERM, Ctrl-Break
    (SIGBREAK) is an interrupt as Ctrl-C is: it is the one console event
    that can be sent to a process group of its own, and the one Encore sends
    to interrupt a process. Encore's stop request, which it asks of a
    process waiting for it in place of Ctrl-Break, arrives as SIGBREAK too.
    """
    first: List[float] = []
    interrupts = _interrupts()

    def handle(signum: int) -> None:
        now = loop.time()
        if not stop.is_set():
            first.append(now)
            stop.set()
            return
        if signum in interrupts and now - first[0] > _REPEAT_SECS:
            force.set()

    signals = [signal.SIGTERM, *interrupts]
    previous = {s: signal.getsignal(s) for s in signals}
    if threading.current_thread() is not threading.main_thread():
        return lambda: None
    if sys.platform == "win32":
        from .internal.runtime import listen_stop_request

        restore = _on_signals_windows(loop, signals, previous, handle)
        # Now that SIGBREAK stops the service.
        listen_stop_request()
        return restore
    for s in signals:
        loop.add_signal_handler(s, handle, s)

    def restore() -> None:
        for s, handler in previous.items():
            loop.remove_signal_handler(s)
            signal.signal(s, handler)

    return restore


def _interrupts() -> List[int]:
    """The signals that interrupt: a second one, later, stops waiting for the app."""
    if sys.platform == "win32":
        return [signal.SIGINT, signal.SIGBREAK]
    return [signal.SIGINT]


def _on_signals_windows(
    loop: asyncio.AbstractEventLoop,
    signals: List[int],
    previous: Dict[int, Any],
    handle: Callable[[int], None],
) -> Callable[[], None]:
    """Have ``handle`` take ``signals`` on ``loop``, on Windows.

    A handler runs only once the main thread runs Python again, and on
    Windows the loop waiting for its sockets is not woken by a signal: one
    with nothing else to do would never stop. So each signal also writes to
    a socket the loop watches, as the proactor loop does for itself.
    """
    wake, woken = socket.socketpair()
    wake.setblocking(False)
    woken.setblocking(False)

    def drain() -> None:
        try:
            while woken.recv(4096):
                pass
        except (BlockingIOError, InterruptedError):
            pass

    loop.add_reader(woken.fileno(), drain)
    wakeup = signal.set_wakeup_fd(wake.fileno(), warn_on_full_buffer=False)
    for s in signals:
        signal.signal(s, lambda signum, _: loop.call_soon_threadsafe(handle, signum))

    def restore() -> None:
        for s, handler in previous.items():
            signal.signal(s, handler)
        signal.set_wakeup_fd(wakeup)
        loop.remove_reader(woken.fileno())
        wake.close()
        woken.close()

    return restore
