"""Distributed tracing for application work.

Create a span around an operation::

    from encore import tracing

    with tracing.span("load user") as span:
        span.set_attribute("user.id", user_id)
        user = await load_user(user_id)

A span becomes current inside the block and ends on exit. Nested spans inherit
its trace; uncaught exceptions are recorded, mark it as failed, and propagate.
Use regular ``with`` blocks in async code too.

OpenTelemetry
-------------

Spans share OpenTelemetry context. For standard trace API calls, obtain a tracer
from Encore's provider::

    from encore.tracing import tracer_provider

    tracer = tracer_provider().get_tracer(__name__)

Optional library and framework instrumentation comes from the standard
``opentelemetry-instrumentation-*`` packages, e.g.
``FastAPIInstrumentor().instrument_app(app, tracer_provider=tracer_provider())``.

Encore uses its own cached provider for SDK-created spans rather than
OpenTelemetry's global provider. ``encore.run`` and ``encore.start()`` register
it as the global tracer provider when the app has registered none, so
``opentelemetry.trace.get_tracer`` and instrumentation packages record into the
app's traces with no setup; ``tracing=False`` leaves the global unset. The
global meter and logger providers are left as they are.

OpenTelemetry takes one registration: an app with a tracer provider of its own
registers it before calling either, and passes ``tracer_provider()`` to the
instrumentation it wants recorded by Encore. FastAPI's native telemetry
accepts ``FastAPI(telemetry={"tracer_provider": tracer_provider()})``.

Third-party spans are not automatically redacted, even when using this provider,
and may record raw paths, URLs, queries, or headers. When relying on deployed
request metadata redaction, use Encore-owned request spans without separate
request instrumentation, and redact any custom telemetry copies before
recording.
"""

from typing import ContextManager

from opentelemetry import trace
from opentelemetry.util import types

from ..internal._instrumentation import SDK_SCOPE
from ._provider import TracerProvider, tracer_provider

__all__ = ["span", "tracer_provider", "TracerProvider"]


def span(
    name: str, *, attributes: types.Attributes = None
) -> ContextManager[trace.Span]:
    """Start a current span and end it when the block exits.

    The span shares OpenTelemetry context with instrumentation and logs. An
    uncaught exception is recorded, marks the span as failed, and propagates.
    Use a regular ``with`` block in synchronous or asynchronous code.

    Args:
        name: The operation being traced.
        attributes: Initial span attributes.

    Returns:
        A context manager yielding the OpenTelemetry span.
    """
    return (
        tracer_provider()
        .get_tracer(SDK_SCOPE)
        .start_as_current_span(name, attributes=attributes)
    )
