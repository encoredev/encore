import {activeCtxBytes} from '../../internal/otel/index';
import * as runtime from '../../internal/runtime/mod';
import {currentScope, testMode} from '../../internal/testing/scope';
import {StringLiteral} from '../../internal/utils/constraints';
import {InvalidArgument, unwrapErr} from './error';
import {
  BucketPerms,
  Uploader,
  SignedUploader,
  Downloader,
  SignedDownloader,
  Attrser,
  Lister,
  Remover,
  PublicUrler,
  AttrsUpdater,
  IfMatchUploader,
  IfMatchRemover,
} from './refs';

/**
 * Storage tier indicating how frequently an object is accessed, used by cloud
 * providers to price storage and retrieval:
 *
 * - `standard`: frequent access; no minimum storage duration or retrieval fee.
 * - `infrequent`: accessed roughly once a month or less (GCS Nearline, S3
 *   Standard-IA); billed for at least 30 days with a per-read retrieval fee.
 * - `cold`: accessed roughly once a quarter or less (GCS Coldline, S3 Glacier
 *   Instant Retrieval; Standard-IA on Cloudflare R2); billed for at least 90
 *   days with a higher per-read retrieval fee.
 *
 * Objects in every class remain immediately readable.
 */
export type StorageClass = 'standard' | 'infrequent' | 'cold';

/**
 * Configuration options for declaring a {@link Bucket}. Values must be
 * literals so Encore can inspect them at build time.
 */
export interface BucketConfig {
  /**
   * Whether objects in the bucket are publicly accessible via CDN.
   * Defaults to `false`.
   */
  public?: boolean;

  /**
   * Whether object versioning is enabled on the bucket.
   * Defaults to `false`.
   */
  versioned?: boolean;

  /**
   * Default storage class for newly uploaded objects. Defaults to `"standard"`.
   *
   * Setting `"auto"` delegates class transitions to the provider based on
   * access patterns (GCS Autoclass, S3 Intelligent-Tiering). When `"auto"` is
   * set, individual uploads cannot override `storageClass` and lifecycle rules
   * cannot transition storage classes.
   */
  storageClass?: StorageClass | 'auto';

  /**
   * Lifecycle rules that automatically transition objects to colder storage
   * classes or delete them as they age. Providers evaluate rules
   * asynchronously (typically within a day), including for existing objects.
   */
  lifecycle?: LifecycleRule[];

  /**
   * Minimum retention period applied to every object in the bucket; objects
   * cannot be deleted or overwritten before this period elapses.
   */
  retention?: Retention;

  /**
   * Whether individual objects can specify their own `retainUntil` timestamp
   * via upload options and {@link Bucket.extendRetention}. Defaults to `false`.
   */
  objectRetention?: boolean;

  /**
   * Static string-literal tags that classify the bucket for policy checks
   * (e.g. `{data: "pci"}`). Keys and values may contain lowercase letters,
   * digits, `_`, and `-`, up to 63 characters. Keys must start with a letter
   * and cannot start with the reserved prefix `encore`. At most 32 tags.
   */
  tags?: Record<string, string>;
}

/**
 * A lifecycle rule with an optional key prefix and at least one action. Day
 * counts are whole numbers from 1 to 36500 measured from creation time (or
 * from replacement/deletion time for noncurrent version rules).
 */
export interface LifecycleRule {
  /** Restrict the rule to objects whose names start with this prefix. Defaults to all objects. */
  prefix?: string;

  /**
   * Transition objects to `infrequent` storage this many days after creation.
   * Must be at least 30.
   */
  moveToInfrequentAfterDays?: number;

  /**
   * Transition objects to `cold` storage this many days after creation. When
   * combined with `moveToInfrequentAfterDays`, must be at least 30 days later.
   */
  moveToColdAfterDays?: number;

  /**
   * Delete objects this many days after creation. In versioned buckets, the
   * object becomes a noncurrent version (just like {@link Bucket.remove}).
   */
  deleteAfterDays?: number;

  /**
   * Versioned buckets only: delete noncurrent versions this many days after
   * they were replaced or removed.
   */
  deleteNoncurrentAfterDays?: number;

  /**
   * Versioned buckets only: retain at least this many of the newest noncurrent
   * versions (deleting older noncurrent versions beyond this count when used
   * on its own).
   */
  keepNoncurrentVersions?: number;
}

/**
 * Bucket-level retention period.
 */
