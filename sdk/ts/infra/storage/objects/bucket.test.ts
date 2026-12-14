import {beforeEach, expect, mock, test} from 'bun:test';
import type {
  AttrsUpdater,
  IfMatchRemover,
  IfMatchUploader,
  Lister,
  ReadWriter,
  Uploader,
} from './refs';

enum ObjectErrorKind {
  NotFound,
  PreconditionFailed,
  InvalidArgument,
  Other,
  Internal,
  Retained,
}

class TypedObjectError {
  constructor(
    readonly kind: ObjectErrorKind,
    readonly message: string,
  ) {}
}

const nativeAttrs = {
  name: 'a.txt',
  size: 3,
  version: '7',
  etag: 'etag-7',
  contentType: 'text/plain',
  metadata: {owner: '42'},
  lastModified: 1_730_000_000_000,
  storageClass: 'infrequent',
};

// The native upload stream: records what is written to it.
const written: Buffer[] = [];
const write = mock(async (chunk: Buffer): Promise<unknown> => {
  written.push(Buffer.from(chunk));
  return null;
});
const finish = mock(async (): Promise<unknown> => nativeAttrs);
const abort = mock(async () => {});
const uploadStream = mock((_options: unknown, _source: unknown): unknown => ({
  write,
  finish,
  abort,
}));

// The native download: says `nativeInfo` of the object, and hands out
// `chunks` in turn, or all at once.
const nativeInfo = {
  etag: 'etag-7',
  version: '7',
  size: 10,
  contentType: 'text/plain',
  lastModified: 1_730_000_000_000,
};
let chunks: unknown[] = [];
const next = mock(async () => chunks.shift() ?? null);
const close = mock(async () => {});
const bytes = mock(async (): Promise<unknown> => {
  const all = Buffer.concat(chunks as Buffer[]);
  chunks = [];
  return all;
});
const download = mock(
  async (_options: unknown, _source: unknown): Promise<unknown> => ({
    info: nativeInfo,
    bytes,
    next,
    close,
  }),
);

const updateAttrs = mock(
  async (_attrs: unknown, _options: unknown, _source: unknown) => nativeAttrs,
);
const extendRetention = mock(
  async (_until: unknown, _options: unknown, _source: unknown) => nativeAttrs,
);
const remove = mock(
  async (_options: unknown, _source: unknown): Promise<unknown> => null,
);
const attrs = mock(
  async (_options: unknown, _source: unknown): Promise<unknown> => nativeAttrs,
);

// Each native object knows its bucket and name, so tests can tell them apart.
function nativeObject(bucket: string, name: string) {
  return {
    bucket,
    name,
    uploadStream,
    download,
    updateAttrs,
    extendRetention,
    delete: remove,
    attrs,
  };
}

const markDone = mock(() => {});
let entries: unknown[] = [];
const nextPage = mock(async () => entries.shift() ?? null);
async function listing(_options: unknown, _source: unknown) {
  let loaded = false;
  return {
    nextBuffered: () => (loaded ? (entries.shift() ?? null) : null),
    next: () => {
      loaded = true;
      return nextPage();
    },
    markDone,
  };
}
const list = mock(listing);
const listVersions = mock(listing);

mock.module('../../internal/runtime/mod', () => ({
  RT: {
    bucket: (bucket: string) => ({
      object: (name: string) => nativeObject(bucket, name),
      list,
      listVersions,
    }),
  },
  TypedObjectError,
  ObjectErrorKind,
}));
mock.module('../../internal/otel/index', () => ({
  activeCtxBytes: () => undefined,
}));

const {Bucket} = await import('./bucket');
const {
  ObjectsError,
  ObjectNotFound,
  PreconditionFailed,
  InvalidArgument,
  ObjectRetained,
} = await import('./error');

beforeEach(() => {
  written.length = 0;
  chunks = [];
  entries = [];
  for (const m of [
    write,
    finish,
    abort,
    uploadStream,
    next,
    close,
    bytes,
    download,
    updateAttrs,
    extendRetention,
    remove,
    attrs,
    nextPage,
    markDone,
    list,
    listVersions,
  ]) {
    m.mockClear();
  }
  write.mockImplementation(async chunk => {
    written.push(Buffer.from(chunk));
    return null;
  });
  finish.mockImplementation(async () => nativeAttrs);
});

