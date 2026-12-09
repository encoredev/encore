"""Bucket options reach the runtime as given, refs gate methods, errors map."""

from __future__ import annotations

import dataclasses
from collections.abc import AsyncIterator
from datetime import datetime, timedelta, timezone
from types import SimpleNamespace
from typing import Any, Protocol, cast

import pytest

from encore.internal.runtime import _native
from encore.storage import objects

WRITTEN = datetime(2026, 10, 29, 12, 0, tzinfo=timezone.utc)


def native_attrs(name: str = "k", **fields: Any) -> SimpleNamespace:
    values: dict[str, Any] = dict(
        name=name,
        version="7",
        size=3,
        content_type="text/plain",
        etag="e",
        cache_control="no-store",
        content_disposition="inline",
        metadata={"owner": "42"},
        last_modified=WRITTEN,
        storage_class="cold",
        retain_until=None,
    )
    values.update(fields)
    return SimpleNamespace(**values)


class Iterator:
    def __init__(self, items: list[Any]) -> None:
        self.items = list(items)
        self.done = False

    async def next(self) -> Any:
        return self.items.pop(0) if self.items else None

    async def mark_done(self) -> None:
        self.done = True


class Stream:
    """A native upload stream that keeps what is written to it."""

    def __init__(self, key: str) -> None:
        self.key = key
        self.chunks: list[bytes] = []
        self.closed = False

    async def write(self, chunk: bytes) -> None:
        self.chunks.append(chunk)

    async def finish(self) -> Any:
        return native_attrs(self.key)

    async def close(self) -> None:
        self.closed = True


class Object:
    """A native object that records each call as (op, key, args)."""

    def __init__(self, native: Native, bucket: str, key: str) -> None:
        self.native, self.bucket, self.key = native, bucket, key

    def upload_stream(self, *args: Any, source: Any = None) -> Stream:
        stream = Stream(self.key)
        self.native.calls.append(("upload_stream", self.bucket, self.key, args))
        self.native.streams.append(stream)
        return stream

    def __getattr__(self, op: str) -> Any:
        async def call(*args: Any, source: Any = None) -> Any:
            self.native.calls.append((op, self.bucket, self.key, args))
            if op in ("exists",):
                return True
            if op == "delete":
                return None
            return native_attrs(self.key)

        return call