export interface Retention {
  /** Number of days (1 to 36500) to retain each object after creation. */
  days: number;
}

/**
 * Declares an Object Storage bucket infrastructure resource.
 */
export class Bucket
  extends BucketPerms
  implements
    Uploader,
    SignedUploader,
    Downloader,
    SignedDownloader,
    Attrser,
    Lister,
    Remover,
    PublicUrler,
    AttrsUpdater,
    IfMatchUploader,
    IfMatchRemover
{
  private readonly bucketName: string;
  /** Native runtime bucket, initialized lazily in test mode. */
  private own?: runtime.Bucket;

  /**
   * Declares a new bucket with the given name and configuration.
   */
  // eslint-disable-next-line @typescript-eslint/no-unused-vars
  constructor(name: string, cfg?: BucketConfig) {
    super();
    this.bucketName = name;
    if (!testMode) this.own = runtime.RT.bucket(name);
  }

  /** Native bucket handle (resolves to the current test's instance in test mode). @internal */
  get impl(): runtime.Bucket {
    return (
      currentScope()?.bucket(this.bucketName) ??
      (this.own ??= runtime.RT.bucket(this.bucketName))
    );
  }

  /**
   * References an existing bucket by name.
   * To declare a new bucket, use `new Bucket(...)` instead.
   */
  static named<name extends string>(name: StringLiteral<name>): Bucket {
    return new Bucket(name, {});
  }

  /**
   * Lists objects in the bucket in lexicographical order by name.
   *
   * When `delimiter` is set, keys sharing a common prefix past `options.prefix`
   * up to the delimiter are grouped into a single entry with `isPrefix: true`
   * (similar to a directory listing).
   */
  async *list(options?: ListOptions): AsyncGenerator<ListEntry> {
    const source = activeCtxBytes();
    const iter = unwrapErr(
      await this.impl.list(
        {
          prefix: options?.prefix,
          limit: options?.limit,
          delimiter: options?.delimiter,
        },
        source,
      ),
    );
    try {
      while (true) {
        const entry = iter.nextBuffered() ?? unwrapErr(await iter.next());
        if (entry === null) {
          break;
        }
        yield {
          name: entry.name,
          size: entry.size,
          etag: entry.etag,
          lastModified: toDate(entry.lastModified),
          isPrefix: entry.isPrefix,
        };
      }
    } finally {
      iter.markDone();
    }
  }

  /**
   * Lists all stored object versions in the bucket, sorted by name and then
   * newest first. Deleted objects have no `latest` version. In unversioned
   * buckets, yields one `latest` version per object.
   */
  async *listVersions(
    options?: ListVersionsOptions,
  ): AsyncGenerator<ObjectVersion> {
    const source = activeCtxBytes();
    const iter = unwrapErr(
      await this.impl.listVersions(
        {prefix: options?.prefix, limit: options?.limit},
        source,
      ),
    );
    try {
      while (true) {
        const version = iter.nextBuffered() ?? unwrapErr(await iter.next());
        if (version === null) {
          break;
        }
        yield {
          name: version.name,
          version: version.version,
          size: version.size,
          etag: version.etag,
          latest: version.latest,
          lastModified: toDate(version.lastModified),
        };
      }
    } finally {
      iter.markDone();
    }
  }

  /**
   * Returns whether the object exists in the bucket.
   * Throws an error on network failure.
   */
  async exists(name: string, options?: ExistsOptions): Promise<boolean> {
    const source = activeCtxBytes();
    const impl = this.impl.object(name);
    const res = await impl.exists(options, source);
    return unwrapErr(res);
  }

  /**
   * Returns the object's attributes.
   * Throws `ObjectNotFound` if the object does not exist.
   */
  async attrs(name: string, options?: AttrsOptions): Promise<ObjectAttrs> {
    const source = activeCtxBytes();
    const impl = this.impl.object(name);
    const res = await impl.attrs(options, source);
    return toAttrs(unwrapErr(res));
  }

  /**
   * Uploads an object to the bucket.
   */
  async upload(
    name: string,
    data: Uint8Array,
    options?: UploadOptions,
  ): Promise<ObjectAttrs> {
    return uploadChunks(
      this.impl.object(name),
      slices(data),
      uploadOptions(options),
    );
  }

  /**
   * Uploads an object from a byte stream — a Web `ReadableStream`, Node.js
   * `Readable`, or any async iterable of `Uint8Array` chunks — pulling chunks
   * as the upload consumes them.
   *
   * If the stream errors, the upload is aborted and nothing is stored.
   */
  async uploadStream(
    name: string,
    data: AsyncIterable<Uint8Array> | ReadableStream<Uint8Array>,
    options?: UploadOptions,
  ): Promise<ObjectAttrs> {
    return uploadChunks(
      this.impl.object(name),
      chunks(data, STREAM_EXPECTED),
      uploadOptions(options),
    );
  }

  /**
   * Conditionally uploads an object only if the bucket still holds `revision`
   * (returned by `download`, `attrs`, `upload`, `updateAttrs`, or `list`),
   * throwing `PreconditionFailed` if the object changed or was deleted. Throws
   * `InvalidArgument` if `revision` is missing.
   *
   * `data` may be a `Uint8Array` or a stream (as in {@link upload} and
   * {@link uploadStream}). Comparisons check object contents rather than
   * metadata, so {@link updateAttrs} does not invalidate a match. GCS matches
   * on `revision.version` (throwing `InvalidArgument` if absent), while S3 and
   * Cloudflare R2 match on `revision.etag`.
   *
   * On AWS S3, conditional writes also require read permission, which Encore
   * grants automatically to calling services.
   */
  async uploadIfMatch(
    name: string,
    data: Uint8Array | AsyncIterable<Uint8Array> | ReadableStream<Uint8Array>,
    revision: Revision,
    options?: UploadIfMatchOptions,
  ): Promise<ObjectAttrs> {
    const ifMatch = requiredRevision('uploadIfMatch', revision);
    const body =
      data instanceof Uint8Array ? slices(data) : chunks(data, BODY_EXPECTED);
    return uploadChunks(this.impl.object(name), body, {
      ...uploadOptions(options),
      preconditions: {ifMatch},
    });
  }

  /**
   * Updates the specified attributes of an object while leaving omitted
   * attributes unchanged. Pass an empty string to clear an attribute (clearing
   * `contentType` resets it to `application/octet-stream`), and pass a new
   * `metadata` object to replace the entire metadata map (`{}` clears it).
   *
   * On AWS S3, updating attributes rewrites the object, creating a new version
   * in versioned buckets and resetting the object's lifecycle age.
   */
  async updateAttrs(
    name: string,
    attrs: UpdateAttrs,
    options?: UpdateAttrsOptions,
  ): Promise<ObjectAttrs> {
    const source = activeCtxBytes();
    const impl = this.impl.object(name);
    const res = await impl.updateAttrs(
      {
        contentType: attrs.contentType,
        cacheControl: attrs.cacheControl,
        contentDisposition: attrs.contentDisposition,
        metadata: attrs.metadata,
      },
      {
        version: options?.version,
        ifMatch: toRevision(options?.preconditions?.ifMatch),
      },
      source,
    );
    return toAttrs(unwrapErr(res));
  }

  /**
   * Extends the object's retention until at least `until`. Retention can only
   * be extended — passing a time earlier than the current retention throws
   * `InvalidArgument`. Requires `objectRetention: true` on the bucket.
   */
  async extendRetention(
    name: string,
    until: Date,
    options?: ExtendRetentionOptions,
  ): Promise<ObjectAttrs> {
    const source = activeCtxBytes();
    const impl = this.impl.object(name);
    const res = await impl.extendRetention(
      until.getTime(),
      {version: options?.version},
      source,
    );
    return toAttrs(unwrapErr(res));
  }

  /**
   * Generates a pre-signed URL allowing anyone with the URL to upload to
   * `name` without additional authentication.
   *
   * Note: Pre-signed upload URLs do not enforce the bucket's configured
   * `storageClass`; uploaded objects receive the provider's default class.
   */
  async signedUploadUrl(
    name: string,
    options?: UploadUrlOptions,
  ): Promise<SignedUploadUrl> {
    const source = activeCtxBytes();
    const impl = this.impl.object(name);
    const res = await impl.signedUploadUrl(options, source);
    return unwrapErr(res);
  }

  /**
   * Generates a pre-signed URL allowing anyone with the URL to download `name`
   * without additional authentication.
   */
  async signedDownloadUrl(
    name: string,
    options?: DownloadUrlOptions,
  ): Promise<SignedDownloadUrl> {
    const source = activeCtxBytes();
    const impl = this.impl.object(name);
    const res = await impl.signedDownloadUrl(options, source);
    return unwrapErr(res);
  }

  /**
   * Starts downloading an object from the bucket. Resolves as soon as the
   * provider responds (throwing immediately if the object is missing or the
   * byte range is invalid), returning a {@link Download} with response
   * metadata and one-shot `bytes()` / `stream()` readers.
   *
   * ```ts
   * const d = await uploads.download("state.json");
   * const state = JSON.parse((await d.bytes()).toString());
   * // Write only if nobody else updated the object since we read it.
   * await uploads.uploadIfMatch("state.json", next(state), d.revision);
   * ```
   */
  async download(name: string, options?: DownloadOptions): Promise<Download> {
    const source = activeCtxBytes();
    const impl = this.impl.object(name);
    const res = await impl.download(downloadOptions(options), source);
    return new NativeDownload(unwrapErr(res));
  }

  /**
   * Removes an object from the bucket.
   * Throws an error on network failure.
   */
  async remove(name: string, options?: DeleteOptions): Promise<void> {
    const source = activeCtxBytes();
    const impl = this.impl.object(name);
    const err = await impl.delete({version: options?.version}, source);
    if (err) {
      unwrapErr(err);
    }
  }

  /**
   * Conditionally removes an object only if its latest version still matches
   * `revision` (returned by `download`, `attrs`, `upload`, `updateAttrs`, or
   * `list`), throwing `PreconditionFailed` if it changed or no longer exists.
   * Throws `InvalidArgument` if `revision` is missing.
   *
   * Comparisons check object contents rather than metadata, so
   * {@link updateAttrs} does not invalidate a match. On AWS S3, conditional
   * deletes require read permission (granted automatically by Encore).
   * Cloudflare R2 does not support conditional deletes and throws
   * `InvalidArgument`.
   */
  async removeIfMatch(name: string, revision: Revision): Promise<void> {
    const ifMatch = requiredRevision('removeIfMatch', revision);
    const source = activeCtxBytes();
    const impl = this.impl.object(name);
    const err = await impl.delete({ifMatch}, source);
    if (err) {
      unwrapErr(err);
    }
  }

  /**
   * Returns the public CDN URL for accessing the object.
   * Throws an error if the bucket is not declared with `public: true`.
   */
  publicUrl(name: string): string {
    const obj = this.impl.object(name);
    return obj.publicUrl();
  }

  ref<P extends BucketPerms>(): P {
    return this as unknown as P;
  }
}

