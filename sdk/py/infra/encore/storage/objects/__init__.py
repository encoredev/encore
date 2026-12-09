"""Object storage buckets declared at module scope and provisioned by Encore.

Use the bucket's async methods to upload, download, inspect, and remove objects.
Listing returns an async iterator; public URL construction is synchronous.

Typical usage example:

    from typing import Protocol

    from encore.storage import objects

    uploads = objects.Bucket(
        "uploads",
        versioned=True,
        lifecycle=[objects.LifecycleRule(prefix="tmp/", delete_after_days=1)],
    )

    async def save(key: str, data: bytes) -> None:
        await uploads.upload(key, data, cache_control="no-store")

A reference grants permissions on a bucket, for code that should only do
some things with it:

    async def store(bucket: objects.Uploader, key: str, data: bytes) -> None:
        await bucket.upload(key, data)

    await store(uploads.ref(objects.Uploader), "a.txt", b"hi")

    # Several permissions: declare their combination.
    class Archiver(objects.Lister, objects.Remover, Protocol): ...

    archive = uploads.ref(Archiver)
"""

from __future__ import annotations

from collections.abc import (
    AsyncGenerator,
    AsyncIterable,
    AsyncIterator,
    Mapping,
    Sequence,
)
from dataclasses import dataclass, field
from datetime import datetime, timezone
from typing import Any, Literal, Protocol, TypeVar, cast

from typing_extensions import TypeForm, is_protocol

from ...internal.testscope import Handle
from ...internal.runtime import _native, runtime
from ...tracing._context import active_ctx_bytes

ObjectsError = _native.ObjectsError
ObjectNotFound = _native.ObjectNotFound
PreconditionFailed = _native.PreconditionFailed
InvalidArgument = _native.InvalidArgument
ObjectRetained = _native.ObjectRetained

#: How often an object is expected to be read, which its storage is priced by:
#: ``infrequent`` about once a month or less, ``cold`` once a quarter or less.
StorageClass = Literal["standard", "infrequent", "cold"]

#: A bucket's storage class: an object's, or ``auto``, where the provider moves
#: objects between classes by how often they are read.
BucketStorageClass = Literal["standard", "infrequent", "cold", "auto"]

_BUCKET_STORAGE_CLASSES = ("standard", "infrequent", "cold", "auto")

_P = TypeVar("_P")


class Revision:
    """One revision of an object: what an ``if_match`` precondition compares.

    An object's attributes give it (``ObjectAttrs.revision``), and so does a
    download, of the bytes it reads (``Download.revision``). Pass it to
    upload_if_match(), remove_if_match() or update_attrs()'s ``if_match`` to
    act only if the object is still this revision.

    Opaque: what identifies a revision differs by provider. Two are equal
    when they name the same revision, wherever each came from. That is no
    equivalence a hash can follow, so a revision can't be a key of a dict or
    a member of a set.
    """

    __slots__ = ("_native",)

    def __init__(self) -> None:
        """Not for apps: a revision comes from attributes or a download."""
        raise TypeError(
            "a Revision is not made: take ObjectAttrs.revision or Download.revision"
        )

    @classmethod
    def _of(cls, native: _native.Revision) -> Revision:
        revision = object.__new__(cls)
        revision._native = native
        return revision

    def __eq__(self, other: object) -> bool:
        """Whether both name the same revision."""
        if not isinstance(other, Revision):
            return NotImplemented
        return self._native == other._native

    __hash__ = None

    def __repr__(self) -> str:
        """Nothing of what it names: that is the provider's."""
        return "<Revision>"


@dataclass(frozen=True)
class ObjectAttrs:
    """Metadata for a stored object.

    It names the object's revision: pass it, or its ``revision``, to
    upload_if_match(), remove_if_match() or update_attrs()'s ``if_match`` to
    act only if the object is still this revision.

    Attributes:
        name: The object's logical key.
        version: The stored version identifier, if available.
        size: The object's size in bytes.
        content_type: The MIME type, if available.
        etag: The opaque entity tag.
        cache_control: The Cache-Control header it is served with, if any.
        content_disposition: The Content-Disposition header it is served
            with, if any.
        metadata: Custom metadata; empty when it has none.
        last_modified: When this version was written (UTC), if known.
        storage_class: Its storage class; ``auto`` for every object of an
            ``auto`` bucket, None for a class set outside Encore.
        retain_until: Its own retain-until time (UTC), if it has one.
    """

    name: str
    version: str | None
    size: int
    content_type: str | None
    etag: str
    cache_control: str | None = None
    content_disposition: str | None = None
    metadata: Mapping[str, str] = field(default_factory=dict, hash=False)
    last_modified: datetime | None = None
    storage_class: BucketStorageClass | None = None
    retain_until: datetime | None = None

    @property
    def revision(self) -> Revision:
        """This revision of the object, as a value of its own.

        Equal to the revision of a download that reads the same bytes.
        """
        return Revision._of(_native.Revision(etag=self.etag, version=self.version))

    @classmethod
    def _from_native(cls, attrs: _native.ObjectAttrs) -> ObjectAttrs:
        return cls(
            attrs.name,
            attrs.version,
            attrs.size,
            attrs.content_type,
            attrs.etag,
            cache_control=attrs.cache_control,
            content_disposition=attrs.content_disposition,
            metadata=attrs.metadata,
            last_modified=attrs.last_modified,
            storage_class=cast("BucketStorageClass | None", attrs.storage_class),
            retain_until=attrs.retain_until,
        )


