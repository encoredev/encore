import {contextCtxBytes} from '../internal/otel/index';
import {messageAttributes} from '../internal/reqfields';
import * as runtime from '../internal/runtime/mod';
import {outgoingContext} from '../internal/testing/carry';
import {
  currentScope,
  systemTest,
  testMode,
  type Scope,
} from '../internal/testing/scope';
import {
  ContentTypeAttribute,
  encodePayload,
  payloadContentType,
  rawPayloads,
} from './encoding';
import {
  OrderedPublisher,
  OrderedTopicPerms,
  Publisher,
  TopicPerms,
} from './refs';

/** Maximum number of messages accepted by a single `publishBatch` call. */
export const MaxBatchSize = 1000;

/** A single message entry for {@link Topic.publishBatch}. */
export interface BatchMessage<Msg> {
  /** Message payload, encoded the same way as {@link Topic.publish}. */
  data: Msg;
  /** Optional attributes delivered alongside the payload. */
  attributes?: Record<string, string>;
}

/** A single message entry for {@link OrderedTopic.publishBatch}. */
export interface OrderedBatchMessage<Msg> extends BatchMessage<Msg> {
  /** Non-empty ordering key grouping messages for ordered delivery. */
  orderingKey: string;
}

/** Per-message outcome from `publishBatch`: either the message ID or the error. */
export type PublishBatchResult = {id: string} | {error: Error};

/**
 * Thrown when one or more messages in a `publishBatch` call fail to publish.
 * {@link results} contains each message's ID or error in input order.
 */
export class PublishBatchError extends Error {
  readonly results: ReadonlyArray<PublishBatchResult>;

  constructor(results: ReadonlyArray<PublishBatchResult>) {
    const failed = results.filter(r => 'error' in r);
    const first = failed[0] as {error: Error} | undefined;
    super(
      `${failed.length} of the ${results.length} messages were not published` +
        (first ? `: ${first.error.message}` : ''),
    );
    this.name = 'PublishBatchError';
    this.results = results;
  }
}

/**
 * A Pub/Sub topic to which services can publish messages for asynchronous
 * delivery to subscribers.
 */
export class Topic<Msg> extends TopicPerms implements Publisher<Msg> {
  readonly name: string;
  /**
   * Topic configuration as declared, or `undefined` for topics referenced via
   * {@link Topic.named}.
   */
  readonly cfg?: TopicConfig<Msg>;
  private readonly sender: Sender;

  constructor(name: string, cfg?: TopicConfig<Msg>) {
    super();
    this.name = name;
    this.cfg = cfg;
    this.sender = new Sender(name);
  }

  /**
   * References an existing topic declared elsewhere (including in another
   * service or language). Use `new Topic(...)` to declare a new topic.
   *
   * Specify the message type explicitly since it cannot be inferred:
   *
   * ```ts
   * const signups = Topic.named<SignupEvent>("signups");
   * ```
   *
   * `name` must be a string literal so Encore can resolve it statically.
   */
  static named<Msg>(name: string): Topic<Msg> {
    // Configured where it is declared, so it has no `cfg` of its own.
    return new Topic<Msg>(name);
  }

  /**
   * Publishes a message to the topic and returns its unique message ID.
   *
   * JSON values are serialized as JSON; `Buffer` and `Uint8Array` values are
   * sent as raw bytes. Optional `attributes` are delivered alongside the
   * payload. Any active Request Context fields declared with `pubsub: true`
   * are propagated automatically (overwriting any reserved `encore_ctx_*`
   * attributes).
   */
  async publish(
    msg: Msg,
    attributes?: Record<string, string>,
  ): Promise<string> {
    const ctx = outgoingContext();
    const source = contextCtxBytes(ctx);
    const payload = encodePayload(msg);
    return this.sender
      .impl()
      .publish(payload, attributesFor(msg, attributes, ctx), source);
  }

  /**
   * Publishes up to {@link MaxBatchSize} messages to the topic and returns
   * their message IDs in input order. Each message is encoded and propagates
   * trace and Request Context the same way as {@link publish}.
   *
   * Batch publishing is not atomic: if some messages fail, the others may still
   * succeed, and the call rejects with {@link PublishBatchError}. Batches
   * exceeding {@link MaxBatchSize} are rejected before any message is
   * published. An empty batch resolves to `[]`.
   */
  async publishBatch(
    messages: readonly BatchMessage<Msg>[],
  ): Promise<string[]> {
    checkBatchSize(messages.length);
    const ctx = outgoingContext();
    const source = contextCtxBytes(ctx);
    const entries = messages.map(m => ({
      data: encodePayload(m.data),
      // Each message carries the Request Context fields, as one sent alone.
      attributes: attributesFor(m.data, m.attributes, ctx),
    }));
    return publishBatch(this.sender.impl(), entries, source);
  }

  ref<P extends TopicPerms>(): P {
    return this as unknown as P;
  }
}