const expectedAttrs = {
  name: 'a.txt',
  size: 3,
  version: '7',
  etag: 'etag-7',
  contentType: 'text/plain',
  metadata: {owner: '42'},
  lastModified: new Date(1_730_000_000_000),
  storageClass: 'infrequent',
};

test('upload options cross to the runtime with dates as milliseconds', async () => {
  const bucket = new Bucket('uploads');
  const res = await bucket.upload('a.txt', Buffer.from('abc'), {
    contentType: 'text/plain',
    cacheControl: 'no-store',
    contentDisposition: 'attachment',
    metadata: {owner: '43'},
    storageClass: 'cold',
    retainUntil: new Date(1_000),
    preconditions: {notExists: true},
  });
  expect(res).toEqual(expectedAttrs);
  expect(uploadStream.mock.lastCall).toEqual([
    {
      contentType: 'text/plain',
      cacheControl: 'no-store',
      contentDisposition: 'attachment',
      metadata: {owner: '43'},
      storageClass: 'cold',
      retainUntil: 1_000,
      preconditions: {notExists: true},
    },
    undefined,
  ]);
  expect(Buffer.concat(written).toString()).toBe('abc');
  expect(finish).toHaveBeenCalledTimes(1);
  expect(abort).not.toHaveBeenCalled();
});

test('uploadIfMatch takes bytes or a stream and passes the revision stripped', async () => {
  const bucket = new Bucket('uploads');
  const previous = await bucket.attrs('a.txt');
  expect(previous).toEqual(expectedAttrs);

  const res = await bucket.uploadIfMatch(
    'a.txt',
    Buffer.from('abc'),
    previous,
    {contentType: 'text/plain'},
  );
  expect(res).toEqual(expectedAttrs);
  expect(uploadStream.mock.lastCall?.[0]).toEqual({
    contentType: 'text/plain',
    cacheControl: undefined,
    contentDisposition: undefined,
    metadata: undefined,
    storageClass: undefined,
    retainUntil: undefined,
    preconditions: {ifMatch: {etag: 'etag-7', version: '7'}},
  });
  expect(Buffer.concat(written).toString()).toBe('abc');

  // A stream, with no options; preconditions passed anyway don't reach the
  // runtime.
  written.length = 0;
  async function* gen() {
    yield Buffer.from('d');
    yield Buffer.from('e');
  }
  await bucket.uploadIfMatch('b', gen(), {etag: 'e'}, {
    preconditions: {notExists: true},
  } as never);
  expect(uploadStream.mock.lastCall?.[0]).toEqual({
    preconditions: {ifMatch: {etag: 'e', version: undefined}},
  });
  expect(Buffer.concat(written).toString()).toBe('de');

  await expect(
    bucket.uploadIfMatch('c', 'text' as never, previous),
  ).rejects.toThrow(TypeError);
});

test('the IfMatch methods refuse a missing revision instead of going unconditional', async () => {
  const bucket = new Bucket('uploads');
  uploadStream.mockClear();
  remove.mockClear();
  for (const missing of [undefined, null, {}]) {
    await expect(
      bucket.uploadIfMatch('a', Buffer.from('x'), missing as never),
    ).rejects.toThrow(InvalidArgument);
    await expect(bucket.removeIfMatch('a', missing as never)).rejects.toThrow(
      InvalidArgument,
    );
  }
  expect(uploadStream).not.toHaveBeenCalled();
  expect(remove).not.toHaveBeenCalled();
});

test('upload hands a buffer over in slices of at most 64 KiB', async () => {
  const bucket = new Bucket('uploads');
  const data = new Uint8Array(150 * 1024).map((_, i) => i % 251);
  await bucket.upload('big', data);
  expect(write.mock.calls.map(([chunk]) => chunk.byteLength)).toEqual([
    64 * 1024,
    64 * 1024,
    22 * 1024,
  ]);
  expect(Buffer.concat(written).equals(Buffer.from(data))).toBe(true);
  // An empty object is one finished upload with nothing written.
  write.mockClear();
  await bucket.upload('empty', new Uint8Array());
  expect(write).not.toHaveBeenCalled();
  expect(finish).toHaveBeenCalledTimes(2);
});