@dataclass(frozen=True)
class ListEntry:
    """An object, or a common prefix, returned by a bucket listing.

    Attributes:
        name: The object's logical key, or for a common prefix, the prefix,
            ending in the delimiter.
        size: The object's size in bytes; 0 for a prefix.
        etag: The opaque entity tag; empty for a prefix.
        is_prefix: Whether the entry is a common prefix of a listing with a
            delimiter rather than an object.
        last_modified: When the object was written (UTC), as attrs() gives
            it; None for a prefix, or if unknown.
    """

    name: str
    size: int
    etag: str
    is_prefix: bool = False
    last_modified: datetime | None = None


class Download:
    """A download under way, as download() returns it.

    The provider has answered: what it says of the object is here, and the
    object's bytes are still to come. Read them whole with read(), or as
    they arrive with ``async for``:

        d = await uploads.download("big.bin")
        async for chunk in d:
            hasher.update(chunk)

    A download not read to its end holds its connection. When stopping
    early, call aclose(), or use ``contextlib.aclosing(d)``. Exhaustion,
    errors and cancellation close it, and so does read().

    Attributes:
        revision: The revision the bytes are of. Pass it to
            upload_if_match() or remove_if_match() to write or remove the
            object only if it is still what was read.
        size: The size of the whole object in bytes, also when a range of
            it is read.
        content_type: The MIME type, if available.
        last_modified: When the object last changed (UTC), if known.
    """

    __slots__ = ("_native", "revision", "size", "content_type", "last_modified")

    revision: Revision
    size: int
    content_type: str | None
    last_modified: datetime | None

    def __init__(self) -> None:
        """Not for apps: a download comes from Bucket.download()."""
        raise TypeError("a Download is not made: call download() on a bucket")

    @classmethod
    def _of(cls, native: _native.Download) -> Download:
        download = object.__new__(cls)
        download._native = native
        download.revision = Revision._of(native.revision)
        download.size = native.size
        download.content_type = native.content_type
        download.last_modified = native.last_modified
        return download

    async def read(self) -> bytes:
        """The rest of the download, in one piece.

        All of it, if nothing has been read yet; empty once it has all been
        read.

        Raises:
            ObjectsError: The download fails midway.
        """
        try:
            return await self._native.read()
        finally:
            await self._native.close()

    def __aiter__(self) -> AsyncIterator[bytes]:
        """The download's bytes as chunks, of whatever size they arrive in."""
        return self

    async def __anext__(self) -> bytes:
        """The next chunk.

        Raises:
            ObjectsError: The download fails midway.
        """
        try:
            chunk = await self._native.next()
        except BaseException:
            # An error, or the task was cancelled: the rest is not wanted.
            await self._native.close()
            raise
        if chunk is None:
            await self._native.close()
            raise StopAsyncIteration
        return chunk

    async def aclose(self) -> None:
        """Drop what has not been read, which cancels the transfer."""
        await self._native.close()

    def __repr__(self) -> str:
        """The download, by the size of the object it reads."""
        return f"<Download of {self.size} bytes>"


@dataclass(frozen=True)
class ObjectVersion:
    """One stored version of an object, as list_versions() returns it.

    Attributes:
        name: The object's logical key.
        version: The version identifier; None for an object in an unversioned
            S3 bucket.
        size: The version's size in bytes.
        etag: The opaque entity tag.
        latest: Whether this is the live version. A removed object has none.
        last_modified: When the version was written (UTC), if known.
    """

    name: str
    version: str | None
    size: int
    etag: str
    latest: bool
    last_modified: datetime | None = None


@dataclass(frozen=True, init=False)
class LifecycleRule:
    """What the provider does with a bucket's objects as they age.

    A rule applies to the objects whose names start with ``prefix``, or to all
    of them, and takes at least one action. Days count from when an object
    was written, or for the noncurrent fields, from when a version was
    replaced or removed. Providers act within about a day, never early.

    Attributes:
        prefix: Only objects whose names start with it.
        move_to_infrequent_after_days: Move an object to ``infrequent``; at
            least 30.
        move_to_cold_after_days: Move an object to ``cold``; with both
            moves, at least 30 days after the move to ``infrequent``.
        delete_after_days: Delete an object. In a versioned bucket it becomes
            a noncurrent version, as remove() does.
        delete_noncurrent_after_days: Versioned buckets: delete a noncurrent
            version this many days after it was replaced or removed.
        keep_noncurrent_versions: Versioned buckets: never delete the newest
            this many noncurrent versions; on its own, delete those beyond.
    """

    prefix: str | None
    move_to_infrequent_after_days: int | None
    move_to_cold_after_days: int | None
    delete_after_days: int | None
    delete_noncurrent_after_days: int | None
    keep_noncurrent_versions: int | None

    def __init__(
        self,
        *,
        prefix: str | None = None,
        move_to_infrequent_after_days: int | None = None,
        move_to_cold_after_days: int | None = None,
        delete_after_days: int | None = None,
        delete_noncurrent_after_days: int | None = None,
        keep_noncurrent_versions: int | None = None,
    ) -> None:
        """Declare a lifecycle rule; Encore checks it when it parses the app.

        Args:
            prefix: Only objects whose names start with it; None for all.
            move_to_infrequent_after_days: Days until an object moves to
                ``infrequent``.
            move_to_cold_after_days: Days until an object moves to ``cold``.
            delete_after_days: Days until an object is deleted.
            delete_noncurrent_after_days: Days until a noncurrent version is
                deleted.
            keep_noncurrent_versions: The newest noncurrent versions to keep.
        """
        set_field = object.__setattr__
        set_field(self, "prefix", prefix)
        set_field(self, "move_to_infrequent_after_days", move_to_infrequent_after_days)
        set_field(self, "move_to_cold_after_days", move_to_cold_after_days)
        set_field(self, "delete_after_days", delete_after_days)
        set_field(self, "delete_noncurrent_after_days", delete_noncurrent_after_days)
        set_field(self, "keep_noncurrent_versions", keep_noncurrent_versions)


