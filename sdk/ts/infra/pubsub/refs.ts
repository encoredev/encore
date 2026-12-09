import type {BatchMessage, OrderedBatchMessage} from './topic';

export abstract class TopicPerms {
  private topicPerms(): void {}
}

export abstract class Publisher<Msg> extends TopicPerms {
  /** The topic's name. */
  abstract readonly name: string;

  abstract publish(
    msg: Msg,
    attributes?: Record<string, string>,
  ): Promise<string>;

  abstract publishBatch(
    messages: readonly BatchMessage<Msg>[],
  ): Promise<string[]>;
}

export abstract class OrderedTopicPerms {
  private orderedTopicPerms(): void {}
}

export abstract class OrderedPublisher<Msg> extends OrderedTopicPerms {
  /** The topic's name. */
  abstract readonly name: string;

  abstract publish(
    msg: Msg,
    orderingKey: string,
    attributes?: Record<string, string>,
  ): Promise<string>;

  abstract publishBatch(
    messages: readonly OrderedBatchMessage<Msg>[],
  ): Promise<string[]>;
}
