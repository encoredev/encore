"""Run with `encore test` to use the real runtime and isolated local storage."""

import asyncio
from collections.abc import AsyncIterator
from contextlib import AsyncExitStack, aclosing, asynccontextmanager, suppress
from urllib.parse import parse_qs, unquote, urlparse
from urllib.request import urlopen
from uuid import uuid4

import pytest
import pytest_asyncio
from encore.storage import objects
from hypothesis import example, given, settings
from hypothesis import strategies as st

from resources import public_uploads, uploads, versioned_uploads

# The same bucket as public_uploads, referenced by name.
public_by_name = objects.Bucket.named("public-uploads")


@asynccontextmanager
async def isolated_key(bucket: objects.Remover) -> AsyncIterator[str]:
    """Clean up even when upload or assertions fail, or the test deletes the object."""
    key = f"tests/{uuid4().hex}/space ü.txt"
    try:
        yield key
    finally:
        await remove_if_present(bucket, key)


@pytest_asyncio.fixture
async def object_key() -> AsyncIterator[str]:
    async with isolated_key(uploads.ref(objects.Remover)) as key:
        yield key


@pytest_asyncio.fixture
async def public_key() -> AsyncIterator[str]:
    async with isolated_key(public_uploads.ref(objects.Remover)) as key:
        yield key


@pytest_asyncio.fixture
async def versioned_key() -> AsyncIterator[str]:
    async with isolated_key(versioned_uploads.ref(objects.Remover)) as key:
        yield key


@pytest_asyncio.fixture
async def listing_prefix() -> AsyncIterator[str]:
    prefix = f"listing/{uuid4().hex}/"
    # Register every cleanup before setup begins, including partial upload failures.
    remover = uploads.ref(objects.Remover)
    async with AsyncExitStack() as cleanup:
        for i in range(3):
            cleanup.push_async_callback(remove_if_present, remover, f"{prefix}{i}")
        yield prefix


async def remove_if_present(bucket: objects.Remover, key: str) -> None:
    with suppress(objects.ObjectNotFound):
        await bucket.remove(key)


@pytest.mark.asyncio
@given(payload=st.binary(max_size=64 * 1024))
# Each example is a round trip to the local object store, whose time is the
# machine's, not the code's: a busy CI runner takes over the default 200ms.
@settings(deadline=None)
@example(payload=b"")
@example(payload=b"payload")
@example(payload=b"\x00\xff\x80")
async def test_object_roundtrip(payload: bytes) -> None:
    # A context per generated example avoids sharing a pytest fixture across examples.
    async with isolated_key(uploads.ref(objects.Remover)) as key:
        attrs = await uploads.upload(
            key, payload, content_type="application/octet-stream"
        )
        download = await uploads.download(key)
        # What the provider says of the object comes with the download, and
        # is what its attributes say.
        assert download.revision == attrs.revision
        assert download.size == len(payload)
        assert download.content_type == "application/octet-stream"
        downloaded = await download.read()

        assert isinstance(downloaded, bytes)
        assert downloaded == payload
        # Read whole, nothing is left.
        assert await download.read() == b""
        assert attrs.etag
        assert attrs.name == key
        assert attrs.size == len(payload)
        assert attrs.content_type == "application/octet-stream"


@pytest.mark.asyncio
async def test_object_lifecycle(object_key: str) -> None:
    assert await uploads.exists(object_key) is False
    with pytest.raises(objects.ObjectNotFound):
        await uploads.attrs(object_key)
    with pytest.raises(objects.ObjectNotFound):
        await uploads.download(object_key)

    uploaded = await uploads.upload(object_key, b"abcdef", content_type="text/plain")
    assert uploaded.name == object_key
    assert uploaded.size == 6
    assert uploaded.content_type == "text/plain"
    assert await uploads.exists(object_key) is True
    assert await uploads.attrs(object_key) == uploaded

    with pytest.raises(objects.PreconditionFailed):
        await uploads.upload(
            object_key,
            b"replaced",
            if_not_exists=True,
        )
    assert await (await uploads.download(object_key)).read() == b"abcdef"
    assert await uploads.remove(object_key) is None
    assert await uploads.exists(object_key) is False


@pytest.mark.asyncio
async def test_versioned_object(versioned_key: str) -> None:
    uploaded = await versioned_uploads.upload(versioned_key, b"versioned")
    assert uploaded.version is not None
    assert (
        await versioned_uploads.exists(versioned_key, version=uploaded.version) is True
    )
    assert (
        await versioned_uploads.attrs(versioned_key, version=uploaded.version)
        == uploaded
    )
    assert (
        await (
            await versioned_uploads.download(versioned_key, version=uploaded.version)
        ).read()
        == b"versioned"
    )
    assert (
        await versioned_uploads.remove(versioned_key, version=uploaded.version) is None
    )
    assert (
        await versioned_uploads.exists(versioned_key, version=uploaded.version) is False
    )