@dataclass(frozen=True)
class Retention:
    """A bucket's retention: every object is kept at least ``days`` days.

    An object can't be deleted or overwritten sooner on GCP, Encore Cloud and
    R2, which raise ObjectRetained. On AWS the delete or overwrite succeeds,
    and the version written stays underneath until its retention ends.

    Attributes:
        days: How long each object is kept after it was written.
    """

    days: int


def _validate_ttl(ttl: int) -> None:
    if not 1 <= ttl <= 604800:
        raise InvalidArgument("ttl must be between 1 and 604800 seconds")


def _utc(value: datetime, what: str) -> datetime:
    """``value`` in UTC, for the runtime. A naive datetime has no instant."""
    if not isinstance(value, datetime):
        raise TypeError(f"{what} must be a datetime, not {type(value).__name__}")
    if value.tzinfo is None or value.utcoffset() is None:
        raise InvalidArgument(f"{what} must be timezone-aware")
    return value.astimezone(timezone.utc)


def _revision(revision: Revision | ObjectAttrs | None) -> _native.Revision | None:
    """The revision ``revision`` names: its own, or an object's attributes'."""
    if revision is None:
        return None
    if isinstance(revision, Revision):
        return revision._native
    if isinstance(revision, ObjectAttrs):
        return _native.Revision(etag=revision.etag, version=revision.version)
    raise TypeError(
        f"a revision is a Revision or an ObjectAttrs, not {type(revision).__name__}"
    )


def _match(revision: Revision | ObjectAttrs) -> _native.Revision:
    """The revision an ``*_if_match`` method matches, which must be given.

    Without one, the write or delete would be unconditional.
    """
    native = _revision(revision)
    if native is None:
        raise TypeError("revision must be a Revision or an ObjectAttrs, not None")
    return native


def _download_options(
    version: str | None, offset: int, length: int | None, last: int | None
) -> _native.DownloadOptions:
    """A download's options, with its byte range checked."""
    if last is not None:
        if offset != 0 or length is not None:
            raise InvalidArgument("last can't be combined with offset or length")
        if last <= 0:
            raise InvalidArgument("last must be positive")
        return _native.DownloadOptions(
            version=version, range=_native.ByteRange(last=last)
        )
    if offset < 0 or (length is not None and length <= 0):
        raise InvalidArgument("offset must be nonnegative and length must be positive")
    return _native.DownloadOptions(
        version=version,
        range=(
            _native.ByteRange(offset=offset, length=length)
            if offset != 0 or length is not None
            else None
        ),
    )


def _preconditions(
    if_not_exists: bool, if_match: _native.Revision | None
) -> _native.UploadPreconditions | None:
    if not if_not_exists and if_match is None:
        return None
    return _native.UploadPreconditions(
        not_exists=True if if_not_exists else None, if_match=if_match
    )


def _upload_options(
    content_type: str | None,
    cache_control: str | None,
    content_disposition: str | None,
    metadata: Mapping[str, str] | None,
    storage_class: StorageClass | None,
    retain_until: datetime | None,
    if_not_exists: bool = False,
    if_match: _native.Revision | None = None,
) -> _native.UploadOptions:
    return _native.UploadOptions(
        content_type=content_type,
        cache_control=cache_control,
        content_disposition=content_disposition,
        metadata=dict(metadata) if metadata is not None else None,
        storage_class=storage_class,
        retain_until=(
            _utc(retain_until, "retain_until") if retain_until is not None else None
        ),
        preconditions=_preconditions(if_not_exists, if_match),
    )


