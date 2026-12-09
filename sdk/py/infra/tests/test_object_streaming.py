"""Streaming wrappers release resources and apply bounded backpressure."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncIterator
from contextlib import aclosing
from types import SimpleNamespace
from typing import Any

import pytest

from encore.storage import objects

ATTRS = SimpleNamespace(
    name="key",
    version=None,
    size=3,
    content_type=None,
    etag="e",
    cache_control=None,
    content_disposition=None,
    metadata={},
    last_modified=None,
    storage_class=None,
    retain_until=None,
)


class Upload:
    def __init__(self) -> None:
        self.chunks: list[bytes] = []
        self.closed = False
        self.finished = False
        self.error: Exception | None = None
        self.block: asyncio.Event | None = None
        self.started = asyncio.Event()

    async def write(self, chunk: bytes) -> None:
        self.started.set()
        if self.block is not None:
            await self.block.wait()
        if self.error:
            raise self.error
        self.chunks.append(chunk)

    async def finish(self) -> Any:
        self.finished = True
        return ATTRS

    async def close(self) -> None:
        self.closed = True


class Download:
    """A native download: what it says of the object, and its chunks."""

    revision = SimpleNamespace(etag="e", version="7")
    size = 3
    content_type = "text/plain"
    last_modified = None

    def __init__(self) -> None:
        self.chunks = iter([b"a", b"", b"bc"])
        self.closed = False
        self.reads = 0
        self.error: Exception | None = None
        self.block: asyncio.Event | None = None
        self.started = asyncio.Event()

    async def read(self) -> bytes:
        self.started.set()
        if self.block is not None:
            await self.block.wait()
        if self.error:
            raise self.error
        return b"".join(self.chunks)

    async def next(self) -> bytes | None:
        self.reads += 1
        self.started.set()
        if self.block is not None:
            await self.block.wait()
        if self.error:
            raise self.error
        return next(self.chunks, None)

    async def close(self) -> None:
        self.closed = True


class Native:
    def __init__(self) -> None:
        self.upload = Upload()
        self.downloaded = Download()
        self.source: bytes | None = None
        self.options: Any = None

    def bucket(self, name: str) -> Native:
        return self

    def object(self, name: str) -> Native:
        return self

    def upload_stream(self, options: Any, source: bytes | None = None) -> Upload:
        self.options, self.source = options, source
        return self.upload

    async def download(self, options: Any, source: bytes | None = None) -> Download:
        self.options, self.source = options, source
        return self.downloaded


@pytest.fixture
def native(monkeypatch: pytest.MonkeyPatch) -> Native:
    native = Native()
    monkeypatch.setattr(objects, "runtime", lambda: native)
    monkeypatch.setattr(objects, "active_ctx_bytes", lambda: b"parent-context")
    return native


async def chunks(*parts: bytes) -> AsyncIterator[bytes]:
    for part in parts:
        yield part


async def test_upload_splits_large_chunks_and_finishes(native: Native) -> None:
    payload = b"x" * (3 * 65536 + 17)
    attrs = await objects.Bucket("b").upload_stream(
        "key", chunks(b"", payload, b"z"), content_type="text/plain", if_not_exists=True
    )
    assert b"".join(native.upload.chunks) == payload + b"z"
    assert max(map(len, native.upload.chunks)) == 65536
    assert native.upload.finished and native.upload.closed
    assert attrs.name == "key"
    assert native.source == b"parent-context"


async def test_empty_upload_finishes(native: Native) -> None:
    await objects.Bucket("b").upload_stream("key", chunks())
    assert native.upload.finished and native.upload.closed
    assert not native.upload.chunks


async def test_upload_producer_failure_aborts(native: Native) -> None:
    async def broken() -> AsyncIterator[bytes]:
        yield b"partial"
        raise ValueError("producer failed")

    with pytest.raises(ValueError, match="producer failed"):
        await objects.Bucket("b").upload_stream("key", broken())
    assert native.upload.closed and not native.upload.finished


async def test_upload_rejects_nonbytes(native: Native) -> None:
    async def broken() -> AsyncIterator[Any]:
        yield "not bytes"

    with pytest.raises(TypeError, match="chunks must be bytes"):
        await objects.Bucket("b").upload_stream("key", broken())
    assert native.upload.closed and not native.upload.finished


async def test_upload_provider_error_preserved(native: Native) -> None:
    native.upload.error = objects.PreconditionFailed("already exists")
    with pytest.raises(objects.PreconditionFailed):
        await objects.Bucket("b").upload_stream("key", chunks(b"data"))
    assert native.upload.closed and not native.upload.finished


async def test_upload_backpressure_and_cancellation(native: Native) -> None:
    native.upload.block = asyncio.Event()
    pulled = 0

    async def producer() -> AsyncIterator[bytes]:
        nonlocal pulled
        for _ in range(3):
            pulled += 1
            yield b"chunk"

    task = asyncio.create_task(objects.Bucket("b").upload_stream("key", producer()))
    await native.upload.started.wait()
    assert pulled == 1
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert native.upload.closed and not native.upload.finished


async def test_download_says_what_the_provider_said(native: Native) -> None:
    download = await objects.Bucket("b").download("key")
    assert isinstance(download, objects.Download)
    assert isinstance(download.revision, objects.Revision)
    assert (download.size, download.content_type) == (3, "text/plain")
    assert download.last_modified is None
    assert repr(download) == "<Download of 3 bytes>"
    assert native.source == b"parent-context"
    # Nothing is read until asked for.
    assert native.downloaded.reads == 0 and not native.downloaded.closed
    with pytest.raises(TypeError, match="is not made"):
        objects.Download()


async def test_download_read_takes_it_whole_and_closes(native: Native) -> None:
    download = await objects.Bucket("b").download("key")
    assert await download.read() == b"abc"
    assert native.downloaded.closed


async def test_download_read_takes_what_is_left(native: Native) -> None:
    download = await objects.Bucket("b").download("key")
    assert await download.__anext__() == b"a"
    assert await download.read() == b"bc"


async def test_download_exhaustion_closes(native: Native) -> None:
    data = [chunk async for chunk in await objects.Bucket("b").download("key")]
    assert data == [b"a", b"", b"bc"]
    assert native.downloaded.closed
    assert native.source == b"parent-context"


async def test_download_early_close_does_not_prefetch(native: Native) -> None:
    async with aclosing(await objects.Bucket("b").download("key")) as stream:
        async for chunk in stream:
            assert chunk == b"a"
            assert native.downloaded.reads == 1
            break
    assert native.downloaded.closed


async def test_download_provider_error_closes(native: Native) -> None:
    native.downloaded.error = objects.ObjectsError("read failed")
    with pytest.raises(objects.ObjectsError, match="read failed"):
        async for _ in await objects.Bucket("b").download("key"):
            pass
    assert native.downloaded.closed

    native.downloaded.closed = False
    with pytest.raises(objects.ObjectsError, match="read failed"):
        await (await objects.Bucket("b").download("key")).read()
    assert native.downloaded.closed


async def test_download_cancellation_closes(native: Native) -> None:
    native.downloaded.block = asyncio.Event()
    stream = await objects.Bucket("b").download("key")
    task = asyncio.create_task(stream.__anext__())
    await native.downloaded.started.wait()
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert native.downloaded.closed


@pytest.mark.parametrize(
    "offset,length,last",
    [
        (-1, None, None),
        (0, 0, None),
        (0, -1, None),
        # The last bytes are a range of their own, and not an empty one.
        (0, None, 0),
        (0, None, -1),
        (4, None, 8),
        (0, 4, 8),
    ],
)
async def test_download_invalid_ranges_fail_before_open(
    native: Native, offset: int, length: int | None, last: int | None
) -> None:
    with pytest.raises(objects.InvalidArgument):
        await objects.Bucket("b").download(
            "key", offset=offset, length=length, last=last
        )
    assert native.options is None


async def test_download_ranges_reach_the_runtime(
    native: Native, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Option classes that keep what they were given.
    kept = SimpleNamespace(
        DownloadOptions=lambda **fields: SimpleNamespace(**fields),
        ByteRange=lambda **fields: fields,
    )
    monkeypatch.setattr(objects, "_native", kept)
    bucket = objects.Bucket("b")
    await bucket.download("key")
    assert native.options.range is None and native.options.version is None
    await bucket.download("key", version="3", offset=2, length=5)
    assert native.options.version == "3"
    assert native.options.range == {"offset": 2, "length": 5}
    await bucket.download("key", offset=7)
    assert native.options.range == {"offset": 7, "length": None}
    await bucket.download("key", last=64)
    assert native.options.range == {"last": 64}