class Native:
    """The runtime and its buckets, recording what the SDK hands them."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, str, str, tuple[Any, ...]]] = []
        self.listed: list[tuple[str, Any]] = []
        self.entries: list[Any] = []
        self.versions: list[Any] = []
        self.streams: list[Stream] = []

    def bucket(self, name: str) -> Any:
        native = self

        class Bucket:
            def object(self, key: str) -> Object:
                return Object(native, name, key)

            async def list(self, options: Any, source: Any = None) -> Iterator:
                native.listed.append(("list", options))
                return Iterator(native.entries)

            async def list_versions(self, options: Any, source: Any = None) -> Iterator:
                native.listed.append(("list_versions", options))
                return Iterator(native.versions)

        return Bucket()


def recorder(kind: str) -> Any:
    return lambda **fields: SimpleNamespace(kind=kind, **fields)


@pytest.fixture
def native(monkeypatch: pytest.MonkeyPatch) -> Native:
    """A runtime fake, with option classes that keep what they were given."""
    native = Native()
    monkeypatch.setattr(objects, "runtime", lambda: native)
    fake = SimpleNamespace(
        **{
            kind: recorder(kind)
            for kind in (
                "UploadOptions",
                "UploadPreconditions",
                "Revision",
                "UpdateAttrs",
                "UpdateAttrsOptions",
                "ExtendRetentionOptions",
                "DeleteOptions",
                "ListOptions",
                "AttrsOptions",
                "ExistsOptions",
                "DownloadOptions",
                "ByteRange",
            )
        }
    )
    monkeypatch.setattr(objects, "_native", fake)
    return native


def seen() -> objects.ObjectAttrs:
    return objects.ObjectAttrs("k", "5", 3, None, "seen-etag")


# Option mapping.


async def test_upload_maps_every_option(native: Native) -> None:
    cet = timezone(timedelta(hours=1))
    attrs = await objects.Bucket("b").upload(
        "k",
        b"abc",
        content_type="text/plain",
        cache_control="no-store",
        content_disposition='attachment; filename="a.txt"',
        metadata={"owner": "42"},
        storage_class="cold",
        retain_until=datetime(2033, 1, 1, 1, 0, tzinfo=cet),
    )
    ((op, bucket, key, (data, options)),) = native.calls
    assert (op, bucket, key, data) == ("upload", "b", "k", b"abc")
    assert options.content_type == "text/plain"
    assert options.cache_control == "no-store"
    assert options.content_disposition == 'attachment; filename="a.txt"'
    assert options.metadata == {"owner": "42"}
    assert options.storage_class == "cold"
    assert options.retain_until == datetime(2033, 1, 1, tzinfo=timezone.utc)
    assert options.retain_until.tzinfo is timezone.utc
    assert options.preconditions is None
    assert attrs.cache_control == "no-store"


async def test_upload_without_options_sends_none(native: Native) -> None:
    await objects.Bucket("b").upload("k", b"", if_not_exists=True)
    options = native.calls[0][3][1]
    assert options.metadata is None and options.storage_class is None
    assert options.retain_until is None
    assert options.preconditions.not_exists is True
    assert options.preconditions.if_match is None


async def test_upload_refuses_a_naive_retain_until(native: Native) -> None:
    with pytest.raises(objects.InvalidArgument, match="timezone-aware"):
        await objects.Bucket("b").upload("k", b"", retain_until=datetime(2033, 1, 1))
    assert native.calls == []


async def test_update_attrs_leaves_out_what_is_none(native: Native) -> None:
    await objects.Bucket("b").update_attrs(
        "k", content_disposition="", metadata={}, version="2", if_match=seen()
    )
    ((op, _, key, (attrs, options)),) = native.calls
    assert (op, key) == ("update_attrs", "k")
    assert attrs.content_type is None and attrs.cache_control is None
    assert attrs.content_disposition == ""
    assert attrs.metadata == {}
    assert options.version == "2"
    assert options.if_match.version == "5"

    await objects.Bucket("b").update_attrs("k", cache_control="no-cache")
    attrs, options = native.calls[1][3]
    assert attrs.metadata is None and attrs.cache_control == "no-cache"
    assert options.if_match is None


async def test_extend_retention_sends_utc(native: Native) -> None:
    pst = timezone(timedelta(hours=-8))
    await objects.Bucket("b").extend_retention(
        "k", datetime(2034, 1, 1, tzinfo=pst), version="4"
    )
    ((op, _, _, (until, options)),) = native.calls
    assert op == "extend_retention"
    assert until == datetime(2034, 1, 1, 8, tzinfo=timezone.utc)
    assert until.tzinfo is timezone.utc
    assert options.version == "4"


async def test_remove_maps_the_version(native: Native) -> None:
    await objects.Bucket("b").remove("k", version="3")
    ((op, _, _, (options,)),) = native.calls
    assert op == "delete"
    assert options.version == "3" and not hasattr(options, "if_match")


async def test_upload_if_match_matches_the_revision(native: Native) -> None:
    attrs = await objects.Bucket("b").upload_if_match(
        "k", b"abc", seen(), content_type="text/plain", metadata={"owner": "42"}
    )
    ((op, _, key, (data, options)),) = native.calls
    assert (op, key, data) == ("upload", "k", b"abc")
    assert options.content_type == "text/plain"
    assert options.metadata == {"owner": "42"}
    assert options.preconditions.not_exists is None
    assert options.preconditions.if_match.etag == "seen-etag"
    assert options.preconditions.if_match.version == "5"
    assert attrs.name == "k"


async def test_upload_if_match_streams_an_async_iterable(native: Native) -> None:
    async def chunks() -> AsyncIterator[bytes]:
        yield b"x" * 65537
        yield b"y"

    await objects.Bucket("b").upload_if_match("k", chunks(), seen())
    ((op, _, _, (options,)),) = native.calls
    assert op == "upload_stream"
    assert options.preconditions.if_match.etag == "seen-etag"
    (stream,) = native.streams
    assert stream.chunks == [b"x" * 65536, b"x", b"y"] and stream.closed

    async def strings() -> AsyncIterator[Any]:
        yield "not bytes"

    with pytest.raises(TypeError, match="upload_if_match chunks must be bytes"):
        await objects.Bucket("b").upload_if_match("k", strings(), seen())


async def test_upload_if_match_refuses_what_it_cannot_match(native: Native) -> None:
    bucket = objects.Bucket("b")
    with pytest.raises(TypeError, match="not None"):
        await bucket.upload_if_match("k", b"", cast(Any, None))
    with pytest.raises(TypeError, match="not str"):
        await bucket.upload_if_match("k", cast(Any, "text"), seen())
    with pytest.raises(TypeError, match="if_not_exists"):
        await cast(Any, bucket).upload_if_match("k", b"", seen(), if_not_exists=True)
    assert native.calls == []


async def test_if_match_takes_a_revision_of_its_own(native: Native) -> None:
    # What attributes name, as a value: from attrs, or as a download gives it.
    revision = seen().revision
    assert isinstance(revision, objects.Revision)
    bucket = objects.Bucket("b")
    await bucket.upload_if_match("k", b"abc", revision)
    await bucket.remove_if_match("k", revision)
    await bucket.update_attrs("k", cache_control="no-store", if_match=revision)
    upload, delete, update = native.calls
    for if_match in (
        upload[3][1].preconditions.if_match,
        delete[3][0].if_match,
        update[3][1].if_match,
    ):
        assert (if_match.etag, if_match.version) == ("seen-etag", "5")

    with pytest.raises(TypeError, match="not str"):
        await bucket.remove_if_match("k", cast(Any, "seen-etag"))
    with pytest.raises(TypeError, match="not str"):
        await bucket.update_attrs("k", if_match=cast(Any, "seen-etag"))
    with pytest.raises(TypeError, match="is not made"):
        objects.Revision()


def test_revisions_are_equal_by_what_they_name() -> None:
    def rev(etag: str, version: str | None) -> objects.Revision:
        return objects.ObjectAttrs("k", version, 3, None, etag).revision

    # The same version, its ETag worded two ways; and another version.
    assert rev("CJ", "7") == rev('"abc"', "7")
    assert rev("CJ", "7") != rev("CJ", "8")
    # No version on either side, or on one: the ETag decides.
    assert rev("abc", None) == rev("abc", None)
    assert rev("abc", None) != rev("abd", None)
    assert rev("abc", "7") == rev("abc", None)
    # Nothing else is a revision, and none is a key.
    assert rev("abc", "7") != objects.ObjectAttrs("k", "7", 3, None, "abc")
    with pytest.raises(TypeError, match="unhashable"):
        hash(rev("abc", "7"))
    with pytest.raises(TypeError, match="unhashable"):
        hash(_native.Revision(etag="abc", version="7"))


async def test_remove_if_match_matches_the_revision(native: Native) -> None:
    await objects.Bucket("b").remove_if_match("k", seen())
    ((op, _, key, (options,)),) = native.calls
    assert (op, key) == ("delete", "k")
    assert not hasattr(options, "version")
    assert options.if_match.etag == "seen-etag"
    assert options.if_match.version == "5"

    with pytest.raises(TypeError, match="not None"):
        await objects.Bucket("b").remove_if_match("k", cast(Any, None))


async def test_upload_and_remove_take_no_revision(native: Native) -> None:
    bucket = cast(Any, objects.Bucket("b"))
    with pytest.raises(TypeError, match="if_match"):
        await bucket.upload("k", b"", if_match=seen())
    with pytest.raises(TypeError, match="if_match"):
        await bucket.upload_stream("k", b"", if_match=seen())
    with pytest.raises(TypeError, match="if_match"):
        await bucket.remove("k", if_match=seen())
    assert native.calls == []


async def test_list_passes_the_delimiter(native: Native) -> None:
    native.entries = [
        SimpleNamespace(name="a/", size=0, etag="", is_prefix=True, last_modified=None),
        SimpleNamespace(
            name="b", size=1, etag="e", is_prefix=False, last_modified=WRITTEN
        ),
    ]
    entries = [e async for e in objects.Bucket("b").list(prefix="", delimiter="/")]
    assert entries == [
        objects.ListEntry("a/", 0, "", True),
        objects.ListEntry("b", 1, "e", False, last_modified=WRITTEN),
    ]
    ((op, options),) = native.listed
    assert op == "list" and options.delimiter == "/"


async def test_list_versions_yields_versions(native: Native) -> None:
    native.versions = [
        SimpleNamespace(
            name="a", version="2", size=1, etag="x", latest=True, last_modified=WRITTEN
        ),
        SimpleNamespace(
            name="a", version="1", size=1, etag="y", latest=False, last_modified=None
        ),
    ]
    versions = [v async for v in objects.Bucket("b").list_versions(prefix="a", limit=5)]
    assert versions == [
        objects.ObjectVersion("a", "2", 1, "x", True, WRITTEN),
        objects.ObjectVersion("a", "1", 1, "y", False, None),
    ]
    ((op, options),) = native.listed
    assert op == "list_versions"
    assert (options.prefix, options.limit) == ("a", 5)
    assert not hasattr(options, "delimiter")


async def test_list_versions_with_limit_zero_lists_nothing(native: Native) -> None:
    assert [v async for v in objects.Bucket("b").list_versions(limit=0)] == []
    with pytest.raises(objects.InvalidArgument):
        async for _ in objects.Bucket("b").list_versions(limit=-1):
            pass
    assert native.listed == []


async def test_attrs_has_the_new_fields(native: Native) -> None:
    attrs = await objects.Bucket("b").attrs("k")
    assert attrs == objects.ObjectAttrs(
        "k",
        "7",
        3,
        "text/plain",
        "e",
        cache_control="no-store",
        content_disposition="inline",
        metadata={"owner": "42"},
        last_modified=WRITTEN,
        storage_class="cold",
        retain_until=None,
    )
    # Metadata leaves the attributes hashable, as they were.
    assert hash(attrs) == hash(dataclasses.replace(attrs, metadata={}))


# The native option classes take what the SDK hands them.


def test_native_options_accept_the_new_fields() -> None:
    revision = _native.Revision(etag="e", version="1")
    _native.UploadOptions(
        content_type="text/plain",
        cache_control="no-store",
        content_disposition="inline",
        metadata={"owner": "42"},
        storage_class="infrequent",
        retain_until=WRITTEN,
        preconditions=_native.UploadPreconditions(if_match=revision),
    )
    _native.UpdateAttrs(content_disposition="", metadata=None)
    _native.UpdateAttrsOptions(version="1", if_match=revision)
    _native.ExtendRetentionOptions(version="1")
    _native.DeleteOptions(if_match=revision)
    _native.ListOptions(prefix="a/", limit=1, delimiter="/")
    _native.DownloadOptions(version="1", range=_native.ByteRange(offset=2, length=3))
    _native.DownloadOptions(range=_native.ByteRange(last=64))


def test_native_options_refuse_an_unknown_storage_class() -> None:
    with pytest.raises(
        objects.InvalidArgument, match='unknown storage class "glacier"'
    ):
        _native.UploadOptions(storage_class="glacier")
    with pytest.raises(objects.InvalidArgument, match="unknown storage class"):
        _native.UploadOptions(storage_class="Cold")


# Errors from the core, through a bucket the runtime has no config for: its
# checks run before the bucket is reached.


async def test_invalid_arguments_carry_the_core_message() -> None:
    bucket = objects.Bucket("unconfigured")
    with pytest.raises(objects.InvalidArgument) as err:
        await bucket.upload("k", b"", metadata={"Owner": "42"})
    assert str(err.value) == 'metadata key "Owner" must match [a-z0-9][a-z0-9_-]*'

    with pytest.raises(
        objects.InvalidArgument, match="cannot be set on individual objects"
    ):
        await bucket.upload("k", b"", storage_class=cast(Any, "auto"))


async def test_other_failures_are_objects_errors() -> None:
    with pytest.raises(objects.ObjectsError) as err:
        async for _ in objects.Bucket("unconfigured").list_versions():
            pass
    assert type(err.value) is objects.ObjectsError


def test_error_hierarchy() -> None:
    for exc in (
        objects.ObjectNotFound,
        objects.PreconditionFailed,
        objects.InvalidArgument,
        objects.ObjectRetained,
    ):
        assert issubclass(exc, objects.ObjectsError)
    assert objects.ObjectRetained is _native.ObjectRetained


# References.


class Archiver(objects.Lister, objects.Remover, Protocol): ...


class Janitor(Archiver, objects.AttrsUpdater, Protocol):
    """A combination of a combination."""


def test_ref_grants_one_permission(native: Native) -> None:
    ref = objects.Bucket("uploads").ref(objects.Uploader)
    assert callable(ref.upload) and callable(ref.upload_stream)
    assert dir(ref) == ["upload", "upload_stream"]
    with pytest.raises(AttributeError, match="needs the Downloader permission"):
        _ = cast(Any, ref).download
    with pytest.raises(AttributeError, match="has no attribute 'name'"):
        _ = cast(Any, ref).name
    assert repr(ref) == "<Uploader reference to bucket 'uploads'>"


async def test_ref_calls_reach_the_bucket(native: Native) -> None:
    ref = objects.Bucket("uploads").ref(objects.Uploader)
    await ref.upload("k", b"x", cache_control="no-store")
    ((op, bucket, key, (data, options)),) = native.calls
    assert (op, bucket, key, data) == ("upload", "uploads", "k", b"x")
    assert options.cache_control == "no-store"


def test_ref_grants_an_app_combination() -> None:
    ref = cast(Any, objects.Bucket("uploads").ref(Archiver))
    assert dir(ref) == ["list", "list_versions", "remove"]
    with pytest.raises(AttributeError) as err:
        _ = ref.upload
    assert str(err.value) == (
        "the Archiver reference to bucket 'uploads' has no upload: "
        "that needs the Uploader permission"
    )

    nested = cast(Any, objects.Bucket("uploads").ref(Janitor))
    assert dir(nested) == [
        "extend_retention",
        "list",
        "list_versions",
        "remove",
        "update_attrs",
    ]


def test_readwriter_grants_all_but_public_url() -> None:
    ref = cast(Any, objects.Bucket("uploads").ref(objects.ReadWriter))
    for method in (
        "upload",
        "upload_stream",
        "download",
        "list",
        "list_versions",
        "attrs",
        "exists",
        "remove",
        "signed_upload_url",
        "signed_download_url",
        "update_attrs",
        "extend_retention",
        "upload_if_match",
        "remove_if_match",
    ):
        assert callable(getattr(ref, method)), method
    with pytest.raises(AttributeError, match="needs the PublicUrler permission"):
        _ = ref.public_url


def test_if_match_refs_grant_only_their_method() -> None:
    uploader = cast(Any, objects.Bucket("uploads").ref(objects.IfMatchUploader))
    assert dir(uploader) == ["upload_if_match"]
    for method in ("upload", "download"):
        with pytest.raises(AttributeError, match="needs the"):
            getattr(uploader, method)
    remover = cast(Any, objects.Bucket("uploads").ref(objects.IfMatchRemover))
    assert dir(remover) == ["remove_if_match"]
    with pytest.raises(AttributeError, match="needs the Remover permission"):
        _ = remover.remove
    with pytest.raises(AttributeError, match="needs the IfMatchRemover permission"):
        _ = cast(Any, objects.Bucket("uploads").ref(objects.Remover)).remove_if_match


def test_ref_refuses_what_is_not_a_permission() -> None:
    class Other(Protocol):
        def download(self, name: str) -> bytes: ...

    bucket = objects.Bucket("uploads")
    for perms in ("Uploader", None, int, objects.Bucket):
        with pytest.raises(TypeError, match="takes a permission"):
            bucket.ref(cast(Any, perms))
    with pytest.raises(TypeError, match="not a permission on a bucket"):
        bucket.ref(Other)


# Declarations.


def test_bucket_declaration() -> None:
    rule = objects.LifecycleRule(prefix="logs/", move_to_infrequent_after_days=30)
    bucket = objects.Bucket(
        "uploads",
        versioned=True,
        storage_class="auto",
        lifecycle=[rule],
        retention=objects.Retention(days=2555),
        object_retention=True,
    )
    assert bucket.name == "uploads"
    assert bucket._lifecycle == (rule,)

    with pytest.raises(ValueError, match="unknown storage class"):
        objects.Bucket("b", storage_class=cast(Any, "glacier"))
    with pytest.raises(TypeError, match="LifecycleRule"):
        objects.Bucket("b", lifecycle=[cast(Any, {"delete_after_days": 1})])
    with pytest.raises(TypeError, match="Retention"):
        objects.Bucket("b", retention=cast(Any, 2555))


def test_lifecycle_rule_is_a_frozen_keyword_dataclass() -> None:
    rule = objects.LifecycleRule(
        delete_noncurrent_after_days=30, keep_noncurrent_versions=5
    )
    assert rule == objects.LifecycleRule(
        keep_noncurrent_versions=5, delete_noncurrent_after_days=30
    )
    assert rule.prefix is None and rule.delete_after_days is None
    assert hash(rule) == hash(
        objects.LifecycleRule(
            delete_noncurrent_after_days=30, keep_noncurrent_versions=5
        )
    )
    with pytest.raises(TypeError):
        cast(Any, objects.LifecycleRule)("tmp/")
    with pytest.raises(dataclasses.FrozenInstanceError):
        cast(Any, rule).prefix = "x"
    assert "delete_noncurrent_after_days=30" in repr(rule)


def test_retention() -> None:
    assert objects.Retention(2555) == objects.Retention(days=2555)
