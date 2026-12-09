import {beforeEach, expect, mock, test} from 'bun:test';
import type {Message, SubscriptionConfig} from './subscription';
import type {OrderedPublisher, Publisher} from './refs';

const publish = mock(async (..._args: unknown[]) => 'message-id');
type Outcome = {id?: string; error?: string};
const publishBatch = mock(
  async (entries: unknown[], _source: unknown): Promise<Outcome[]> =>
    entries.map((_, i) => ({id: `id-${i}`})),
);
const subscribe = mock(() => new Promise<void>(() => {}));
const errors = mock((..._args: unknown[]) => {});
let dispatch: (message: unknown) => Promise<void>;
mock.module('../internal/runtime/mod', () => ({
  RT: {
    pubsubTopic: () => ({publish, publishBatch}),
    pubsubSubscription: (cfg: {handler: typeof dispatch}) => {
      dispatch = cfg.handler;
      return {subscribe};
    },
  },
}));
mock.module('../internal/otel/index', () => ({
  activeCtxBytes: () => undefined,
  contextCtxBytes: () => undefined,
}));
mock.module('../log/index', () => ({
  default: {
    error: errors,
    warn: () => {},
    withRuntimeTarget() {
      return this;
    },
  },
}));
const {Topic, OrderedTopic, PublishBatchError, MaxBatchSize} =
  await import('./topic');
/** The content types a payload is published with. */
const json = {encore_content_type: 'application/json'};
const bytes = {encore_content_type: 'application/octet-stream'};
const {Subscription, startSubscriptions} = await import('./subscription');
const {Field} = await import('../reqctx/mod');
const {trace} = await import('@opentelemetry/api');
const {activeContext} = await import('../internal/otel/context');

beforeEach(() => {
  publish.mockClear();
  publishBatch.mockClear();
  publishBatch.mockImplementation(async entries =>
    entries.map((_, i) => ({id: `id-${i}`})),
  );
  subscribe.mockClear();
  subscribe.mockImplementation(() => new Promise<void>(() => {}));
  errors.mockClear();
});

function native(data: Buffer, orderingKey?: string) {
  return {
    data,
    orderingKey,
    id: 'id',
    attributes: {customer: '123'},
    deliveryAttempt: 2,
    publishTime: new Date(0),
  };
}

test('publishes JSON values and raw bytes without JSON-encoding bytes', async () => {
  const topic = new Topic<unknown>('events');
  for (const value of [{id: 1}, [1, 2], 'hello', 42, true, null]) {
    expect(await topic.publish(value, {a: 'b'})).toBe('message-id');
    expect(publish.mock.lastCall).toEqual([
      Buffer.from(JSON.stringify(value)),
      {a: 'b', ...json},
      undefined,
    ]);
  }
  for (const raw of [Buffer.from([0, 255]), new Uint8Array([1, 2])]) {
    await topic.publish(raw);
    expect(publish.mock.lastCall?.slice(0, 2)).toEqual([
      Buffer.from(raw),
      bytes,
    ]);
  }
  expect(topic.publish(undefined)).rejects.toThrow('JSON or bytes');
  expect(topic.publish(1n)).rejects.toThrow();
});

test('ordered and named topics forward explicit ordering keys separately from attributes', async () => {
  for (const topic of [
    new OrderedTopic<string>('events'),
    OrderedTopic.named<string>('events'),
  ]) {
    await topic.publish('hello', 'customer-123', {a: 'b'});
    expect(publish.mock.lastCall).toEqual([
      Buffer.from('"hello"'),
      {a: 'b', ...json},
      undefined,
      'customer-123',
    ]);
    expect(
      topic.publish('hello', undefined as unknown as string),
    ).rejects.toThrow('orderingKey');
  }
  await Topic.named<string>('other').publish('hello');
  expect(publish.mock.lastCall?.length).toBe(3);
});