/** Maximum chunk size passed to the native upload writer at a time. */
const CHUNK_SIZE = 64 * 1024;

const STREAM_EXPECTED =
  'uploadStream expects a ReadableStream or an async iterable of Uint8Array chunks';
const BODY_EXPECTED =
  'uploadIfMatch expects a Uint8Array, ReadableStream, or async iterable of Uint8Array chunks';

async function uploadChunks(
  obj: runtime.BucketObject,
  data: AsyncIterable<Uint8Array> | Iterable<Uint8Array>,
  options: runtime.UploadOptions | undefined,
): Promise<ObjectAttrs> {
  const source = activeCtxBytes();
  const stream = unwrapErr(obj.uploadStream(options, source));
  try {
    for await (const chunk of data) {
      if (!(chunk instanceof Uint8Array)) {
        throw new TypeError('upload data must consist of Uint8Array chunks');
      }
      for (const slice of slices(chunk)) {
        const err = await stream.write(slice);
        if (err) {
          unwrapErr(err);
        }
      }
    }
  } catch (err) {
    // Nothing is stored unless the upload is finished.
    await stream.abort();
    throw err;
  }
  return toAttrs(unwrapErr(await stream.finish()));
}

/** Yields `Buffer` views of `data`, each at most `CHUNK_SIZE` bytes. */
function* slices(data: Uint8Array): Generator<Buffer> {
  const buf = Buffer.isBuffer(data)
    ? data
    : Buffer.from(data.buffer, data.byteOffset, data.byteLength);
  for (let offset = 0; offset < buf.byteLength; offset += CHUNK_SIZE) {
    yield buf.subarray(offset, offset + CHUNK_SIZE);
  }
}

