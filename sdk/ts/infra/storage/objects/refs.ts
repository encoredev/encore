import type {
  AttrsOptions,
  DeleteOptions,
  Download,
  DownloadOptions,
  DownloadUrlOptions,
  ExistsOptions,
  ExtendRetentionOptions,
  ListEntry,
  ListOptions,
  ListVersionsOptions,
  ObjectAttrs,
  ObjectVersion,
  Revision,
  SignedDownloadUrl,
  SignedUploadUrl,
  UpdateAttrs,
  UpdateAttrsOptions,
  UploadIfMatchOptions,
  UploadOptions,
  UploadUrlOptions,
} from './bucket';

export abstract class BucketPerms {
  private bucketPerms(): void {}
}

export abstract class Uploader extends BucketPerms {
  abstract upload(
    name: string,
    data: Uint8Array,
    options?: UploadOptions,
  ): Promise<ObjectAttrs>;
  abstract uploadStream(
    name: string,
    data: AsyncIterable<Uint8Array> | ReadableStream<Uint8Array>,
    options?: UploadOptions,
  ): Promise<ObjectAttrs>;
}

export abstract class SignedUploader extends BucketPerms {
  abstract signedUploadUrl(
    name: string,
    options?: UploadUrlOptions,
  ): Promise<SignedUploadUrl>;
}

export abstract class Downloader extends BucketPerms {
  abstract download(name: string, options?: DownloadOptions): Promise<Download>;
}

export abstract class SignedDownloader extends BucketPerms {
  abstract signedDownloadUrl(
    name: string,
    options?: DownloadUrlOptions,
  ): Promise<SignedDownloadUrl>;
}

export abstract class Attrser extends BucketPerms {
  abstract attrs(name: string, options?: AttrsOptions): Promise<ObjectAttrs>;
  abstract exists(name: string, options?: ExistsOptions): Promise<boolean>;
}

export abstract class Lister extends BucketPerms {
  abstract list(options?: ListOptions): AsyncGenerator<ListEntry>;
  abstract listVersions(
    options?: ListVersionsOptions,
  ): AsyncGenerator<ObjectVersion>;
}

export abstract class Remover extends BucketPerms {
  abstract remove(name: string, options?: DeleteOptions): Promise<void>;
}

export abstract class PublicUrler extends BucketPerms {
  abstract publicUrl(name: string): string;
}

export abstract class AttrsUpdater extends BucketPerms {
  abstract updateAttrs(
    name: string,
    attrs: UpdateAttrs,
    options?: UpdateAttrsOptions,
  ): Promise<ObjectAttrs>;
  abstract extendRetention(
    name: string,
    until: Date,
    options?: ExtendRetentionOptions,
  ): Promise<ObjectAttrs>;
}

export abstract class IfMatchUploader extends BucketPerms {
  abstract uploadIfMatch(
    name: string,
    data: Uint8Array | AsyncIterable<Uint8Array> | ReadableStream<Uint8Array>,
    revision: Revision,
    options?: UploadIfMatchOptions,
  ): Promise<ObjectAttrs>;
}

export abstract class IfMatchRemover extends BucketPerms {
  abstract removeIfMatch(name: string, revision: Revision): Promise<void>;
}

export type ReadWriter = Uploader &
  SignedUploader &
  Downloader &
  SignedDownloader &
  Attrser &
  Lister &
  Remover &
  AttrsUpdater &
  IfMatchUploader &
  IfMatchRemover;