test('uploadStream reads web streams and async iterables', async () => {
  const bucket = new Bucket('uploads');
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(new TextEncoder().encode('hello '));
      controller.enqueue(new Uint8Array(70 * 1024));
      controller.close();
    },
  });
  await bucket.uploadStream('a', stream, {contentType: 'text/plain'});
  expect(write.mock.calls.map(([chunk]) => chunk.byteLength)).toEqual([
    6,
    64 * 1024,
    6 * 1024,
  ]);

  write.mockClear();
  async function* gen() {
    yield Buffer.from('a');
    yield Buffer.from('b');
  }
  await bucket.uploadStream('b', gen());
  expect(write).toHaveBeenCalledTimes(2);
  expect(finish).toHaveBeenCalledTimes(2);
});

test('a failing stream aborts the upload', async () => {
  const bucket = new Bucket('uploads');
  async function* failing() {
    yield Buffer.from('partial');
    throw new Error('connection reset');
  }
  await expect(bucket.uploadStream('a', failing())).rejects.toThrow(
    'connection reset',
  );
  expect(abort).toHaveBeenCalledTimes(1);
  expect(finish).not.toHaveBeenCalled();

  const erroring = new ReadableStream<Uint8Array>({
    pull(controller) {
      controller.error(new Error('stream broke'));
    },
  });
  await expect(bucket.uploadStream('b', erroring)).rejects.toThrow(
    'stream broke',
  );
  expect(abort).toHaveBeenCalledTimes(2);
  expect(finish).not.toHaveBeenCalled();

  // A chunk that isn't bytes fails the same way.
  async function* strings() {
    yield 'text' as unknown as Uint8Array;
  }
  await expect(bucket.uploadStream('c', strings())).rejects.toThrow(TypeError);
  expect(abort).toHaveBeenCalledTimes(3);
});

test('an upload the provider refuses cancels the source stream', async () => {
  write.mockImplementation(
    async () =>
      new TypedObjectError(
        ObjectErrorKind.PreconditionFailed,
        'precondition failed',
      ),
  );
  const cancel = mock((_reason: unknown) => {});
  const stream = new ReadableStream<Uint8Array>({
    pull(controller) {
      controller.enqueue(new Uint8Array(1));
    },
    cancel,
  });
  const bucket = new Bucket('uploads');
  await expect(
    bucket.uploadStream('a', stream, {preconditions: {notExists: true}}),
  ).rejects.toBeInstanceOf(PreconditionFailed);
  expect(cancel).toHaveBeenCalledTimes(1);
  expect(abort).toHaveBeenCalledTimes(1);
  expect(finish).not.toHaveBeenCalled();
});

test('download says what the provider said of the object, and reads it whole', async () => {
  const bucket = new Bucket('uploads');
  chunks = [Buffer.from('0123'), Buffer.from('456789')];
  const d = await bucket.download('a.txt', {version: '7'});
  expect(download.mock.lastCall).toEqual([
    {version: '7', range: undefined},
    undefined,
  ]);
  expect(d.revision).toEqual({etag: 'etag-7', version: '7'});
  expect(d.size).toBe(10);
  expect(d.contentType).toBe('text/plain');
  expect(d.lastModified).toEqual(new Date(1_730_000_000_000));
  // Nothing of the contents is read before the caller reads.
  expect(bytes).not.toHaveBeenCalled();
  expect(next).not.toHaveBeenCalled();

  expect((await d.bytes()).toString()).toBe('0123456789');
  // Read once: the bytes are not kept.
  await expect(d.bytes()).rejects.toBeInstanceOf(InvalidArgument);
  expect(() => d.stream()).toThrow(InvalidArgument);
  expect(bytes).toHaveBeenCalledTimes(1);
});