function chunks(
  data: AsyncIterable<Uint8Array> | ReadableStream<Uint8Array>,
  expected: string,
): AsyncIterable<Uint8Array> {
  if (typeof (data as ReadableStream).getReader === 'function') {
    return readStream(data as ReadableStream<Uint8Array>);
  }
  const iterable = data as AsyncIterable<Uint8Array>;
  if (typeof iterable[Symbol.asyncIterator] !== 'function') {
    throw new TypeError(expected);
  }
  return iterable;
}

async function* readStream(
  stream: ReadableStream<Uint8Array>,
): AsyncGenerator<Uint8Array> {
  const reader = stream.getReader();
  let done = false;
  try {
    while (true) {
      const res = await reader.read();
      if (res.done) {
        done = true;
        return;
      }
      yield res.value;
    }
  } finally {
    // An upload that failed doesn't need the rest of the stream.
    if (!done) {
      await reader.cancel().catch(() => {});
    }
    reader.releaseLock();
  }
}

function uploadOptions(
  options: UploadOptions | undefined,
): runtime.UploadOptions | undefined {
  return (
    options && {
      contentType: options.contentType,
      cacheControl: options.cacheControl,
      contentDisposition: options.contentDisposition,
      metadata: options.metadata,
      storageClass: options.storageClass,
      retainUntil: options.retainUntil?.getTime(),
      preconditions: options.preconditions && {
        notExists: options.preconditions.notExists,
      },
    }
  );
}