@pytest.mark.asyncio
async def test_download_ranges(object_key: str) -> None:
    await uploads.upload(object_key, b"0123456789")
    assert (
        await (await uploads.download(object_key, offset=2, length=3)).read() == b"234"
    )
    assert await (await uploads.download(object_key, offset=7)).read() == b"789"
    with pytest.raises(objects.InvalidArgument):
        await uploads.download(object_key, offset=100, length=1)

    # A range is read of the object as it is: the size is the whole object's.
    part = await uploads.download(object_key, offset=2, length=3)
    assert part.size == 10
    assert await part.read() == b"234"

    # The last bytes, without knowing how many there are; all of them, asked
    # for more.
    tail = await uploads.download(object_key, last=4)
    assert tail.size == 10
    assert await tail.read() == b"6789"
    assert await (await uploads.download(object_key, last=100)).read() == b"0123456789"
    for offset, length, last in [(0, None, 0), (0, None, -1), (2, None, 4), (0, 3, 4)]:
        with pytest.raises(objects.InvalidArgument):
            await uploads.download(object_key, offset=offset, length=length, last=last)


@pytest.mark.asyncio
async def test_a_downloads_revision_guards_the_next_write(object_key: str) -> None:
    written = await uploads.upload(object_key, b"one", content_type="text/plain")
    seen = await uploads.download(object_key)
    # The revision the bytes are of, whichever way it was learned.
    assert seen.revision == written.revision
    assert seen.revision == (await uploads.attrs(object_key)).revision
    assert (seen.size, seen.content_type) == (3, "text/plain")
    assert seen.last_modified is not None and seen.last_modified.tzinfo is not None
    assert await seen.read() == b"one"

    # It replaces only what was read...
    replaced = await uploads.upload_if_match(object_key, b"two", seen.revision)
    assert replaced.revision != seen.revision
    # ...and refuses a writer, or a remover, who read the same.
    with pytest.raises(objects.PreconditionFailed):
        await uploads.upload_if_match(object_key, b"late", seen.revision)
    with pytest.raises(objects.PreconditionFailed):
        await uploads.remove_if_match(object_key, seen.revision)
    assert await (await uploads.download(object_key)).read() == b"two"

    # A range's revision is the object's all the same.
    part = await uploads.download(object_key, last=1)
    assert part.revision == replaced.revision
    await part.aclose()
    await uploads.remove_if_match(object_key, part.revision)
    assert not await uploads.exists(object_key)


@pytest.mark.asyncio
@pytest.mark.parametrize("offset,length", [(0, 0), (-1, None), (0, -1)])
async def test_invalid_byte_range(
    object_key: str, offset: int, length: int | None
) -> None:
    with pytest.raises(objects.InvalidArgument):
        await uploads.download(object_key, offset=offset, length=length)


@pytest.mark.asyncio
async def test_listing(listing_prefix: str) -> None:
    payloads = {f"{listing_prefix}{i}": bytes(i) for i in range(3)}
    expected = {}
    for key, payload in payloads.items():
        attrs = await uploads.upload(key, payload)
        assert attrs.etag
        # A listing says when each object was written, as its attributes do.
        assert attrs.last_modified is not None
        expected[key] = objects.ListEntry(
            key, len(payload), attrs.etag, last_modified=attrs.last_modified
        )

    entries = [entry async for entry in uploads.list(prefix=listing_prefix)]
    assert len(entries) == len(expected)
    assert {entry.name: entry for entry in entries} == expected

    limited = [entry async for entry in uploads.list(prefix=listing_prefix, limit=2)]
    assert len(limited) == 2
    assert len({entry.name for entry in limited}) == 2
    for entry in limited:
        assert entry == expected[entry.name]

    assert [entry async for entry in uploads.list(prefix=listing_prefix, limit=0)] == []
    assert [
        entry async for entry in uploads.list(prefix=listing_prefix + "missing")
    ] == []

    iterator = uploads.list(prefix=listing_prefix)
    async with aclosing(iterator):
        entry = await anext(iterator)
        assert entry == expected[entry.name]
    with pytest.raises(StopAsyncIteration):
        await anext(iterator)


@pytest.mark.asyncio
async def test_negative_list_limit() -> None:
    with pytest.raises(objects.InvalidArgument):
        _ = [entry async for entry in uploads.list(limit=-1)]