class Bucket:
    """An object-storage bucket.

    Declare at module scope so Encore can discover and provision the bucket.

    Storage failures raise ObjectsError or its subclasses. A missing object
    raises ObjectNotFound, except for exists(), which returns False.

    A Bucket has every permission: it can be passed where code expects
    ``objects.Uploader``, ``objects.ReadWriter`` and so on. Use ref() to hand
    out fewer.
    """

    def __init__(
        self,
        name: str,
        *,
        versioned: bool = False,
        public: bool = False,
        storage_class: BucketStorageClass | None = None,
        lifecycle: Sequence[LifecycleRule] = (),
        retention: Retention | None = None,
        object_retention: bool = False,
        tags: Mapping[str, str] | None = None,
    ) -> None:
        """Declare an object-storage bucket at module scope.

        Encore reads the configuration when it parses the app and provisions
        the bucket from it: each argument must be a literal.

        Args:
            name: The bucket's resource name.
            versioned: Whether to retain previous object versions.
            public: Whether objects are publicly accessible.
            storage_class: The class an upload gets when it names none;
                ``standard`` when None. With ``auto`` the provider moves
                objects between classes by how often they are read, and
                objects can't be given a class.
            lifecycle: Rules for what the provider does with objects as they
                age, at most 100.
            retention: Keep every object at least this long after it was
                written.
            object_retention: Whether objects may carry their own
                retain-until time (upload's ``retain_until``,
                extend_retention()).
            tags: Key/value classification for policies to read, such as
                ``{"data": "pci"}``. Keys and values are lowercase letters,
                digits, ``_`` and ``-``, at most 63 characters; a key starts
                with a letter, and keys starting with ``encore`` are reserved.
                At most 32. A dict of string literals: Encore reads it from the
                source, and the runtime ignores it.
        """
        if storage_class is not None and storage_class not in _BUCKET_STORAGE_CLASSES:
            raise ValueError(
                f"unknown storage class {storage_class!r}: use standard, "
                "infrequent, cold or auto"
            )
        for rule in lifecycle:
            if not isinstance(rule, LifecycleRule):
                raise TypeError(
                    f"lifecycle takes objects.LifecycleRule values, not {rule!r}"
                )
        if retention is not None and not isinstance(retention, Retention):
            raise TypeError(f"retention takes objects.Retention, not {retention!r}")
        self._name = name
        self._versioned = versioned
        self._public = public
        self._storage_class = storage_class
        self._lifecycle = tuple(lifecycle)
        self._retention = retention
        self._object_retention = object_retention
        # Under test, each test's instance of it.
        self._handle = Handle(
            lambda: runtime().bucket(name),
            lambda test: test._core().bucket(name),
            what=f"bucket {name!r}",
        )

    @property
    def _impl(self) -> _native.Bucket:
        return self._handle.get()

    @classmethod
    def named(cls, name: str) -> Bucket:
        """Reference an existing bucket configured for this service by name."""
        return cls(name)

    @property
    def name(self) -> str:
        """The declared bucket name."""
        return self._name

    def ref(self, perms: TypeForm[_P], /) -> _P:
        """A reference to the bucket that has only the permissions ``perms``.

        Pass it to code that should only do some things with the bucket. It
        shares the bucket's connection, so it is cheap to make.

        Args:
            perms: One permission, such as ``objects.Uploader``, or a Protocol
                of the app's combining several:
                ``class Archiver(objects.Lister, objects.Remover, Protocol): ...``.

        Returns:
            The reference. A method the permissions don't grant raises
            AttributeError.

        Raises:
            TypeError: ``perms`` is not a bucket permission.
        """
        return cast("_P", _BucketRef(self, _granted(perms)))

    async def upload(
        self,
        name: str,
        data: bytes,
        *,
        content_type: str | None = None,
        cache_control: str | None = None,
        content_disposition: str | None = None,
        metadata: Mapping[str, str] | None = None,
        storage_class: StorageClass | None = None,
        retain_until: datetime | None = None,
        if_not_exists: bool = False,
    ) -> ObjectAttrs:
        """Upload bytes, replacing any existing object, and return metadata.

        Versioned buckets retain previous versions.

        Args:
            name: The object's logical key.
            data: The bytes to store.
            content_type: The optional MIME type.
            cache_control: The Cache-Control header to serve it with.
            content_disposition: The Content-Disposition header to serve it
                with.
            metadata: Custom metadata. Keys match ``[a-z0-9][a-z0-9_-]*``,
                values are printable ASCII, and together they fit the
                provider's limit (8 KiB on GCS, 2 KiB on S3).
            storage_class: The object's class; the bucket's when None.
            retain_until: Keep the object until then (timezone-aware). The
                bucket must be declared with ``object_retention=True``.
            if_not_exists: Whether to reject overwriting an existing object.
                To overwrite only a revision you have read, use
                upload_if_match().

        Returns:
            Metadata for the uploaded object.

        Raises:
            PreconditionFailed: ``if_not_exists`` is set and the object
                exists.
            InvalidArgument: An option is invalid.
            ObjectRetained: The object is retained and can't be overwritten.
            ObjectsError: The storage operation fails.
        """
        options = _upload_options(
            content_type,
            cache_control,
            content_disposition,
            metadata,
            storage_class,
            retain_until,
            if_not_exists,
        )
        attrs = await self._impl.object(name).upload(
            data, options, source=active_ctx_bytes()
        )
        return ObjectAttrs._from_native(attrs)

    async def upload_stream(
        self,
        name: str,
        data: AsyncIterable[bytes],
        *,
        content_type: str | None = None,
        cache_control: str | None = None,
        content_disposition: str | None = None,
        metadata: Mapping[str, str] | None = None,
        storage_class: StorageClass | None = None,
        retain_until: datetime | None = None,
        if_not_exists: bool = False,
    ) -> ObjectAttrs:
        """Upload an asynchronous iterable of bytes with backpressure.

        Chunks are consumed in order without buffering the whole object. Empty
        chunks are allowed. Producer exceptions and cancellation abort the
        upload; the caller owns and closes the input iterable, if necessary.
        Takes the options upload() takes and returns the stored object's
        metadata. Storage failures raise ObjectsError.
        """
        options = _upload_options(
            content_type,
            cache_control,
            content_disposition,
            metadata,
            storage_class,
            retain_until,
            if_not_exists,
        )
        return await self._upload_stream(name, data, options, "upload_stream")

    async def _upload_stream(
        self,
        name: str,
        data: AsyncIterable[bytes],
        options: _native.UploadOptions,
        method: str,
    ) -> ObjectAttrs:
        stream = self._impl.object(name).upload_stream(
            options, source=active_ctx_bytes()
        )
        try:
            async for chunk in data:
                if not isinstance(chunk, bytes):
                    raise TypeError(f"{method} chunks must be bytes")
                # Bound copies across the native boundary even if the producer
                # hands us a very large chunk. Await each write for backpressure.
                for offset in range(0, len(chunk), 65536):
                    await stream.write(chunk[offset : offset + 65536])
            return ObjectAttrs._from_native(await stream.finish())
        finally:
            await stream.close()

    async def upload_if_match(
        self,
        name: str,
        data: bytes | AsyncIterable[bytes],
        revision: Revision | ObjectAttrs,
        *,
        content_type: str | None = None,
        cache_control: str | None = None,
        content_disposition: str | None = None,
        metadata: Mapping[str, str] | None = None,
        storage_class: StorageClass | None = None,
        retain_until: datetime | None = None,
    ) -> ObjectAttrs:
        """Upload an object only if it is still ``revision``, and return metadata.

        For a read-modify-write: download the object, then write it back
        with the download's revision, only if nobody has written it since. The match compares the
        object's contents, not its attributes, so update_attrs() doesn't
        break it. On S3 rewriting the same bytes in one part keeps the
        revision, so a match still passes; on GCS every write is a new one.
        On AWS this needs read access to the bucket, which Encore grants to
        the services that call it.

        Args:
            name: The object's logical key.
            data: The bytes to store, or an asynchronous iterable of them,
                uploaded as upload_stream() uploads it.
            revision: The object's revision: a download's ``revision``, or
                the attributes attrs(), upload() or update_attrs() returned.
            content_type: The optional MIME type.
            cache_control: The Cache-Control header to serve it with.
            content_disposition: The Content-Disposition header to serve it
                with.
            metadata: Custom metadata, as for upload().
            storage_class: The object's class; the bucket's when None.
            retain_until: Keep the object until then (timezone-aware). The
                bucket must be declared with ``object_retention=True``.

        Returns:
            Metadata for the uploaded object.

        Raises:
            PreconditionFailed: The object is no longer ``revision``, or no
                longer exists.
            InvalidArgument: An option is invalid, or on GCS ``revision`` has
                no version.
            ObjectRetained: The object is retained and can't be overwritten.
            ObjectsError: The storage operation fails.
        """
        options = _upload_options(
            content_type,
            cache_control,
            content_disposition,
            metadata,
            storage_class,
            retain_until,
            if_match=_match(revision),
        )
        if isinstance(data, bytes):
            attrs = await self._impl.object(name).upload(
                data, options, source=active_ctx_bytes()
            )
            return ObjectAttrs._from_native(attrs)
        if not hasattr(data, "__aiter__"):
            raise TypeError(
                "upload_if_match takes bytes or an asynchronous iterable of "
                f"bytes, not {type(data).__name__}"
            )
        return await self._upload_stream(name, data, options, "upload_if_match")

    async def download(
        self,
        name: str,
        *,
        version: str | None = None,
        offset: int = 0,
        length: int | None = None,
        last: int | None = None,
    ) -> Download:
        """Begin a download of an object, or of a byte range of it.

        It returns once the provider has answered: with what it says of the
        object, before any of its bytes. So a missing object, or a range
        outside it, is known here. Read the bytes from what it returns,
        whole or as they arrive:

            data = await (await uploads.download("a.pdf")).read()

            d = await uploads.download("state.json")
            state = await d.read()
            # ... and later, only if nobody has written it since:
            await uploads.upload_if_match("state.json", changed, d.revision)

        Args:
            name: The object's logical key.
            version: The stored version to read, or None for the latest version.
            offset: The nonnegative, zero-based starting byte offset.
            length: The positive maximum byte count, or None to read to the end.
            last: Read the object's last so many bytes instead; all of it, if
                it is shorter. Not with ``offset`` or ``length``.

        Returns:
            The download: its revision, the object's size, and its bytes.

        Raises:
            InvalidArgument: The range is invalid or starts beyond the object.
            ObjectNotFound: The object or requested version does not exist.
            ObjectsError: The storage operation fails.
        """
        options = _download_options(version, offset, length, last)
        download = await self._impl.object(name).download(
            options, source=active_ctx_bytes()
        )
        return Download._of(download)

    async def attrs(self, name: str, *, version: str | None = None) -> ObjectAttrs:
        """Return object metadata, defaulting to the latest version.

        Args:
            name: The object's logical key.
            version: The version to inspect, or None for the latest version.

        Raises:
            ObjectNotFound: The object or requested version does not exist.
            ObjectsError: The storage operation fails.
        """
        attrs = await self._impl.object(name).attrs(
            _native.AttrsOptions(version=version), source=active_ctx_bytes()
        )
        return ObjectAttrs._from_native(attrs)

    async def exists(self, name: str, *, version: str | None = None) -> bool:
        """Return whether the object or selected version exists.

        Args:
            name: The object's logical key.
            version: The version to inspect, or None for the latest version.

        Returns:
            False if the object is missing, otherwise True.

        Raises:
            ObjectsError: A storage failure other than a missing object occurs.
        """
        return await self._impl.object(name).exists(
            _native.ExistsOptions(version=version), source=active_ctx_bytes()
        )

    async def update_attrs(
        self,
        name: str,
        *,
        content_type: str | None = None,
        cache_control: str | None = None,
        content_disposition: str | None = None,
        metadata: Mapping[str, str] | None = None,
        version: str | None = None,
        if_match: Revision | ObjectAttrs | None = None,
    ) -> ObjectAttrs:
        """Change an object's attributes and return its metadata.

        An attribute left as None stays as it is, and ``""`` clears it; a
        cleared content type is ``application/octet-stream``, as S3 keeps no
        object without one. ``metadata`` replaces the whole map, so ``{}``
        clears it. On S3 this
        writes the object again, which makes a new version in a versioned
        bucket.

        Args:
            name: The object's logical key.
            content_type: The new MIME type.
            cache_control: The new Cache-Control header.
            content_disposition: The new Content-Disposition header.
            metadata: The new custom metadata, replacing the old.
            version: The version to change; the latest when None.
            if_match: Change it only if the object is still this revision.

        Raises:
            ObjectNotFound: The object or requested version does not exist.
            PreconditionFailed: The object is no longer ``if_match``.
            InvalidArgument: An attribute is invalid.
            ObjectsError: The storage operation fails.
        """
        attrs = await self._impl.object(name).update_attrs(
            _native.UpdateAttrs(
                content_type=content_type,
                cache_control=cache_control,
                content_disposition=content_disposition,
                metadata=dict(metadata) if metadata is not None else None,
            ),
            _native.UpdateAttrsOptions(version=version, if_match=_revision(if_match)),
            source=active_ctx_bytes(),
        )
        return ObjectAttrs._from_native(attrs)

    async def extend_retention(
        self, name: str, until: datetime, *, version: str | None = None
    ) -> ObjectAttrs:
        """Keep an object until ``until`` at least, and return its metadata.

        Retention can only be extended. The bucket must be declared with
        ``object_retention=True``.

        Args:
            name: The object's logical key.
            until: The new retain-until time (timezone-aware).
            version: The version to retain; the latest when None.

        Raises:
            ObjectNotFound: The object or requested version does not exist.
            InvalidArgument: ``until`` is earlier than the object's current
                retain-until time, or the bucket has no object retention.
            ObjectsError: The storage operation fails.
        """
        attrs = await self._impl.object(name).extend_retention(
            _utc(until, "until"),
            _native.ExtendRetentionOptions(version=version),
            source=active_ctx_bytes(),
        )
        return ObjectAttrs._from_native(attrs)

    async def remove(self, name: str, *, version: str | None = None) -> None:
        """Remove an object or a selected version.

        To remove only a revision you have read, use remove_if_match().

        Args:
            name: The object's logical key.
            version: The stored version to remove, or None for the default deletion.

        Raises:
            InvalidArgument: The options are invalid.
            ObjectRetained: The object is retained and can't be removed yet.
            ObjectsError: The storage operation fails.
        """
        await self._impl.object(name).delete(
            _native.DeleteOptions(version=version), source=active_ctx_bytes()
        )

    async def remove_if_match(
        self, name: str, revision: Revision | ObjectAttrs
    ) -> None:
        """Remove an object only if it is still ``revision``.

        The match compares the object's current contents, not its
        attributes. On AWS this needs read access to the bucket, which Encore
        grants to the services that call it. R2 can't remove an object
        conditionally.

        Args:
            name: The object's logical key.
            revision: The object's revision: a download's ``revision``, or
                the attributes attrs(), upload() or update_attrs() returned.

        Raises:
            PreconditionFailed: The object is no longer ``revision``, or no
                longer exists.
            InvalidArgument: The bucket is on R2, or on GCS ``revision`` has
                no version.
            ObjectRetained: The object is retained and can't be removed yet.
            ObjectsError: The storage operation fails.
        """
        await self._impl.object(name).delete(
            _native.DeleteOptions(if_match=_match(revision)),
            source=active_ctx_bytes(),
        )

    async def list(
        self,
        *,
        prefix: str | None = None,
        limit: int | None = None,
        delimiter: str | None = None,
    ) -> AsyncGenerator[ListEntry, None]:
        """Yield object metadata matching the optional prefix and count limit.

        Consume with async for. If stopping early, close the iterator with
        aclose() or contextlib.aclosing to release it promptly.

        Args:
            prefix: The key prefix to match, or None to include all keys.
            limit: The maximum number of entries, or None for no limit. Zero
                yields no entries.
            delimiter: Group the names by the part after ``prefix`` up to the
                first delimiter, as a directory listing does: each group is
                one entry with ``is_prefix`` set. Entries stay in name order,
                and ``limit`` counts both kinds.

        Yields:
            Metadata for each matching object, and each common prefix.

        Raises:
            InvalidArgument: The limit is negative.
            ObjectsError: The storage operation fails.
        """
        if limit is not None and limit < 0:
            raise InvalidArgument("limit must be nonnegative")
        if limit == 0:
            return
        iterator = await self._impl.list(
            _native.ListOptions(prefix=prefix, limit=limit, delimiter=delimiter),
            source=active_ctx_bytes(),
        )
        try:
            while True:
                entry = await iterator.next()
                if entry is None:
                    break
                yield ListEntry(
                    entry.name,
                    entry.size,
                    entry.etag,
                    entry.is_prefix,
                    entry.last_modified,
                )
        finally:
            await iterator.mark_done()

    async def list_versions(
        self, *, prefix: str | None = None, limit: int | None = None
    ) -> AsyncGenerator[ObjectVersion, None]:
        """Yield every stored version of the objects matching ``prefix``.

        Sorted by name, then newest first. A removed object has no latest
        version. An unversioned bucket yields one latest version per object.
        Close the iterator as for list() when stopping early.

        Args:
            prefix: The key prefix to match, or None to include all keys.
            limit: The maximum number of versions, or None for no limit.

        Yields:
            Each version.

        Raises:
            InvalidArgument: The limit is negative.
            ObjectsError: The storage operation fails.
        """
        if limit is not None and limit < 0:
            raise InvalidArgument("limit must be nonnegative")
        if limit == 0:
            return
        iterator = await self._impl.list_versions(
            _native.ListOptions(prefix=prefix, limit=limit), source=active_ctx_bytes()
        )
        try:
            while True:
                v = await iterator.next()
                if v is None:
                    break
                yield ObjectVersion(
                    v.name, v.version, v.size, v.etag, v.latest, v.last_modified
                )
        finally:
            await iterator.mark_done()

    async def signed_upload_url(self, name: str, *, ttl: int = 3600) -> str:
        """Return a URL granting temporary upload access to an object.

        Anyone possessing the URL can upload without other authentication.
        An upload through it gets the provider's default storage class.

        Args:
            name: The object's logical key.
            ttl: The URL lifetime in seconds, from 1 to 604800 (seven days).
                Defaults to 3600 (one hour).

        Returns:
            The signed upload URL.

        Raises:
            InvalidArgument: The lifetime is outside the supported range.
            ObjectsError: The storage operation fails.
        """
        _validate_ttl(ttl)
        return await self._impl.object(name).signed_upload_url(
            _native.UploadUrlOptions(ttl=ttl), source=active_ctx_bytes()
        )

    async def signed_download_url(self, name: str, *, ttl: int = 3600) -> str:
        """Return a URL granting temporary download access to an object.

        Anyone possessing the URL can download without other authentication.

        Args:
            name: The object's logical key.
            ttl: The URL lifetime in seconds, from 1 to 604800 (seven days).
                Defaults to 3600 (one hour).

        Returns:
            The signed download URL.

        Raises:
            InvalidArgument: The lifetime is outside the supported range.
            ObjectsError: The storage operation fails.
        """
        _validate_ttl(ttl)
        return await self._impl.object(name).signed_download_url(
            _native.DownloadUrlOptions(ttl=ttl), source=active_ctx_bytes()
        )

    def public_url(self, name: str) -> str:
        """Return an object's public URL.

        Args:
            name: The object's logical key.

        Raises:
            ObjectsError: The bucket is private or URL construction fails.
        """
        return self._impl.object(name).public_url()