/**
 * A Pub/Sub topic that delivers messages sharing an ordering key in the exact
 * order they were published:
 *
 * ```ts
 * const userEvents = new OrderedTopic<UserEvent>("user-events", {
 *   deliveryGuarantee: "at-least-once",
 * });
 *
 * await userEvents.publish({ action: "login" }, "user-1");  // Delivered before logout
 * await userEvents.publish({ action: "login" }, "user-2");  // Independent ordering key
 * await userEvents.publish({ action: "logout" }, "user-1"); // Delivered after login
 * ```
 *
 * If a handler fails on a message, that message is retried before any
 * subsequent message with the same ordering key is delivered. Until it succeeds
 * or exhausts its retry policy and moves to the dead-letter queue, later
 * messages for that key wait behind it — configure your retry policy
 * accordingly. On GCP, later messages already received when one fails can be
 * handled before its retry, and are then delivered again after it, so handlers
 * must be idempotent.
 *
 * Cloud provider throughput limits:
 * - AWS: 300 messages/second per topic (see [AWS SQS Quotas]).
 * - GCP: 1 MB/s per ordering key (see [GCP PubSub Quotas]).
 *
 * Locally (`encore run`, `encore test`), messages with the same ordering key
 * are likewise delivered sequentially until processed or dead-lettered.
 *
 * [AWS SQS Quotas]: https://docs.aws.amazon.com/AWSSimpleQueueService/latest/SQSDeveloperGuide/quotas-messages.html
 * [GCP PubSub Quotas]: https://cloud.google.com/pubsub/quotas#resource_limits
 */
export class OrderedTopic<Msg>
  extends OrderedTopicPerms
  implements OrderedPublisher<Msg>
{
  readonly name: string;
  /**
   * Topic configuration as declared, or `undefined` for topics referenced via
   * {@link OrderedTopic.named}.
   */
  readonly cfg?: OrderedTopicConfig<Msg>;
  private readonly sender: Sender;

  constructor(name: string, cfg?: OrderedTopicConfig<Msg>) {
    super();
    this.name = name;
    this.cfg = cfg;
    this.sender = new Sender(name);
  }

  /**
   * References an existing ordered topic by name (see {@link Topic.named}).
   *
   * ```ts
   * const changes = OrderedTopic.named<ChangeEvent>("changes");
   * ```
   */
  static named<Msg>(name: string): OrderedTopic<Msg> {
    // Configured where it is declared, so it has no `cfg` of its own.
    return new OrderedTopic<Msg>(name);
  }

  /**
   * Publishes a message with a non-empty `orderingKey` and returns its unique
   * message ID. Messages sharing an ordering key are delivered in publish
   * order.
   *
   * JSON values are serialized as JSON; `Buffer` and `Uint8Array` values are
   * sent as raw bytes. Optional `attributes` are delivered alongside the
   * payload. Any active Request Context fields declared with `pubsub: true`
   * are propagated automatically (overwriting any reserved `encore_ctx_*`
   * attributes).
   */
  async publish(
    msg: Msg,
    orderingKey: string,
    attributes?: Record<string, string>,
  ): Promise<string> {
    if (typeof orderingKey !== 'string' || orderingKey.length === 0) {
      throw new TypeError('orderingKey must be a non-empty string');
    }
    const ctx = outgoingContext();
    const source = contextCtxBytes(ctx);
    const payload = encodePayload(msg);
    return this.sender
      .impl()
      .publish(
        payload,
        attributesFor(msg, attributes, ctx),
        source,
        orderingKey,
      );
  }

  /**
   * Publishes up to {@link MaxBatchSize} ordered messages and returns their
   * message IDs in input order. Each message is encoded and propagates trace
   * and Request Context the same way as {@link publish}.
   *
   * Messages with the same ordering key are published in order; if one fails,
   * subsequent messages with that key in the batch are not published. Batch
   * publishing is not atomic across keys — on partial failure, rejects with
   * {@link PublishBatchError}. Batches exceeding {@link MaxBatchSize} or
   * containing an empty `orderingKey` are rejected before any message is
   * published. An empty batch resolves to `[]`.
   */
  async publishBatch(
    messages: readonly OrderedBatchMessage<Msg>[],
  ): Promise<string[]> {
    checkBatchSize(messages.length);
    messages.forEach((m, i) => {
      if (typeof m.orderingKey !== 'string' || m.orderingKey.length === 0) {
        throw new TypeError(
          `message ${i}: orderingKey must be a non-empty string`,
        );
      }
    });
    const ctx = outgoingContext();
    const source = contextCtxBytes(ctx);
    const entries = messages.map(m => ({
      data: encodePayload(m.data),
      // Each message carries the Request Context fields, as one sent alone.
      attributes: attributesFor(m.data, m.attributes, ctx),
      orderingKey: m.orderingKey,
    }));
    return publishBatch(this.sender.impl(), entries, source);
  }

  ref<P extends OrderedTopicPerms>(): P {
    return this as unknown as P;
  }
}