def request_bytes(url: str) -> bytes:
    with urlopen(url, timeout=10) as response:
        return response.read()


@pytest.mark.asyncio
async def test_signed_urls(object_key: str) -> None:
    upload_url = await uploads.signed_upload_url(object_key, ttl=120)
    parsed = urlparse(upload_url)
    query = parse_qs(parsed.query)
    assert query["X-Goog-Expires"] == ["120"]
    assert query["X-Goog-Signature"][0]
    assert unquote(parsed.path).endswith("/" + object_key)
    # The local emulator only implements PUT for resumable uploads, not signed
    # uploads. Exercise signing here and actual signed GET requests below.
    await uploads.upload(object_key, b"signed upload")
    download_url = await uploads.signed_download_url(object_key)
    assert parse_qs(urlparse(download_url).query)["X-Goog-Expires"] == ["3600"]
    assert await asyncio.to_thread(request_bytes, download_url) == b"signed upload"


@pytest.mark.asyncio
@pytest.mark.parametrize("ttl", [0, -1, 604801])
async def test_invalid_upload_url_ttl(ttl: int) -> None:
    with pytest.raises(objects.InvalidArgument):
        await uploads.signed_upload_url("invalid-ttl", ttl=ttl)


@pytest.mark.asyncio
@pytest.mark.parametrize("ttl", [0, -1, 604801])
async def test_invalid_download_url_ttl(ttl: int) -> None:
    with pytest.raises(objects.InvalidArgument):
        await uploads.signed_download_url("invalid-ttl", ttl=ttl)


@pytest.mark.asyncio
async def test_public_url(public_key: str) -> None:
    await public_uploads.upload(public_key, b"public download")
    assert (
        await asyncio.to_thread(request_bytes, public_uploads.public_url(public_key))
        == b"public download"
    )
    assert await public_by_name.exists(public_key) is True


@pytest.mark.asyncio
@pytest.mark.parametrize("size", [0, 17, 10 * 1024 * 1024 + 31])
async def test_streaming_roundtrip(object_key: str, size: int) -> None:
    payload = (bytes(range(256)) * ((size + 255) // 256))[:size]

    async def source() -> AsyncIterator[bytes]:
        yield b""
        for offset in range(0, len(payload), 100_003):
            yield payload[offset : offset + 100_003]

    attrs = await uploads.upload_stream(
        object_key, source(), content_type="application/octet-stream"
    )
    assert attrs.size == size
    assert attrs.content_type == "application/octet-stream"
    download = await uploads.download(object_key)
    assert download.size == size
    assert b"".join([chunk async for chunk in download]) == payload
    if size > 16:
        ranged = await uploads.download(object_key, offset=3, length=11)
        assert b"".join([chunk async for chunk in ranged]) == payload[3:14]
        # Part read as it arrives, the rest in one piece.
        mixed = await uploads.download(object_key)
        first = await mixed.__anext__()
        assert first + await mixed.read() == payload
        async with aclosing(await uploads.download(object_key)) as stream:
            assert await stream.__anext__()
        # Closing a response early must not poison later downloads.
        assert (
            await (await uploads.download(object_key, length=11)).read() == payload[:11]
        )


@pytest.mark.asyncio
async def test_streaming_producer_error_does_not_replace_object(
    object_key: str,
) -> None:
    await uploads.upload(object_key, b"original")

    async def broken() -> AsyncIterator[bytes]:
        yield b"partial" * 10_000
        raise ValueError("source failed")

    with pytest.raises(ValueError, match="source failed"):
        await uploads.upload_stream(object_key, broken())
    assert await (await uploads.download(object_key)).read() == b"original"


@pytest.mark.asyncio
async def test_streaming_upload_cancellation(object_key: str) -> None:
    waiting = asyncio.Event()

    async def blocked() -> AsyncIterator[bytes]:
        yield b"partial" * 10_000
        waiting.set()
        await asyncio.Event().wait()

    task = asyncio.create_task(uploads.upload_stream(object_key, blocked()))
    await asyncio.wait_for(waiting.wait(), timeout=5)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await asyncio.wait_for(task, timeout=5)
    assert not await uploads.exists(object_key)


@pytest.mark.asyncio
async def test_streaming_provider_errors(object_key: str) -> None:
    async def source() -> AsyncIterator[bytes]:
        yield b"replacement"

    # What is not there is known before any byte is asked for.
    with pytest.raises(objects.ObjectNotFound):
        await uploads.download(object_key)
    await uploads.upload(object_key, b"original")
    with pytest.raises(objects.PreconditionFailed):
        await uploads.upload_stream(object_key, source(), if_not_exists=True)
    assert await (await uploads.download(object_key)).read() == b"original"