test("a download's revision is what uploadIfMatch and removeIfMatch take, and a stale one is refused", async () => {
  const bucket = new Bucket('uploads');
  chunks = [Buffer.from('{"n":1}')];
  const d = await bucket.download('state.json');
  const state = JSON.parse((await d.bytes()).toString());

  await bucket.uploadIfMatch(
    'state.json',
    Buffer.from(JSON.stringify({n: state.n + 1})),
    d.revision,
  );
  expect(uploadStream.mock.lastCall?.[0]).toMatchObject({
    preconditions: {ifMatch: {etag: 'etag-7', version: '7'}},
  });
  expect(Buffer.concat(written).toString()).toBe('{"n":2}');

  // The object has changed since: the provider refuses the revision.
  finish.mockImplementationOnce(
    async () =>
      new TypedObjectError(ObjectErrorKind.PreconditionFailed, 'changed'),
  );
  await expect(
    bucket.uploadIfMatch('state.json', Buffer.from('late'), d.revision),
  ).rejects.toBeInstanceOf(PreconditionFailed);

  await bucket.removeIfMatch('state.json', d.revision);
  expect(remove.mock.lastCall?.[0]).toEqual({
    ifMatch: {etag: 'etag-7', version: '7'},
  });
  remove.mockImplementationOnce(
    async () =>
      new TypedObjectError(ObjectErrorKind.PreconditionFailed, 'changed'),
  );
  await expect(
    bucket.removeIfMatch('state.json', d.revision),
  ).rejects.toBeInstanceOf(PreconditionFailed);
});

test("a range is an offset and a length, or the last bytes, and the size is the whole object's", async () => {
  const bucket = new Bucket('uploads');
  const ranges = [
    [
      {offset: 1, length: 5},
      {offset: 1, length: 5},
    ],
    [{offset: 1024}, {offset: 1024, length: undefined}],
    [{last: 4}, {last: 4}],
  ] as const;
  for (const [range, native] of ranges) {
    chunks = [Buffer.from('6789')];
    const d = await bucket.download('a', {range});
    expect(download.mock.lastCall?.[0]).toEqual({
      version: undefined,
      range: native,
    });
    // The contents are the range's; the size is the object's.
    expect((await d.bytes()).length).toBe(4);
    expect(d.size).toBe(10);
  }

  // Neither, or both, is no range. Plain JavaScript can pass them.
  for (const range of [{}, {length: 4}, {offset: 0, last: 4}]) {
    await expect(
      bucket.download('a', {range: range as never}),
    ).rejects.toBeInstanceOf(InvalidArgument);
  }
  expect(download).toHaveBeenCalledTimes(ranges.length);
});

test('stream yields the native chunks and cancelling it closes the native download', async () => {
  const bucket = new Bucket('uploads');
  chunks = [Buffer.from('one'), Buffer.from('two')];
  const d = await bucket.download('a');
  const body = d.stream();
  // Nothing is read before the consumer reads.
  expect(next).not.toHaveBeenCalled();
  const reader = body.getReader();
  expect(Buffer.from((await reader.read()).value!).toString()).toBe('one');
  await reader.cancel();
  expect(close).toHaveBeenCalledTimes(1);
  // Read once, whichever way.
  expect(() => d.stream()).toThrow(InvalidArgument);
  await expect(d.bytes()).rejects.toBeInstanceOf(InvalidArgument);

  chunks = [Buffer.from('all')];
  const whole = (await bucket.download('b')).stream();
  expect(await new Response(whole).text()).toBe('all');
  expect(bytes).not.toHaveBeenCalled();
});

test('download throws for a missing object before any bytes, and its contents error mid-way', async () => {
  const bucket = new Bucket('uploads');
  download.mockImplementationOnce(
    async () => new TypedObjectError(ObjectErrorKind.NotFound, 'not found'),
  );
  await expect(bucket.download('missing')).rejects.toBeInstanceOf(
    ObjectNotFound,
  );

  chunks = [
    Buffer.from('x'),
    new TypedObjectError(ObjectErrorKind.Other, 'connection reset'),
  ];
  const reader = (await bucket.download('a')).stream().getReader();
  await reader.read();
  const err = await reader.read().catch((e: unknown) => e);
  expect(err).toBeInstanceOf(ObjectsError);
  expect((err as Error).message).toBe('connection reset');

  bytes.mockImplementationOnce(
    async () => new TypedObjectError(ObjectErrorKind.Other, 'connection reset'),
  );
  const whole = await bucket.download('a');
  await expect(whole.bytes()).rejects.toThrow('connection reset');
});