# Permissions. Each is a Protocol with the methods it grants, in the
# signatures Bucket has, so a Bucket matches every one.


class Uploader(Protocol):
    """The permission to write objects: upload and upload_stream."""

    async def upload(
        self,
        name: str,
        data: bytes,
        *,
        content_type: str | None = None,
        cache_control: str | None = None,
        content_disposition: str | None = None,
        metadata: Mapping[str, str] | None = None,
        storage_class: StorageClass | None = None,
        retain_until: datetime | None = None,
        if_not_exists: bool = False,
    ) -> ObjectAttrs:
        """See Bucket.upload."""
        ...

    async def upload_stream(
        self,
        name: str,
        data: AsyncIterable[bytes],
        *,
        content_type: str | None = None,
        cache_control: str | None = None,
        content_disposition: str | None = None,
        metadata: Mapping[str, str] | None = None,
        storage_class: StorageClass | None = None,
        retain_until: datetime | None = None,
        if_not_exists: bool = False,
    ) -> ObjectAttrs:
        """See Bucket.upload_stream."""
        ...


class SignedUploader(Protocol):
    """The permission to make signed upload URLs: signed_upload_url."""

    async def signed_upload_url(self, name: str, *, ttl: int = 3600) -> str:
        """See Bucket.signed_upload_url."""
        ...