function downloadOptions(
  options: DownloadOptions | undefined,
): runtime.DownloadOptions | undefined {
  return options && {version: options.version, range: byteRange(options.range)};
}

function byteRange(
  range: ByteRange | undefined,
): runtime.ByteRange | undefined {
  if (range === undefined) {
    return undefined;
  }
  // What the types forbid, plain JavaScript can pass.
  if (range.last !== undefined) {
    if (range.offset !== undefined || range.length !== undefined) {
      throw new InvalidArgument(
        'byte range must specify either `offset` (with optional `length`) or `last`, not both',
      );
    }
    return {last: range.last};
  }
  if (typeof range.offset !== 'number') {
    throw new InvalidArgument(
      'byte range must specify either a numeric `offset` or `last`',
    );
  }
  return {offset: range.offset, length: range.length};
}

/** Wraps a native runtime download handle. */
class NativeDownload implements Download {
  readonly revision: Revision;
  readonly size: number;
  readonly contentType?: string;
  readonly lastModified?: Date;
  private read = false;

  constructor(private readonly impl: runtime.Download) {
    const info = impl.info;
    this.revision = {etag: info.etag, version: info.version};
    this.size = info.size;
    this.contentType = info.contentType;
    this.lastModified = toDate(info.lastModified);
  }

  async bytes(): Promise<Buffer> {
    this.take('bytes');
    return unwrapErr(await this.impl.bytes());
  }

  stream(): ReadableStream<Uint8Array> {
    this.take('stream');
    const impl = this.impl;
    return new ReadableStream<Uint8Array>(
      {
        async pull(controller) {
          const chunk = unwrapErr(await impl.next());
          if (chunk === null) {
            controller.close();
          } else {
            controller.enqueue(chunk);
          }
        },
        async cancel() {
          await impl.close();
        },
      },
      // Read ahead of the consumer by nothing.
      {highWaterMark: 0},
    );
  }

  /** Enforces single consumption of the download body. */
  private take(method: string): void {
    if (this.read) {
      throw new InvalidArgument(
        `${method}: download body has already been consumed`,
      );
    }
    this.read = true;
  }
}

function toRevision(rev: Revision | undefined): runtime.Revision | undefined {
  return rev && {etag: rev.etag, version: rev.version};
}

/**
 * Validates that `*IfMatch` callers supplied a revision so writes or deletes
 * cannot silently become unconditional in untyped JS.
 */
function requiredRevision(method: string, rev: Revision): runtime.Revision {
  if (rev == null || typeof rev.etag !== 'string') {
    throw new InvalidArgument(
      `${method} requires a revision (e.g. from download.revision, attrs(), upload(), or updateAttrs())`,
    );
  }
  return {etag: rev.etag, version: rev.version};
}

function toDate(millis: number | undefined): Date | undefined {
  return millis === undefined ? undefined : new Date(millis);
}

function toAttrs(attrs: runtime.ObjectAttrs): ObjectAttrs {
  return {
    name: attrs.name,
    size: attrs.size,
    version: attrs.version,
    etag: attrs.etag,
    contentType: attrs.contentType,
    cacheControl: attrs.cacheControl,
    contentDisposition: attrs.contentDisposition,
    metadata: attrs.metadata ?? {},
    lastModified: toDate(attrs.lastModified),
    storageClass: attrs.storageClass,
    retainUntil: toDate(attrs.retainUntil),
  };
}