/**
 * The attributes a message is published with: `attributes`, the Request
 * Context fields of `ctx`, and the content type of `payload` unless
 * `attributes` name one.
 */
function attributesFor(
  payload: unknown,
  attributes: Record<string, string> | undefined,
  ctx: Parameters<typeof messageAttributes>[1],
): Record<string, string> {
  // A copy: the caller's object is not changed.
  const out = messageAttributes(attributes, ctx) ?? {};
  out[ContentTypeAttribute] ??= payloadContentType(payload);
  return out;
}

/** Publishing target: either the native runtime topic or a unit-test recorder. */
type Publish = Pick<runtime.PubSubTopic, 'publish' | 'publishBatch'>;

/**
 * Routes publishes to the native runtime topic, or to the active unit-test
 * scope recorder (in system tests, messages go through the real runtime so
 * service subscriptions consume them).
 */
class Sender {
  /** Native runtime topic, initialized lazily in test mode. */
  private topic?: runtime.PubSubTopic;

  constructor(private readonly name: string) {
    if (!testMode) this.topic = runtime.RT.pubsubTopic(name);
  }

  impl(): Publish {
    if (systemTest === null) {
      const scope = currentScope();
      if (scope !== null) return recorder(scope, this.name);
    }
    return (this.topic ??= runtime.RT.pubsubTopic(this.name));
  }
}

/** Records published messages into the active unit-test scope. */
function recorder(scope: Scope, topic: string): Publish {
  const record = (
    data: Buffer,
    attributes: Record<string, string>,
    orderingKey: string | undefined | null,
  ): string => {
    const id = scope.native.recordPublished(
      topic,
      data,
      attributes,
      orderingKey ?? undefined,
    );
    if (rawPayloads.has(data)) scope.raw.add(id);
    return id;
  };
  return {
    publish: async (data, attributes, _source, orderingKey) =>
      record(data, attributes, orderingKey),
    publishBatch: async entries =>
      entries.map(e => ({
        id: record(e.data, e.attributes, e.orderingKey),
      })),
  };
}

/** Rejects batches larger than {@link MaxBatchSize} before encoding payloads. */
function checkBatchSize(count: number): void {
  if (count > MaxBatchSize) {
    throw new Error(
      `failed to publish: a batch has at most ${MaxBatchSize} messages, got ${count}`,
    );
  }
}

/** Publishes encoded batch entries, rejecting with {@link PublishBatchError} if any failed. */
async function publishBatch(
  impl: runtime.PubSubTopic,
  entries: runtime.PubSubBatchEntry[],
  source: Buffer | undefined,
): Promise<string[]> {
  if (entries.length === 0) return [];
  const outcomes = await impl.publishBatch(entries, source);
  if (outcomes.every(o => o.id !== undefined && o.id !== null)) {
    return outcomes.map(o => o.id!);
  }
  throw new PublishBatchError(
    outcomes.map(o =>
      o.id !== undefined && o.id !== null
        ? {id: o.id}
        : {error: new Error(o.error ?? 'message failed to publish')},
    ),
  );
}

/**
 * Delivery guarantee for a topic. Must be written as a string literal so
 * Encore can read it statically:
 *
 * - `"at-least-once"`: guarantees each message is delivered at least once,
 *   with no provider throughput limit on AWS or GCP.
 * - `"exactly-once"`: delivers each message once on a best-effort basis. Edge
 *   cases (such as a lost acknowledgment over the network) can still cause
 *   redelivery, and publishing the same message twice will still deliver it
 *   twice (no publish-side deduplication). Handlers should therefore remain
 *   idempotent.
 *
 * `"exactly-once"` has higher delivery latency and lower throughput limits:
 * - AWS: 300 messages/second per topic (see [AWS SQS Quotas]).
 * - GCP: at least 3,000 messages/second across all topics in a region (see
 *   [GCP PubSub Quotas]).
 *
 * [AWS SQS Quotas]: https://docs.aws.amazon.com/AWSSimpleQueueService/latest/SQSDeveloperGuide/quotas-messages.html
 * [GCP PubSub Quotas]: https://cloud.google.com/pubsub/quotas#quotas
 */
export type DeliveryGuarantee = 'at-least-once' | 'exactly-once';

/** Configuration options for declaring a {@link Topic}. */
export interface TopicConfig<_Msg> {
  /**
   * Delivery guarantee for the topic (`"at-least-once"` or `"exactly-once"`),
   * written as a string literal. Defaults to `"at-least-once"`.
   */
  deliveryGuarantee?: DeliveryGuarantee;

  /**
   * Static string-literal tags that classify the topic for policy checks
   * (e.g. `{data: "pci"}`). Keys and values may contain lowercase letters,
   * digits, `_`, and `-`, up to 63 characters. Keys must start with a letter
   * and cannot start with the reserved prefix `encore`. At most 32 tags.
   */
  tags?: Record<string, string>;
}

/** Configuration options for declaring an {@link OrderedTopic}. */
export type OrderedTopicConfig<Msg = unknown> = TopicConfig<Msg>;