test('errors unwrap to their classes', async () => {
  const bucket = new Bucket('uploads');
  const cases = [
    [ObjectErrorKind.NotFound, ObjectNotFound, 'ObjectNotFound'],
    [
      ObjectErrorKind.PreconditionFailed,
      PreconditionFailed,
      'PreconditionFailed',
    ],
    [ObjectErrorKind.InvalidArgument, InvalidArgument, 'InvalidArgument'],
    [ObjectErrorKind.Retained, ObjectRetained, 'ObjectRetained'],
    [ObjectErrorKind.Other, ObjectsError, 'ObjectsError'],
    [ObjectErrorKind.Internal, ObjectsError, 'ObjectsError'],
  ] as const;
  for (const [kind, cls, name] of cases) {
    remove.mockImplementationOnce(
      async () => new TypedObjectError(kind, `message ${kind}`),
    );
    const err = await bucket.remove('a').catch((e: unknown) => e);
    expect(err).toBeInstanceOf(cls);
    expect(err).toBeInstanceOf(ObjectsError);
    expect((err as Error).name).toBe(name);
    expect((err as Error).message).toBe(`message ${kind}`);
  }
});

test('updateAttrs, extendRetention and remove map their options', async () => {
  const bucket = new Bucket('uploads');
  const seen = {etag: 'e', version: '1', name: 'x'};
  await bucket.updateAttrs(
    'a',
    {cacheControl: '', metadata: {}},
    {preconditions: {ifMatch: seen}},
  );
  expect(updateAttrs.mock.lastCall?.slice(0, 2)).toEqual([
    {
      contentType: undefined,
      cacheControl: '',
      contentDisposition: undefined,
      metadata: {},
    },
    {version: undefined, ifMatch: {etag: 'e', version: '1'}},
  ]);

  const attrs = await bucket.extendRetention('a', new Date(5_000), {
    version: '2',
  });
  expect(attrs.lastModified).toBeInstanceOf(Date);
  expect(extendRetention.mock.lastCall?.slice(0, 2)).toEqual([
    5_000,
    {version: '2'},
  ]);

  await bucket.remove('a', {version: '3'});
  expect(remove.mock.lastCall?.[0]).toEqual({version: '3'});

  await bucket.removeIfMatch('a', seen);
  expect(remove.mock.lastCall?.[0]).toEqual({
    ifMatch: {etag: 'e', version: '1'},
  });
});

test('list passes the delimiter and lets go of the native iterator when the loop ends early', async () => {
  const bucket = new Bucket('uploads');
  entries = [
    {name: 'users/1/', size: 0, etag: '', isPrefix: true},
    {name: 'users/a.txt', size: 1, etag: 'e', isPrefix: false},
  ];
  for await (const entry of bucket.list({prefix: 'users/', delimiter: '/'})) {
    expect(entry.isPrefix).toBe(true);
    break;
  }
  expect(list.mock.lastCall?.[0]).toEqual({
    prefix: 'users/',
    limit: undefined,
    delimiter: '/',
  });
  expect(markDone).toHaveBeenCalledTimes(1);
});

test('list says when each object was written, and a prefix has no time', async () => {
  const bucket = new Bucket('uploads');
  entries = [
    {name: 'users/1/', size: 0, etag: '', isPrefix: true},
    {
      name: 'users/a.txt',
      size: 1,
      etag: 'e',
      lastModified: 1_730_000_000_000,
      isPrefix: false,
    },
  ];
  const listed = [];
  for await (const entry of bucket.list({prefix: 'users/', delimiter: '/'})) {
    listed.push(entry);
  }
  // One asynchronous read for the page and one for exhaustion.
  expect(nextPage).toHaveBeenCalledTimes(2);
  expect(listed).toEqual([
    {
      name: 'users/1/',
      size: 0,
      etag: '',
      lastModified: undefined,
      isPrefix: true,
    },
    {
      name: 'users/a.txt',
      size: 1,
      etag: 'e',
      lastModified: new Date(1_730_000_000_000),
      isPrefix: false,
    },
  ]);
});