/**
 * Options for listing objects in a bucket.
 */
export interface ListOptions {
  /**
   * Only include objects whose names start with this prefix.
   * Defaults to all objects.
   */
  prefix?: string;

  /**
   * Maximum number of entries to return (including common prefixes).
   * Unlimited when unset.
   */
  limit?: number;

  /**
   * Delimiter (typically `"/"`) used to group object names past `prefix` into
   * single common-prefix entries.
   */
  delimiter?: string;
}

/**
 * Options for listing object versions in a bucket.
 */
export interface ListVersionsOptions {
  /**
   * Only include objects whose names start with this prefix.
   * Defaults to all objects.
   */
  prefix?: string;

  /** Maximum number of versions to return. Unlimited when unset. */
  limit?: number;
}

/**
 * Options for retrieving an object's attributes.
 */
export interface AttrsOptions {
  /**
   * Object version to inspect. Defaults to the latest version.
   * Ignored if bucket versioning is disabled.
   */
  version?: string;
}

/**
 * Options for checking whether an object exists.
 */
export interface ExistsOptions {
  /**
   * Object version to check. Defaults to the latest version.
   * Ignored if bucket versioning is disabled.
   */
  version?: string;
}

/**
 * Options for deleting an object from a bucket.
 */
export interface DeleteOptions {
  /**
   * Object version to delete. Defaults to the latest version.
   * Ignored if bucket versioning is disabled.
   */
  version?: string;
}

/**
 * A contiguous byte range within an object: either `length` bytes starting at
 * `offset`, or the final `last` bytes of the object.
 */
export type ByteRange =
  | {
      /** Zero-based index of the first byte to read. */
      offset: number;

      /**
       * Number of bytes to read. Reads through the end of the object when
       * omitted.
       */
      length?: number;

      last?: never;
    }
  | {
      /**
       * Read the final `last` bytes of the object (or the entire object if it
       * is shorter). Check {@link Download.size} for the object's full length.
       */
      last: number;

      offset?: never;
      length?: never;
    };

/**
 * Options for downloading an object from a bucket.
 */
export interface DownloadOptions {
  /**
   * Object version to download. Defaults to the latest version.
   * Ignored if bucket versioning is disabled.
   */
  version?: string;

  /**
   * Optional byte range to download instead of the full object. The body
   * contains only the requested slice while {@link Download.size} still
   * reports the full object size.
   *
   * Throws `InvalidArgument` if the range is empty or starts past the end of
   * the object.
   */
  range?: ByteRange;
}

/**
 * An in-progress download returned by {@link Bucket.download}, exposing basic
 * response metadata and one-shot body readers (`bytes()` or `stream()`).
 *
 * Includes only the metadata providers send alongside download responses (use
 * {@link Bucket.attrs} for full metadata). An unread download holds its
 * connection open until garbage collected; call `await d.stream().cancel()` to
 * release it early.
 */
export interface Download {
  /**
   * Revision of the downloaded contents. Pass to {@link Bucket.uploadIfMatch}
   * or {@link Bucket.removeIfMatch} for optimistic concurrency control.
   */
  readonly revision: Revision;
  /** Full object size in bytes, even when downloading a byte range. */
  readonly size: number;
  readonly contentType?: string;
  /** Last modification timestamp, if reported by the provider. */
  readonly lastModified?: Date;

  /**
   * Buffers and returns the entire download body. Throws `InvalidArgument` if
   * the body has already been consumed.
   */
  bytes(): Promise<Buffer>;

  /**
   * Streams the download body as a Web `ReadableStream`. Canceling the stream
   * aborts the download. Throws `InvalidArgument` if the body has already been
   * consumed.
   *
   * In Node.js, use `Readable.fromWeb` to convert this into a Node stream.
   */
  stream(): ReadableStream<Uint8Array>;
}

/**
 * Identifies a specific content revision of an object for conditional
 * operations (`uploadIfMatch`, `removeIfMatch`, and `updateAttrs` `ifMatch`).
 * Both {@link ObjectAttrs} and {@link Download.revision} satisfy `Revision`.
 */
export interface Revision {
  etag: string;
  version?: string;
}

/**
 * Preconditions for an upload.
 */
