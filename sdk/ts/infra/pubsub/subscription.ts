import {
  createTraceState,
  ROOT_CONTEXT,
  trace,
  type Context,
} from '@opentelemetry/api';
import log from '../log/index';
import {withContext} from '../internal/otel/context';
import {fromMessageAttributes, withFields} from '../internal/reqfields';
import {DurationString} from '../types/mod';
import {OrderedTopic, Topic} from './topic';
import * as runtime from '../internal/runtime/mod';
import {testMode, type Scope} from '../internal/testing/scope';

/**
 * A delivered Pub/Sub message along with its raw bytes and broker metadata.
 *
 * The subscription handler runs inside the message's context: any spans or
 * downstream calls continue the publisher's trace, and propagated Request
 * Context fields (`@encore.dev/sdk/reqctx`) are available via `field.get()`.
 */
export interface Message<T = unknown> {
  /** Decoded payload according to the subscription's `encoding` and `decode` options. */
  data: T;
  /** Original payload bytes as published. */
  rawData: Buffer;
  /** Unique message ID returned by `publish`; remains stable across redelivery attempts. */
  id: string;
  /**
   * Message attributes set by the publisher, excluding internal `encore_ctx_*`
   * attributes used to propagate Request Context fields.
   */
  attributes: Record<string, string>;
  /**
   * 1-based delivery attempt counter. On GCP, it counts the message's failed
   * deliveries plus one, so a message redelivered because an earlier one with
   * its ordering key failed may keep its number.
   */
  deliveryAttempt: number;
  /** Timestamp when the message was published. */
  publishTime: Date;
  /** Ordering key for ordered topics, or `null` for unordered topics. */
  orderingKey: string | null;
}

const START_WARN_MS = 10_000;
const registered: Subscription<unknown>[] = [];
let subscriptionsStarted = false;
let warnTimer: ReturnType<typeof setTimeout> | undefined;

function warnNotStarted(): void {
  if (subscriptionsStarted || registered.length === 0) return;
  const names = registered.map(s => `${s.topicName}/${s.name}`);
  log.warn(
    'encore: the app has not called encore.start() or encore.run(): its subscriptions are not handling messages',
    {subscriptions: names},
  );
}

/**
 * Starts all registered Pub/Sub subscriptions and notifies the core runtime so
 * it can warn about declared subscriptions that have no registered handler.
 * Subsequent calls start any newly constructed subscriptions. No-op in tests.
 *
 * @internal
 */
export function startSubscriptions(): void {
  subscriptionsStarted = true;
  if (warnTimer !== undefined) {
    clearTimeout(warnTimer);
    warnTimer = undefined;
  }
  if (testMode) return;
  for (const sub of registered) {
    sub.ensureStarted();
  }
  const rt = runtime.RT as runtime.Runtime & {
    subscriptionsStarted?: () => void;
  };
  rt.subscriptionsStarted?.();
}

export class Subscription<Msg> {
  private readonly topic: Topic<Msg> | OrderedTopic<Msg>;
  /** Subscription name, unique within its topic. */
  readonly name: string;
  private readonly impl?: runtime.PubSubSubscription;
  private started = false;
  /** Dispatches a delivered message to the configured handler. */
  private readonly dispatch: (msg: Delivered) => Promise<void>;

  /** @internal */
  get topicName(): string {
    return this.topic.name;
  }

  constructor(
    topic: Topic<Msg> | OrderedTopic<Msg>,
    name: string,
    cfg: SubscriptionConfig<Msg>,
  ) {
    this.topic = topic;
    this.name = name;

    this.dispatch = (msg: Delivered) => {
      const {fields, rest} = fromMessageAttributes(msg.attributes);
      return withContext(handlerContext(msg, fields), async () => {
        const rawData = msg.data;
        const data =
          cfg.encoding === 'raw'
            ? rawData
            : JSON.parse(
                new TextDecoder('utf-8', {fatal: true}).decode(rawData),
              );
        await cfg.handler({
          data: cfg.decode ? cfg.decode(data) : data,
          rawData,
          id: msg.id,
          attributes: rest,
          deliveryAttempt: msg.deliveryAttempt,
          publishTime: msg.publishTime,
          orderingKey: msg.orderingKey ?? null,
        });
      });
    };

    // A test hands the subscription what it published itself, with
    // `deliver`: nothing is delivered to it otherwise.
    if (testMode) return;

    this.impl = runtime.RT.pubsubSubscription({
      topicName: topic.name,
      subscriptionName: name,
      handler: this.dispatch,
    });

    registered.push(this as Subscription<unknown>);
    if (subscriptionsStarted) {
      this.ensureStarted();
    } else if (warnTimer === undefined) {
      warnTimer = setTimeout(warnNotStarted, START_WARN_MS);
      warnTimer.unref?.();
    }
  }