test('ordered topics reject empty keys before calling the native publisher', () => {
  for (const topic of [
    new OrderedTopic<string>('events'),
    OrderedTopic.named<string>('events'),
  ]) {
    expect(topic.publish('hello', '')).rejects.toThrow(TypeError);
    expect(topic.publish('hello', '')).rejects.toThrow(
      'orderingKey must be a non-empty string',
    );
  }
  expect(publish).not.toHaveBeenCalled();
});

test('a batch is encoded as single messages are and answers with ids in order', async () => {
  const topic = new Topic<unknown>('events');
  const ids = await topic.publishBatch([
    {data: {id: 1}, attributes: {a: 'b'}},
    {data: Buffer.from([0, 255])},
  ]);
  expect(ids).toEqual(['id-0', 'id-1']);
  expect(publishBatch.mock.lastCall).toEqual([
    [
      {data: Buffer.from('{"id":1}'), attributes: {a: 'b', ...json}},
      {data: Buffer.from([0, 255]), attributes: bytes},
    ],
    undefined,
  ]);

  const ordered = OrderedTopic.named<string>('changes');
  await ordered.publishBatch([
    {data: 'hello', orderingKey: 'user-1'},
    {data: 'bye', orderingKey: 'user-2', attributes: {a: 'b'}},
  ]);
  expect(publishBatch.mock.lastCall?.[0]).toEqual([
    {
      data: Buffer.from('"hello"'),
      attributes: json,
      orderingKey: 'user-1',
    },
    {
      data: Buffer.from('"bye"'),
      attributes: {a: 'b', ...json},
      orderingKey: 'user-2',
    },
  ]);
});

test('a batch some of whose messages were not published rejects with each outcome in order', async () => {
  publishBatch.mockImplementationOnce(async () => [
    {id: 'id-0'},
    {error: 'failed to publish: boom'},
    {id: 'id-2'},
    {error: 'failed to publish: not sent'},
  ]);
  const topic = new Topic<number>('events');
  const err = await topic
    .publishBatch([{data: 0}, {data: 1}, {data: 2}, {data: 3}])
    .catch((e: unknown) => e);
  expect(err).toBeInstanceOf(PublishBatchError);
  expect(err).toBeInstanceOf(Error);
  const batchErr = err as InstanceType<typeof PublishBatchError>;
  expect(batchErr.name).toBe('PublishBatchError');
  expect(batchErr.message).toBe(
    '2 of the 4 messages were not published: failed to publish: boom',
  );
  expect(
    batchErr.results.map(r => ('id' in r ? r.id : r.error.message)),
  ).toEqual([
    'id-0',
    'failed to publish: boom',
    'id-2',
    'failed to publish: not sent',
  ]);
  expect(batchErr.results[1]).toEqual({error: expect.any(Error)});
});

test('a batch refused whole rejects with the runtime error', async () => {
  publishBatch.mockImplementationOnce(() =>
    Promise.reject(new Error('a batch has at most 1000 messages')),
  );
  await expect(
    new Topic<number>('events').publishBatch([{data: 1}]),
  ).rejects.toThrow('at most 1000');
});

test('an empty batch publishes nothing', async () => {
  expect(await new Topic<number>('events').publishBatch([])).toEqual([]);
  expect(await OrderedTopic.named<number>('changes').publishBatch([])).toEqual(
    [],
  );
  expect(publishBatch).not.toHaveBeenCalled();
});

test('an ordered batch with a message without a key is refused whole', async () => {
  const topic = OrderedTopic.named<string>('changes');
  for (const orderingKey of ['', undefined as unknown as string]) {
    await expect(
      topic.publishBatch([
        {data: 'a', orderingKey: 'user-1'},
        {data: 'b', orderingKey},
      ]),
    ).rejects.toThrow('message 1: orderingKey must be a non-empty string');
  }
  expect(publishBatch).not.toHaveBeenCalled();
});

test('a batch that cannot be encoded is refused whole', async () => {
  await expect(
    new Topic<unknown>('events').publishBatch([{data: 1}, {data: undefined}]),
  ).rejects.toThrow('JSON or bytes');
  expect(publishBatch).not.toHaveBeenCalled();
});

test('the batch limit is the core one', () => {
  expect(MaxBatchSize).toBe(1000);
});