export interface Preconditions {
  /**
   * Only write the object if it does not already exist; throws
   * `PreconditionFailed` otherwise.
   */
  notExists?: boolean;
}

/**
 * Attributes of an object stored in a bucket.
 */
export interface ObjectAttrs {
  name: string;
  size: number;
  /** Object version identifier, if bucket versioning is enabled. */
  version?: string;
  etag: string;
  contentType?: string;
  cacheControl?: string;
  contentDisposition?: string;
  /** Custom metadata map (empty object if none). */
  metadata: Record<string, string>;
  /** Timestamp when this object version was written. */
  lastModified?: Date;
  /**
   * Object storage class (`"auto"` for buckets with `storageClass: "auto"`,
   * or `undefined` if a provider-specific class was set outside Encore).
   */
  storageClass?: StorageClass | 'auto';
  /** Per-object retain-until timestamp, if set. */
  retainUntil?: Date;
}

/**
 * A single entry yielded by {@link Bucket.list}.
 */
export interface ListEntry {
  /** Object key, or common prefix ending with the delimiter. */
  name: string;
  size: number;
  etag: string;
  /** Timestamp when the object was written (unset for common prefixes). */
  lastModified?: Date;
  /**
   * `true` when this entry represents a common prefix grouped by a delimiter
   * (with `size: 0` and empty `etag`), rather than an object.
   */
  isPrefix: boolean;
}

/**
 * A single stored object version yielded by {@link Bucket.listVersions}.
 */
export interface ObjectVersion {
  name: string;
  version?: string;
  size: number;
  etag: string;
  /** Whether this is the object's current (latest) version. */
  latest: boolean;
  lastModified?: Date;
}

/**
 * Options for uploading an object to a bucket.
 */
export interface UploadOptions {
  contentType?: string;

  /** `Cache-Control` header returned when downloading the object. */
  cacheControl?: string;

  /** `Content-Disposition` header returned when downloading the object. */
  contentDisposition?: string;

  /**
   * Custom key-value metadata. Keys must match `[a-z0-9][a-z0-9_-]*` and
   * values must be printable ASCII. Total size is limited to 8 KiB on GCS and
   * 2 KiB on S3.
   */
  metadata?: Record<string, string>;

  /** Object storage class. Defaults to the bucket's configured storage class. */
  storageClass?: StorageClass;

  /**
   * Prevents the object from being deleted or overwritten until this time.
   * Requires `objectRetention: true` on the bucket.
   */
  retainUntil?: Date;

  preconditions?: Preconditions;
}

/**
 * Options for {@link Bucket.uploadIfMatch} (all {@link UploadOptions} except
 * `preconditions`).
 */
export type UploadIfMatchOptions = Omit<UploadOptions, 'preconditions'>;

/**
 * Attributes to update via {@link Bucket.updateAttrs}. Omitted fields remain
 * unchanged; an empty string clears a field (clearing `contentType` resets it
 * to `application/octet-stream`). `metadata` replaces the entire map (`{}`
 * clears it).
 */
export interface UpdateAttrs {
  contentType?: string;
  cacheControl?: string;
  contentDisposition?: string;
  metadata?: Record<string, string>;
}

/**
 * Options for updating an object's attributes.
 */
export interface UpdateAttrsOptions {
  /** Object version to update. Defaults to the latest version. */
  version?: string;

  preconditions?: {
    /**
     * Only update the object if it still matches this revision; throws
     * `PreconditionFailed` otherwise.
     */
    ifMatch?: Revision;
  };
}

/**
 * Options for extending an object's retention.
 */
export interface ExtendRetentionOptions {
  /** Object version to retain. Defaults to the latest version. */
  version?: string;
}

/**
 * Options for generating a signed upload URL.
 */
export interface UploadUrlOptions {
  /**
   * URL lifetime in seconds from creation (maximum 7 days; defaults to 1 hour).
   */
  ttl?: number;
}

/**
 * A signed URL that allows uploading an object without additional auth.
 */
export interface SignedUploadUrl {
  url: string;
}

/**
 * Options for generating a signed download URL.
 */
export interface DownloadUrlOptions {
  /**
   * URL lifetime in seconds from creation (maximum 7 days; defaults to 1 hour).
   */
  ttl?: number;
}

/**
 * A signed URL that allows downloading an object without additional auth.
 */
export interface SignedDownloadUrl {
  url: string;
}