  /** @internal */
  ensureStarted(): void {
    if (this.started || !this.impl) return;
    this.started = true;
    void this.impl.subscribe().catch((error: unknown) => {
      log.error(
        error,
        `Encore subscription ${this.topic.name}/${this.name} failed`,
      );
    });
  }

  /**
   * Delivers pending matching messages from `scope` to this subscription in
   * order and returns the number of messages handled. Rejects on the first
   * handler error so that message remains pending for the next attempt.
   *
   * @internal
   */
  static async deliverIn(
    sub: Subscription<unknown>,
    scope: Scope,
    maxDeliveries: number,
  ): Promise<number> {
    const topic = sub.topic.name;
    let handled = 0;
    for (;;) {
      const delivery = scope.native.nextDelivery(topic, sub.name);
      if (delivery === null) return handled;
      if (handled === maxDeliveries) {
        throw new Error(
          `subscription ${JSON.stringify(sub.name)} handled ${maxDeliveries} messages in a ` +
            `single deliver() call and still has more pending — check whether its handler ` +
            `unconditionally publishes back to topic ${JSON.stringify(topic)}`,
        );
      }
      const msg = delivery.message;
      try {
        await sub.dispatch({
          id: msg.id,
          data: msg.data,
          attributes: msg.attributes,
          orderingKey: msg.orderingKey,
          deliveryAttempt: delivery.attempt,
          publishTime: new Date(msg.publishTime),
        });
      } catch (err) {
        scope.native.settleDelivery(topic, sub.name, false);
        throw err;
      }
      scope.native.settleDelivery(topic, sub.name, true);
      handled++;
    }
  }
}

/** Internal representation of a message delivered from the runtime or a test scope. */
type Delivered = Pick<
  runtime.PubSubMessage,
  'id' | 'data' | 'attributes' | 'deliveryAttempt' | 'publishTime'
> & {
  orderingKey?: string | null;
  spanContext?: runtime.PubSubMessage['spanContext'];
};

/**
 * Builds the OpenTelemetry context for a subscription handler, attaching the
 * delivery span context and any propagated Request Context fields.
 */
function handlerContext(
  msg: Delivered,
  fields: Record<string, string>,
): Context {
  let ctx = ROOT_CONTEXT;
  const sc = msg.spanContext;
  if (sc) {
    ctx = trace.setSpanContext(ctx, {
      traceId: sc.ctx.toString('hex', 0, 16),
      spanId: sc.ctx.toString('hex', 16, 24),
      traceFlags: sc.ctx[24]!,
      traceState: sc.tracestate ? createTraceState(sc.tracestate) : undefined,
      isRemote: true,
    });
  }
  return Object.keys(fields).length === 0 ? ctx : withFields(fields, ctx);
}

/**
 * Configuration for creating a {@link Subscription}, combining
 * {@link SubscriptionOptions} with payload decoding settings.
 *
 * Messages are JSON-decoded by default; byte subscriptions must specify
 * `encoding: "raw"`. Provide `decode` to validate or transform parsed JSON, or
 * to decode a custom binary format.
 *
 * Cloud providers may clamp configuration values (such as `ackDeadline`) to
 * their supported ranges.
 */
export type SubscriptionConfig<Msg> = SubscriptionOptions<Msg> &
  ([Msg] extends [Uint8Array]
    ? {encoding: 'raw'; decode?: never}
    : | {encoding?: 'json'; decode?: (data: unknown) => Msg}
      | {encoding: 'raw'; decode: (data: unknown) => Msg});

/** Subscription options other than payload decoding. */
export interface SubscriptionOptions<Msg> {
  /**
   * Function invoked to process each message published to the topic.
   *
   * Receives a {@link Message} containing the decoded `data` and raw bytes in
   * `rawData`. TypeScript types are not checked at runtime; use `decode` for
   * runtime validation.
   *
   * Throwing or rejecting negatively acknowledges (nacks) the message,
   * triggering redelivery until {@link RetryPolicy.maxAttempts} is reached.
   */
  handler: (msg: Message<Msg>) => Promise<unknown>;

