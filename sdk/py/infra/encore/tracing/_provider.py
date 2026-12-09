"""Encore's ``opentelemetry.trace.TracerProvider`` backed by the runtime."""

from __future__ import annotations

import functools
from typing import Optional

from opentelemetry import trace
from opentelemetry.util import types

from ._encode import Scope
from ._span import Backend
from ._tracer import Tracer


class TracerProvider(trace.TracerProvider):
    """Encore's OpenTelemetry tracer provider, caching one tracer per instrumentation scope.

    Use ``tracer_provider()`` to get the process-wide instance.
    """

    def __init__(self, backend: Backend) -> None:
        self._backend = backend
        self._tracers: dict[Scope, Tracer] = {}

    def get_tracer(
        self,
        instrumenting_module_name: str,
        instrumenting_library_version: Optional[str] = None,
        schema_url: Optional[str] = None,
        attributes: types.Attributes = None,
    ) -> Tracer:
        scope = Scope(instrumenting_module_name, instrumenting_library_version or "")
        tracer = self._tracers.get(scope)
        if tracer is None:
            tracer = self._tracers.setdefault(scope, Tracer(self._backend, scope))
        return tracer


@functools.cache
def tracer_provider() -> TracerProvider:
    """Return Encore's tracer provider backed by the runtime's telemetry pipeline."""
    from ..internal.runtime import runtime

    return TracerProvider(runtime().telemetry())