class Downloader(Protocol):
    """The permission to read objects: download."""

    async def download(
        self,
        name: str,
        *,
        version: str | None = None,
        offset: int = 0,
        length: int | None = None,
        last: int | None = None,
    ) -> Download:
        """See Bucket.download."""
        ...


class SignedDownloader(Protocol):
    """The permission to make signed download URLs: signed_download_url."""

    async def signed_download_url(self, name: str, *, ttl: int = 3600) -> str:
        """See Bucket.signed_download_url."""
        ...


class Attrser(Protocol):
    """The permission to read objects' metadata: attrs and exists."""

    async def attrs(self, name: str, *, version: str | None = None) -> ObjectAttrs:
        """See Bucket.attrs."""
        ...

    async def exists(self, name: str, *, version: str | None = None) -> bool:
        """See Bucket.exists."""
        ...


class Lister(Protocol):
    """The permission to list objects: list and list_versions."""

    def list(
        self,
        *,
        prefix: str | None = None,
        limit: int | None = None,
        delimiter: str | None = None,
    ) -> AsyncGenerator[ListEntry, None]:
        """See Bucket.list."""
        ...

    def list_versions(
        self, *, prefix: str | None = None, limit: int | None = None
    ) -> AsyncGenerator[ObjectVersion, None]:
        """See Bucket.list_versions."""
        ...


