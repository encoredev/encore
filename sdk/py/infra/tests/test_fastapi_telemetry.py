"""FastAPI's own spans, which ``encore.run`` turns off for its requests.

``run`` records each request's span, and marks the scope as FastAPI marks a
request it observed already, so FastAPI records none of its own. These tests
hold FastAPI to that, in the version the SDK is developed against.
"""

from __future__ import annotations

from typing import Any

import pytest
from fake_tracing import FakeBackend

from encore.tracing import tracer_provider

fastapi = pytest.importorskip("fastapi")


def make_app() -> Any:
    app = fastapi.FastAPI(telemetry={"tracer_provider": tracer_provider()})

    @app.get("/items/{item_id}")
    async def item(item_id: int) -> dict:
        return {"id": item_id}

    return app


async def call(app: Any, **extra: Any) -> int:
    scope = {
        "type": "http",
        "asgi": {"version": "3.0"},
        "http_version": "1.1",
        "method": "GET",
        "scheme": "http",
        "path": "/items/7",
        "raw_path": b"/items/7",
        "root_path": "",
        "query_string": b"",
        "headers": [(b"host", b"t")],
        "client": ("127.0.0.1", 1),
        "server": ("127.0.0.1", 2),
        **extra,
    }
    status = 0

    async def receive() -> dict:
        return {"type": "http.request", "body": b"", "more_body": False}

    async def send(message: dict) -> None:
        nonlocal status
        if message["type"] == "http.response.start":
            status = message["status"]

    await app(scope, receive, send)
    return status


async def test_fastapi_records_its_own_spans_once_a_provider_is_set(
    backend: FakeBackend,
) -> None:
    assert await call(make_app()) == 200
    scopes = {s.scope_name for s in backend.spans()}
    assert "fastapi" in scopes


async def test_the_observed_mark_turns_them_off(backend: FakeBackend) -> None:
    assert await call(make_app(), **{"fastapi.telemetry": None}) == 200
    assert backend.spans() == []
