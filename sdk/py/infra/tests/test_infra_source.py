"""Infra wrappers hand the active span's context to the native calls."""

from __future__ import annotations

from datetime import datetime, timezone
from types import SimpleNamespace
from typing import Any

import pytest

from encore import pubsub
from encore.storage import objects, postgres
from encore.tracing import tracer_provider
from encore.tracing._span import Span
from fake_tracing import FakeBackend

tracer = tracer_provider().get_tracer(__name__)

ATTRS = SimpleNamespace(
    name="k",
    version=None,
    size=1,
    content_type=None,
    etag="e",
    cache_control=None,
    content_disposition=None,
    metadata={},
    last_modified=None,
    storage_class=None,
    retain_until=None,
)


class Iterator:
    async def next(self) -> None:
        return None

    async def next_batch(self) -> None:
        return None

    async def mark_done(self) -> None:
        pass

    async def close(self) -> None:
        pass


class Native:
    """Records the ``source`` of every awaited call."""

    def __init__(self, sources: list[Any]) -> None:
        self.sources = sources

    def __getattr__(self, op: str):
        if op in ("sql_database", "pubsub_topic", "bucket", "object"):
            return lambda name: self

        async def call(*args: Any, source: Any = "missing") -> Any:
            self.sources.append((op, source))
            if op in (
                "upload",
                "attrs",
                "update_attrs",
                "extend_retention",
            ):
                return ATTRS
            if op in ("list", "list_versions"):
                return Iterator()
            if op == "download":
                return SimpleNamespace(
                    revision=None, size=1, content_type=None, last_modified=None
                )
            if op == "query":
                return Iterator()
            if op == "exec":
                return 0
            if op == "begin":
                return self
            return None

        return call


@pytest.fixture
def sources(monkeypatch: pytest.MonkeyPatch) -> list[Any]:
    out: list[Any] = []
    native = Native(out)
    for module in (postgres, pubsub, objects):
        monkeypatch.setattr(module, "runtime", lambda: native)
    return out


async def exercise() -> None:
    db = postgres.Database("db")
    async for _ in db.query("SELECT 1"):
        pass
    await db.query("SELECT 1").first()
    await db.exec("SELECT 1")
    await db.begin()
    await pubsub.Topic("t").publish({})
    b = objects.Bucket("b")
    await b.upload("k", b"x")
    await b.download("k")
    await b.attrs("k")
    await b.exists("k")
    await b.remove("k")
    async for _ in b.list():
        pass
    async for _ in b.list_versions():
        pass
    await b.update_attrs("k", cache_control="no-store")
    await b.extend_retention("k", datetime(2030, 1, 1, tzinfo=timezone.utc))
    await b.signed_upload_url("k")
    await b.signed_download_url("k")


OPS = [
    "query",
    "query",
    "exec",
    "begin",
    "publish",
    "upload",
    "download",
    "attrs",
    "exists",
    "delete",
    "list",
    "list_versions",
    "update_attrs",
    "extend_retention",
    "signed_upload_url",
    "signed_download_url",
]


async def test_calls_carry_the_active_span(sources, backend: FakeBackend):
    with tracer.start_as_current_span("op") as span:
        await exercise()
    assert isinstance(span, Span)
    assert sources == [(op, span.ctx_bytes) for op in OPS]


async def test_calls_without_a_span_carry_none(sources):
    await exercise()
    assert sources == [(op, None) for op in OPS]