class Remover(Protocol):
    """The permission to remove objects: remove."""

    async def remove(self, name: str, *, version: str | None = None) -> None:
        """See Bucket.remove."""
        ...


class PublicUrler(Protocol):
    """The permission to make objects' public URLs: public_url."""

    def public_url(self, name: str) -> str:
        """See Bucket.public_url."""
        ...


class AttrsUpdater(Protocol):
    """The permission to change objects' attributes and retention.

    update_attrs and extend_retention.
    """

    async def update_attrs(
        self,
        name: str,
        *,
        content_type: str | None = None,
        cache_control: str | None = None,
        content_disposition: str | None = None,
        metadata: Mapping[str, str] | None = None,
        version: str | None = None,
        if_match: Revision | ObjectAttrs | None = None,
    ) -> ObjectAttrs:
        """See Bucket.update_attrs."""
        ...

    async def extend_retention(
        self, name: str, until: datetime, *, version: str | None = None
    ) -> ObjectAttrs:
        """See Bucket.extend_retention."""
        ...


class IfMatchUploader(Protocol):
    """The permission to write an object only if unchanged: upload_if_match.

    On AWS the condition needs read access, which Encore grants with it.
    """

    async def upload_if_match(
        self,
        name: str,
        data: bytes | AsyncIterable[bytes],
        revision: Revision | ObjectAttrs,
        *,
        content_type: str | None = None,
        cache_control: str | None = None,
        content_disposition: str | None = None,
        metadata: Mapping[str, str] | None = None,
        storage_class: StorageClass | None = None,
        retain_until: datetime | None = None,
    ) -> ObjectAttrs:
        """See Bucket.upload_if_match."""
        ...


