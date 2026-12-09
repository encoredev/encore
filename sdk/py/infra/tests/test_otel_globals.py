"""OpenTelemetry's globals after ``encore.start`` and ``encore.run``.

Both register Encore's tracer provider, unless the app has its own or opts
out, and add Request Context extraction to the global propagator, unless the
app opts out. Importing ``encore`` registers neither.
"""

from __future__ import annotations

import os
import subprocess
import sys

import pytest

from runtime_config import runtime_config

# Says whether OpenTelemetry's global tracer provider is Encore's.
PRELUDE = """
import asyncio

from opentelemetry import trace

import encore
from encore import tracing


def say():
    provider = trace.get_tracer_provider()
    print(provider is tracing.tracer_provider(), flush=True)
"""

START = (
    PRELUDE
    + """
async def main():
    say()
    await encore.start()
    say()
    # Again changes nothing.
    await encore.start()
    say()
    # Through the global API, a span is recorded by Encore.
    print(trace.get_tracer("app").start_span("s").get_span_context().is_valid)


asyncio.run(main())
"""
)

WITHOUT_TRACING = (
    PRELUDE
    + """
async def main():
    await encore.start(tracing=False)
    say()
    print(type(trace.get_tracer_provider()).__name__)


asyncio.run(main())
"""
)

OWN = (
    PRELUDE
    + """
own = trace.NoOpTracerProvider()
trace.set_tracer_provider(own)


async def main():
    await encore.start()
    print(trace.get_tracer_provider() is own)


asyncio.run(main())
"""
)

# A worker that begins the shutdown once it runs.
RUN = (
    PRELUDE
    + """
import threading

from encore import shutdown

threading.Timer(0.3, shutdown.begin).start()
encore.run({options})
say()
"""
)


# Says whether OpenTelemetry's global propagator reads Request Context fields.
PROPAGATOR_PRELUDE = """
import asyncio

from opentelemetry import context, propagate
from opentelemetry.propagators import textmap

import encore
from encore import reqctx

plan = reqctx.Field[str]("plan")
carrier = {"x-encore-meta-ctx-plan": "InBybyI"}  # base64url of "pro" as JSON


def say():
    print(plan.get(propagate.extract(carrier)), flush=True)
"""

PROPAGATOR = (
    PROPAGATOR_PRELUDE
    + """
async def main():
    # Importing encore registered nothing.
    say()
    await encore.start({options})
    say()


asyncio.run(main())
"""
)

OWN_PROPAGATOR = (
    PROPAGATOR_PRELUDE
    + """
OWN = context.create_key("own")


class Own(textmap.TextMapPropagator):
    def extract(self, carrier, context=None, getter=textmap.default_getter):
        from opentelemetry import context as context_api

        return context_api.set_value(OWN, True, context)

    def inject(self, carrier, context=None, setter=textmap.default_setter):
        carrier["own"] = "1"

    @property
    def fields(self):
        return {"own"}


propagate.set_global_textmap(Own())


async def main():
    await encore.start()
    ctx = propagate.extract(carrier)
    print(context.get_value(OWN, ctx), plan.get(ctx))
    out = {}
    propagate.inject(out)
    print(sorted(out))


asyncio.run(main())
"""
)


def _run(script: str) -> list[str]:
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("ENCORE_")
    }
    env["ENCORE_RUNTIME_CONFIG"] = runtime_config()
    out = subprocess.run(
        [sys.executable, "-c", script],
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert out.returncode == 0, out.stderr
    assert "Overriding" not in out.stderr, out.stderr
    return out.stdout.split()


def test_start_registers_encore_s_tracer_provider() -> None:
    assert _run(START) == ["False", "True", "True", "True"]


def test_start_without_tracing_registers_nothing() -> None:
    assert _run(WITHOUT_TRACING) == ["False", "ProxyTracerProvider"]


def test_start_keeps_the_app_s_tracer_provider() -> None:
    assert _run(OWN) == ["True"]


@pytest.mark.parametrize(
    ("options", "registered"),
    [("signals=False", "True"), ("signals=False, tracing=False", "False")],
)
def test_run_registers_encore_s_tracer_provider(options: str, registered: str) -> None:
    assert _run(RUN.replace("{options}", options)) == [registered]


@pytest.mark.parametrize(
    ("options", "after"),
    [("", "pro"), ("tracing=False", "None")],
)
def test_start_adds_request_context_extraction_to_the_propagator(
    options: str, after: str
) -> None:
    assert _run(PROPAGATOR.replace("{options}", options)) == ["None", after]


def test_start_keeps_the_app_s_propagator() -> None:
    assert _run(OWN_PROPAGATOR) == ["True", "pro", "['own']"]