test('a reference publishes batches as its topic does', async () => {
  const ref = new Topic<number>('events').ref<Publisher<number>>();
  expect(ref.name).toBe('events');
  expect(await ref.publishBatch([{data: 1}])).toEqual(['id-0']);
  const ordered = new OrderedTopic<number>('changes').ref<
    OrderedPublisher<number>
  >();
  expect(ordered.name).toBe('changes');
  expect(await ordered.publishBatch([{data: 1, orderingKey: 'k'}])).toEqual([
    'id-0',
  ]);
});

test('defers subscription startup until startSubscriptions() and delivers decoded JSON with original bytes and metadata', async () => {
  let received!: Message<{id: number}>;
  new Subscription(new OrderedTopic<{id: number}>('events'), 'handler', {
    handler: async message => {
      received = message;
    },
  });
  expect(subscribe).toHaveBeenCalledTimes(0);
  startSubscriptions();
  expect(subscribe).toHaveBeenCalledTimes(1);
  const rawData = Buffer.from('{"id":123}');
  await dispatch(native(rawData, 'customer-123'));
  expect(received).toEqual({
    ...native(rawData),
    data: {id: 123},
    rawData,
    orderingKey: 'customer-123',
  });
});

test('raw subscriptions preserve arbitrary non-JSON bytes', async () => {
  let received!: Message<Buffer>;
  new Subscription(new Topic<Buffer>('bytes'), 'handler', {
    encoding: 'raw',
    handler: async message => {
      received = message;
    },
  });
  const bytes = Buffer.from([0, 255, 128]);
  await dispatch(native(bytes));
  expect(received.data).toBe(bytes);
  expect(received.rawData).toBe(bytes);
  expect(received.orderingKey).toBeNull();
});

test('invalid JSON and validation failures reject delivery before invoking the handler', async () => {
  const handler = mock(async (_message: Message<{id: number}>) => {});
  new Subscription(new Topic<{id: number}>('events'), 'handler', {
    decode(data) {
      if (
        typeof data !== 'object' ||
        data === null ||
        !('id' in data) ||
        typeof data.id !== 'number'
      ) {
        throw new Error('invalid id');
      }
      return {id: data.id};
    },
    handler,
  });
  expect(dispatch(native(Buffer.from('not json')))).rejects.toThrow();
  expect(dispatch(native(Buffer.from([34, 255, 34])))).rejects.toThrow();
  expect(dispatch(native(Buffer.from('{"id":"bad"}')))).rejects.toThrow(
    'invalid id',
  );
  expect(handler).not.toHaveBeenCalled();
  await dispatch(native(Buffer.from('{"id":123}')));
  expect(handler).toHaveBeenCalledTimes(1);
});

test('handler errors propagate to the runtime for nack', async () => {
  new Subscription(new Topic<unknown>('events'), 'handler', {
    handler: async () => {
      throw new Error('handler failed');
    },
  });
  expect(dispatch(native(Buffer.from('null')))).rejects.toThrow(
    'handler failed',
  );
});

test('consumer failures are logged and normal completion does not restart', async () => {
  subscribe.mockImplementationOnce(() =>
    Promise.reject(new Error('consumer failed')),
  );
  new Subscription(new Topic<unknown>('events'), 'failed', {
    handler: async () => {},
  });
  await Promise.resolve();
  expect(errors).toHaveBeenCalledTimes(1);
  subscribe.mockImplementationOnce(() => Promise.resolve());
  new Subscription(new Topic<unknown>('events'), 'done', {
    handler: async () => {},
  });
  await new Promise(resolve => setTimeout(resolve, 1100));
  expect(subscribe).toHaveBeenCalledTimes(2);
});

test('a subscription and its topic have their names', () => {
  const topic = new Topic<unknown>('events');
  const sub = new Subscription(topic, 'audit', {handler: async () => {}});
  expect(sub.name).toBe('audit');
  expect(topic.name).toBe('events');
});