class IfMatchRemover(Protocol):
    """The permission to remove an object only if unchanged: remove_if_match.

    On AWS the condition needs read access, which Encore grants with it.
    """

    async def remove_if_match(
        self, name: str, revision: Revision | ObjectAttrs
    ) -> None:
        """See Bucket.remove_if_match."""
        ...


class ReadWriter(
    Uploader,
    SignedUploader,
    Downloader,
    SignedDownloader,
    Attrser,
    Lister,
    Remover,
    AttrsUpdater,
    IfMatchUploader,
    IfMatchRemover,
    Protocol,
):
    """Every permission but PublicUrler."""


#: The methods each permission grants a reference to a bucket. ReadWriter
#: grants its bases'.
_PERMISSIONS: dict[type, tuple[str, ...]] = {
    Uploader: ("upload", "upload_stream"),
    SignedUploader: ("signed_upload_url",),
    Downloader: ("download",),
    SignedDownloader: ("signed_download_url",),
    Attrser: ("attrs", "exists"),
    Lister: ("list", "list_versions"),
    Remover: ("remove",),
    PublicUrler: ("public_url",),
    AttrsUpdater: ("update_attrs", "extend_retention"),
    IfMatchUploader: ("upload_if_match",),
    IfMatchRemover: ("remove_if_match",),
}

#: The permission that grants each method.
_METHOD_PERMISSION: dict[str, type] = {
    method: perm for perm, methods in _PERMISSIONS.items() for method in methods
}


def _granted(perms: object) -> tuple[type, frozenset[type]]:
    """The class ``perms`` and the SDK permissions it combines.

    ``perms`` is an SDK permission, or a Protocol of the app's combining
    some: the SDK permissions among its bases, at any depth.
    """
    if not (isinstance(perms, type) and is_protocol(perms)):
        raise TypeError(
            "Bucket.ref takes a permission, such as objects.Uploader, or a "
            f"Protocol combining some, not {perms!r}"
        )
    found = frozenset(base for base in perms.__mro__ if base in _PERMISSIONS)
    if not found:
        raise TypeError(
            f"{perms.__name__} is not a permission on a bucket: pass one, such "
            "as objects.Uploader, or a Protocol that subclasses some"
        )
    return perms, found


class _BucketRef:
    """A reference to a bucket: the bucket, with only what its permissions grant."""

    __slots__ = ("_bucket", "_perms", "_granted")

    def __init__(self, bucket: Bucket, granted: tuple[type, frozenset[type]]) -> None:
        self._bucket = bucket
        self._perms, self._granted = granted

    def __getattr__(self, attr: str) -> Any:
        # Unset, as on a copy being made: not looked up through itself.
        if attr in _BucketRef.__slots__:
            raise AttributeError(attr)
        perm = _METHOD_PERMISSION.get(attr)
        if perm is not None and perm in self._granted:
            return getattr(self._bucket, attr)
        if perm is not None:
            raise AttributeError(
                f"the {self._perms.__name__} reference to bucket "
                f"{self._bucket.name!r} has no {attr}: that needs the "
                f"{perm.__name__} permission"
            )
        raise AttributeError(
            f"a reference to bucket {self._bucket.name!r} has no attribute {attr!r}"
        )

    def __dir__(self) -> list[str]:
        return sorted(m for perm in self._granted for m in _PERMISSIONS[perm])

    def __repr__(self) -> str:
        return f"<{self._perms.__name__} reference to bucket {self._bucket.name!r}>"
