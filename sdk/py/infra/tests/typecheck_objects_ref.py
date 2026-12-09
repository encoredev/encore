"""What the type checker makes of bucket references; ty checks it, nothing runs it.

Each ``ty: ignore`` marks a use the checker must refuse: run ty with
``--error unused-ignore-comment`` to see that it still does.
"""

from __future__ import annotations

from collections.abc import AsyncIterator
from datetime import datetime, timezone
from typing import Protocol

from typing_extensions import assert_type

from encore.storage import objects

uploads = objects.Bucket("uploads", versioned=True)
archive = objects.Bucket(
    "archive",
    storage_class="infrequent",
    lifecycle=[objects.LifecycleRule(prefix="tmp/", delete_after_days=1)],
    retention=objects.Retention(days=2555),
    object_retention=True,
)


class Archiver(objects.Lister, objects.Remover, Protocol):
    """An app's combination of permissions."""


class Janitor(Archiver, objects.AttrsUpdater, Protocol):
    """A combination of a combination and another permission."""


async def save(store: objects.Uploader, key: str, data: bytes) -> None:
    await store.upload(key, data, cache_control="no-store", metadata={"a": "b"})


async def sweep(store: Archiver) -> None:
    async for entry in store.list(delimiter="/"):
        assert_type(entry.is_prefix, bool)
    async for version in store.list_versions(prefix="a/"):
        assert_type(version.last_modified, datetime | None)
        await store.remove(version.name, version=version.version)


async def everything(store: objects.ReadWriter) -> None:
    attrs = await store.attrs("a")
    assert_type(attrs.metadata["k"], str)
    await store.update_attrs("a", content_disposition="", if_match=attrs)
    await store.extend_retention("a", datetime(2030, 1, 1, tzinfo=timezone.utc))
    await store.upload_if_match("a", b"next", attrs, content_type="text/plain")
    await store.remove_if_match("a", attrs)


async def read(store: objects.Downloader) -> None:
    download = await store.download("a", version="3", offset=2, length=5)
    assert_type(download, objects.Download)
    assert_type(download.revision, objects.Revision)
    assert_type(download.size, int)
    assert_type(download.content_type, str | None)
    assert_type(download.last_modified, datetime | None)
    assert_type(await download.read(), bytes)
    async for chunk in await store.download("a", last=64):
        assert_type(chunk, bytes)
    store.download_stream("a")  # ty: ignore[unresolved-attribute]
    await store.download("a", last="64")  # ty: ignore[invalid-argument-type]


async def replace(store: objects.ReadWriter) -> None:
    # A download's revision, or the attributes', as a value or as they are.
    download = await store.download("a")
    await store.upload_if_match("a", b"next", download.revision)
    attrs = await store.attrs("a")
    assert_type(attrs.revision, objects.Revision)
    await store.remove_if_match("a", attrs.revision)
    await store.update_attrs("a", cache_control="no-store", if_match=download.revision)
    await store.upload_if_match("a", b"next", attrs.etag)  # ty: ignore[invalid-argument-type]
    async for entry in store.list():
        assert_type(entry.last_modified, datetime | None)


async def chunks() -> AsyncIterator[bytes]:
    yield b"next"


async def rewrite(store: objects.IfMatchUploader, attrs: objects.ObjectAttrs) -> None:
    assert_type(await store.upload_if_match("a", chunks(), attrs), objects.ObjectAttrs)
    await store.upload_if_match("a", b"", attrs, if_not_exists=True)  # ty: ignore[unknown-argument]
    await store.upload_if_match("a", "text", attrs)  # ty: ignore[invalid-argument-type]


async def check() -> None:
    uploader = uploads.ref(objects.Uploader)
    assert_type(uploader, objects.Uploader)
    await save(uploader, "a.txt", b"hi")
    await save(uploads, "a.txt", b"hi")

    archiver = uploads.ref(Archiver)
    assert_type(archiver, Archiver)
    await sweep(archiver)
    await sweep(uploads)
    await sweep(uploads.ref(Janitor))
    await archiver.upload("x", b"")  # ty: ignore[unresolved-attribute]
    await sweep(uploads.ref(objects.Lister))  # ty: ignore[invalid-argument-type]

    # A Bucket has every permission; a ReadWriter has all but PublicUrler.
    await everything(uploads)
    readwriter = uploads.ref(objects.ReadWriter)
    await everything(readwriter)
    readwriter.public_url("a")  # ty: ignore[unresolved-attribute]
    public: objects.PublicUrler = uploads
    public.public_url("a")

    await uploads.upload("a", b"", storage_class="auto")  # ty: ignore[invalid-argument-type]

    # Revision matching is a method of its own, with a permission of its own.
    attrs = await uploads.attrs("a")
    await uploads.upload("a", b"", if_match=attrs)  # ty: ignore[unknown-argument]
    await uploads.remove("a", if_match=attrs)  # ty: ignore[unknown-argument]
    rewriter = uploads.ref(objects.IfMatchUploader)
    await rewrite(rewriter, attrs)
    await rewrite(uploads, attrs)
    await rewriter.upload("a", b"")  # ty: ignore[unresolved-attribute]
    await rewrite(uploads.ref(objects.Uploader), attrs)  # ty: ignore[invalid-argument-type]
    await uploads.ref(objects.IfMatchRemover).remove_if_match("a", attrs)
