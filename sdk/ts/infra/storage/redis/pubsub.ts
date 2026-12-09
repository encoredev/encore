import {activeCtxBytes} from '../../internal/otel/index';
import type * as runtime from '../../internal/runtime/mod';
import type {Target} from './target';
import {encodeList} from './wire';

/**
 * A message received on a {@link Subscription}.
 */
export class Message {
  /** @internal */
  constructor(
    /** The channel the message was published to. */
    readonly channel: string,
    /** The raw message payload as published. */
    readonly payload: Buffer,
  ) {}

  /** Returns the payload decoded as UTF-8 text. */
  text(): string {
    return this.payload.toString('utf8');
  }

  /** Parses the UTF-8 payload as JSON. */
  json<T = unknown>(): T {
    return JSON.parse(this.text()) as T;
  }
}

/**
 * An active Redis pub/sub subscription running on a dedicated connection.
 * Redis pub/sub delivers messages only to subscribers connected at the time of
 * publishing. For durable messaging where messages are retained until handled,
 * use `@encore.dev/sdk/pubsub`.
 *
 * Iterate over the subscription with `for await` to receive messages. Call
 * {@link Subscription.close} when done to unsubscribe and close the underlying
 * connection; breaking out of a `for await` loop closes it automatically.
 *
 * ```ts
 * const sub = await EVENTS.pubsub.subscribe("orders");
 * for await (const message of sub) {
 *   console.log(message.channel, message.text());
 * }
 * ```
 */
export class Subscription implements AsyncIterable<Message>, AsyncDisposable {
  /** @internal */
  constructor(private readonly impl: runtime.RedisSubscription) {}

  /** Returns the next message, or `null` once the subscription has closed. */
  async next(): Promise<Message | null> {
    const message = await this.impl.next();
    if (message === null) return null;
    return new Message(message.channel.toString('utf8'), message.payload);
  }

  async *[Symbol.asyncIterator](): AsyncGenerator<Message> {
    try {
      for (;;) {
        const message = await this.next();
        if (message === null) return;
        yield message;
      }
    } finally {
      await this.close();
    }
  }

  /** Closes the subscription. Safe to call multiple times. */
  async close(): Promise<void> {
    await this.impl.close();
  }

  async [Symbol.asyncDispose](): Promise<void> {
    await this.close();
  }
}

/** Subscribes to `channels` and to channels matching `patterns`. */
export async function subscribe(
  t: Target,
  channels: string[],
  patterns: string[],
): Promise<Subscription> {
  if (channels.length === 0 && patterns.length === 0) {
    throw new TypeError('redis: subscribe to at least one channel or pattern');
  }
  const impl = await t
    .database()
    .subscribe(encodeList(channels), encodeList(patterns), activeCtxBytes());
  return new Subscription(impl);
}