test('the package exports the batch names', async () => {
  const mod = await import('./mod');
  expect(mod.MaxBatchSize).toBe(MaxBatchSize);
  expect(mod.PublishBatchError).toBe(PublishBatchError);
  expect(mod.ContentTypeAttribute).toBe('encore_content_type');
});

// Byte subscriptions must explicitly opt out of JSON decoding.
// @ts-expect-error raw subscriptions require encoding: "raw"
const invalidConfig: SubscriptionConfig<Buffer> = {handler: async () => {}};
void invalidConfig;

test('a message carries the Request Context fields of the context it is published in', async () => {
  const user = new Field<{id: string}>('pubsub-test-user', {pubsub: true});
  const topic = new Topic<string>('events');
  await user.with({id: 'u1'}, () =>
    topic.publish('hello', {encore_ctx_forged: 'e30', a: 'b'}),
  );
  expect(publish.mock.lastCall?.[1]).toEqual({
    a: 'b',
    'encore_ctx_pubsub-test-user':
      Buffer.from('{"id":"u1"}').toString('base64url'),
    ...json,
  });
  // Without fields, the attributes are passed as they are.
  await topic.publish('hello');
  expect(publish.mock.lastCall?.[1]).toEqual(json);
});

test("a publisher's own content type is kept, and its attributes are not changed", async () => {
  const topic = new Topic<Uint8Array>('events');
  const attributes = {encore_content_type: 'application/avro'};
  await topic.publish(new Uint8Array([1]), attributes);
  expect(publish.mock.lastCall?.[1]).toEqual(attributes);
  await topic.publishBatch([{data: new Uint8Array([1]), attributes}]);
  expect(publishBatch.mock.lastCall?.[0]).toEqual([
    {data: Buffer.from([1]), attributes},
  ]);

  const plain = {a: 'b'};
  await topic.publish(new Uint8Array([1]), plain);
  expect(plain).toEqual({a: 'b'});
});

test('each message of a batch carries the Request Context fields', async () => {
  const user = new Field<{id: string}>('pubsub-test-user', {pubsub: true});
  const field = Buffer.from('{"id":"u1"}').toString('base64url');
  await user.with({id: 'u1'}, async () => {
    await new Topic<string>('events').publishBatch([
      {data: 'a', attributes: {encore_ctx_forged: 'e30', a: 'b'}},
      {data: 'b'},
    ]);
    const attributes = () =>
      (
        publishBatch.mock.lastCall?.[0] as
          {attributes?: Record<string, string>}[] | undefined
      )?.map(e => e.attributes);
    expect(attributes()).toEqual([
      {a: 'b', 'encore_ctx_pubsub-test-user': field, ...json},
      {'encore_ctx_pubsub-test-user': field, ...json},
    ]);
    await OrderedTopic.named<string>('changes').publishBatch([
      {data: 'a', orderingKey: 'k'},
    ]);
    expect(attributes()).toEqual([
      {'encore_ctx_pubsub-test-user': field, ...json},
    ]);
  });
});

test("a handler runs in its message's span, with the fields it carries", async () => {
  const user = Field.named<{id: string}>('pubsub-test-user');
  let seen: unknown;
  new Subscription(new Topic<string>('events'), 'handler', {
    handler: async message => {
      await new Promise(r => setTimeout(r, 1));
      seen = {
        user: user.get(),
        attributes: message.attributes,
        traceId: trace.getSpanContext(activeContext())?.traceId,
      };
    },
  });
  const ctx = Buffer.alloc(25, 2);
  ctx[24] = 1;
  await dispatch({
    ...native(Buffer.from('"hi"')),
    attributes: {
      customer: '123',
      'encore_ctx_pubsub-test-user':
        Buffer.from('{"id":"u2"}').toString('base64url'),
      encore_ctx_Bad: 'e30',
    },
    spanContext: {ctx, tracestate: 'encore=rc'},
  });
  expect(seen).toEqual({
    user: {id: 'u2'},
    attributes: {customer: '123'},
    traceId: ctx.toString('hex', 0, 16),
  });
  expect(user.get()).toBeUndefined();
});