test('listVersions yields versions with dates', async () => {
  const bucket = new Bucket('uploads');
  entries = [
    {
      name: 'a',
      version: '2',
      size: 1,
      etag: 'e2',
      latest: true,
      lastModified: 2_000,
    },
    {name: 'a', version: '1', size: 1, etag: 'e1', latest: false},
  ];
  const versions = [];
  for await (const v of bucket.listVersions({prefix: 'a', limit: 10})) {
    versions.push(v);
  }
  expect(listVersions.mock.lastCall?.[0]).toEqual({prefix: 'a', limit: 10});
  expect(nextPage).toHaveBeenCalledTimes(2);
  expect(versions).toEqual([
    {
      name: 'a',
      version: '2',
      size: 1,
      etag: 'e2',
      latest: true,
      lastModified: new Date(2_000),
    },
    {
      name: 'a',
      version: '1',
      size: 1,
      etag: 'e1',
      latest: false,
      lastModified: undefined,
    },
  ]);
  expect(markDone).toHaveBeenCalledTimes(1);

  listVersions.mockImplementationOnce(
    async () =>
      new TypedObjectError(
        ObjectErrorKind.InvalidArgument,
        'invalid argument: listing versions takes no delimiter',
      ) as never,
  );
  await expect(bucket.listVersions().next()).rejects.toBeInstanceOf(
    InvalidArgument,
  );
});

// Compile-only: `tsc` checks what each reference allows. Never called.
function _refTyping(bucket: InstanceType<typeof Bucket>) {
  const rev = {etag: 'e', version: '1'};

  const uploader = bucket.ref<Uploader>();
  void uploader.uploadStream('a', new ReadableStream<Uint8Array>());
  // @ts-expect-error an Uploader can't download
  void uploader.download('a');

  const updater = bucket.ref<AttrsUpdater>();
  void updater.updateAttrs('a', {cacheControl: 'no-store'});
  void updater.extendRetention('a', new Date());
  // @ts-expect-error an AttrsUpdater can't remove
  void updater.remove('a');

  const lister = bucket.ref<Lister>();
  void lister.listVersions({prefix: 'a'});
  // @ts-expect-error listing versions takes no delimiter
  void lister.listVersions({delimiter: '/'});

  const ifMatchUploader = bucket.ref<IfMatchUploader>();
  void ifMatchUploader.uploadIfMatch('a', Buffer.from(''), {etag: 'e'});
  // @ts-expect-error an IfMatchUploader can't upload unconditionally
  void ifMatchUploader.upload('a', Buffer.from(''));

  const ifMatchRemover = bucket.ref<IfMatchRemover>();
  void ifMatchRemover.removeIfMatch('a', {etag: 'e'});
  // @ts-expect-error an IfMatchRemover can't remove unconditionally
  void ifMatchRemover.remove('a');

  const rw = bucket.ref<ReadWriter>();
  void rw.updateAttrs('a', {});
  void rw.download('a').then(d => [d.revision, d.size, d.stream()]);
  // @ts-expect-error a download is read with bytes() or stream(), which downloadStream was
  void rw.downloadStream('a');
  void rw.download('a', {range: {last: 4}});
  // @ts-expect-error a range is an offset or the last bytes, not both
  void rw.download('a', {range: {offset: 0, last: 4}});
  void rw.uploadIfMatch('a', new ReadableStream<Uint8Array>(), {etag: 'e'});
  void rw.removeIfMatch('a', {etag: 'e'});
  // @ts-expect-error a ReadWriter can't make public URLs
  void rw.publicUrl('a');

  // @ts-expect-error an object can't be given the bucket-only class
  void bucket.upload('a', Buffer.from(''), {storageClass: 'auto'});

  // @ts-expect-error a revision match is uploadIfMatch, not an upload option
  void bucket.upload('a', Buffer.from(''), {preconditions: {ifMatch: rev}});
  void bucket.uploadIfMatch('a', Buffer.from(''), rev, {
    // @ts-expect-error uploadIfMatch takes no preconditions
    preconditions: {notExists: true},
  });
  // @ts-expect-error a revision match is removeIfMatch, not a remove option
  void bucket.remove('a', {preconditions: {ifMatch: rev}});
}
void _refTyping;
