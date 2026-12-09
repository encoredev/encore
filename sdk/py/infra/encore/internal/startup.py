"""Application-loop startup for registered Encore resources."""

from __future__ import annotations

import asyncio

from .. import pubsub
from ..logs._api import configure_root_logging
from . import reqfields, testscope
from .runtime import runtime


async def start(
    *,
    logging: bool = True,
    tracing: bool = True,
    subscriptions: bool = True,
) -> None:
    """Initialize Encore and start registered Pub/Sub subscriptions.

    Sets up structured logging on the root ``logging`` logger (unless
    ``logging=False``), ensures the Encore runtime is initialized, registers
    Encore's tracer provider and Request Context propagator as OpenTelemetry's
    global ones (unless ``tracing=False``), and starts all registered Pub/Sub
    subscriptions on the current asyncio event loop (unless
    ``subscriptions=False``). Does not own the event loop or install OS signal
    handlers.

    With the tracer provider registered, instrumentation that reads
    OpenTelemetry's global provider records through Encore. A provider the app
    registered before this call is kept, so set up your own OpenTelemetry
    first, or pass ``tracing=False``. OpenTelemetry accepts one registration
    per process: one made after this call is refused. The tracer provider is
    not registered during tests, where Encore records no spans.

    The propagator adds Request Context extraction to the global propagator
    the app has by then, W3C Trace Context and Baggage by default, so a server
    instrumented through OpenTelemetry reads the fields a request carries. It
    injects nothing. A propagator the app sets after this call replaces it.

    Import all resource declarations before calling this from your async
    entrypoint or framework startup hook. Idempotent per subsystem: calling
    ``start(subscriptions=False)`` early and calling ``start()`` again later
    initializes logging first and starts subscriptions on the second call.
    Repeated calls on the same loop reuse existing consumers and start any
    newly imported subscriptions. If the original loop has closed (for example,
    between test client lifespans), calling ``start`` on a new loop moves
    consumers there.

    Shortly after subscriptions start, the runtime warns about any subscription
    hosted by this service that has no registered handler (for example, one
    declared in a module that was never imported).

    During tests, subscription startup is a no-op: published messages are not
    dispatched to handlers until explicitly delivered with
    ``encore.testing.deliver``.

    Args:
        logging: Whether to attach Encore's ``StructuredLogHandler`` to the
            root ``logging`` logger if it has no handlers yet.
        tracing: Whether to register Encore's tracer provider as
            OpenTelemetry's global tracer provider, if the app has registered
            none, and to add Request Context extraction to the global
            propagator.
        subscriptions: Whether to start registered Pub/Sub subscriptions.
    """
    if logging:
        configure_root_logging()

    rt = runtime()

    if tracing:
        reqfields.install_propagator()
        if not testscope.testing():
            _register_tracer_provider()

    if not subscriptions or testscope.testing():
        return
    subs = list(pubsub._subscriptions)

    # First loop, verify that all subscriptions are available
    for subscription in subs:
        subscription._check_loop()
        subscription._handle.get()

    # Start all subscriptions
    # This way no partial startup is possible
    for subscription in subs:
        subscription._start()

    rt.subscriptions_started()


def _register_tracer_provider() -> None:
    """Make Encore's tracer provider OpenTelemetry's global one, if it has none."""
    from opentelemetry import trace

    from ..tracing import tracer_provider

    # The API's proxy until a provider is registered: an app's own is kept.
    if isinstance(trace.get_tracer_provider(), trace.ProxyTracerProvider):
        trace.set_tracer_provider(tracer_provider())


async def stopped(timeout: float) -> None:
    """Wait up to ``timeout`` seconds for this loop's subscription consumers to stop.

    Consumers end when Encore begins shutdown, each resolved from a runtime
    thread. Awaited before closing the loop so completion callbacks run on it;
    any consumers still pending after ``timeout`` are cancelled.
    """
    loop = asyncio.get_running_loop()
    consumers = {
        consumer
        for subscription in pubsub._subscriptions
        if (consumer := subscription._consumer) is not None
        and consumer.get_loop() is loop
        and not consumer.done()
    }
    if not consumers:
        return
    _, pending = await asyncio.wait(consumers, timeout=timeout)
    for consumer in pending:
        consumer.cancel()