  /**
   * Maximum number of messages processed concurrently per service instance.
   *
   * For example, setting `maxConcurrency: 10` across 10 service instances
   * allows up to 100 concurrent messages. On an ordered topic, messages sharing
   * an ordering key are processed one at a time. If set, it must be at least 1,
   * written as a numeric literal. Defaults to 100.
   *
   * Note: Not supported on all providers — on GCP Cloud Run with unordered
   * topics, subscriptions use Push Delivery with adaptive concurrency (see
   * [GCP Push Delivery Rate](https://cloud.google.com/pubsub/docs/push#push_delivery_rate)).
   * Also has no effect in Encore Cloud environments.
   */
  maxConcurrency?: number;

  /**
   * How long the broker waits for acknowledgment before it can redeliver a
   * message. Defaults to 30 seconds and must be at least 1 second.
   *
   * GCP pull uses this deadline for the initial lease and each renewal,
   * rounded up to whole seconds and limited to 10–600 seconds. GCP push
   * uses it directly.
   */
  ackDeadline?: DurationString;

  /**
   * How long Encore renews a pulled message's lease from receipt, including
   * time queued. Defaults to 1 hour or `ackDeadline`, whichever is longer.
   * Must be at least `ackDeadline`. SQS caps this at 12 hours.
   * When renewals stop, the handler keeps running and the broker may
   * redeliver the message. Ignored for push subscriptions.
   */
  maxLeaseDuration?: DurationString;

  /**
   * How long undelivered messages are retained before being purged.
   * Defaults to 7 days.
   */
  messageRetention?: DurationString;

  /**
   * Retry policy controlling redelivery backoff and dead-lettering when the
   * handler fails.
   */
  retryPolicy?: RetryPolicy;

  /**
   * Optional attribute filter expression selecting which messages this
   * subscription receives. Unmatched messages are never delivered. Receives all
   * messages when omitted.
   *
   * Written in a cloud-portable subset of [CEL](https://cel.dev), the
   * language policies are written in:
   *
   * ```ts
   * filter: `attrs.region in ["eu-west-1", "eu-north-1"] && !attrs.kind.startsWith("test-")`
   * ```
   *
   * Supported operators:
   * - `attrs.region == "eu"`, `!=`, `in [...]`, and `.startsWith("eu-")`
   *   (use `attrs["iana.org-lang"]` for attribute names containing characters
   *   outside letters, digits, and `_`).
   * - `has(attrs.region)` (or `"iana.org-lang" in attrs`) to check attribute
   *   presence. A missing attribute reads as the empty string, so value checks
   *   evaluate to `false` when it is missing, while negated checks evaluate to
   *   `true`.
   * - `&&`, `||`, `!`, and parentheses.
   *
   * Must be a string literal so Encore can validate it statically against cloud
   * provider limits.
   */
  filter?: string;

  /**
   * Name of a worker declared in `encore.service.json` under `workers` that
   * should consume this subscription instead of the service's main process.
   * Only that worker processes messages for this subscription. Must be a string
   * literal.
   */
  worker?: string;

  /**
   * Static string-literal tags that classify the subscription for policy checks
   * (e.g. `{data: "pci"}`). Keys and values may contain lowercase letters,
   * digits, `_`, and `-`, up to 63 characters. Keys must start with a letter
   * and cannot start with the reserved prefix `encore`. At most 32 tags.
   */
  tags?: Record<string, string>;
}

/**
 * Retry and dead-letter configuration for failed deliveries or handler errors.
 *
 * Values are parsed statically at compile time to provision cloud resources,
 * and may be clamped to each cloud provider's supported ranges.
 */
export interface RetryPolicy {
  /**
   * Minimum backoff delay between retry attempts. Defaults to 10 seconds.
   */
  minBackoff?: DurationString;

  /**
   * Maximum backoff delay between retry attempts. Defaults to 10 minutes.
   */
  maxBackoff?: DurationString;

  /**
   * Maximum number of times a message is delivered, including the first
   * delivery, before it is forwarded to the dead-letter queue. Defaults to 100.
   *
   * Must be between 1 (no retries) and 100, written as a numeric literal so
   * Encore can parse it statically. On GCP, the minimum is 5, so lower values
   * behave as 5.
   */
  maxAttempts?: number;
}
