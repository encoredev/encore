import {describe, expect, test} from 'bun:test';

/**
 * What publishing to each topic makes of the ordering key, as the core says.
 * The native runtime reads its config from the environment when it is first
 * imported, so this runs in a child process, as `app_meta.test.ts` does. Its
 * topics, `changes`, ordered, and `events`, are on a provider that publishes
 * nothing: a message that gets past the core's checks fails with "topic not
 * configured".
 */
const outcomes = (() => {
  const probe = `
    import { OrderedTopic, Topic } from ${JSON.stringify(`${import.meta.dir}/topic`)};
    const outcome = (p) => p.then(() => "published", (e) => String(e.message ?? e));
    const changes = OrderedTopic.named("changes");
    console.log(JSON.stringify({
      keyed: await outcome(changes.publish({ id: "1" }, "user-1", { source: "web" })),
      empty: await outcome(changes.publish({ id: "1" }, "")),
      // A plain topic of the same name has no key to give it.
      unkeyed: await outcome(Topic.named("changes").publish({ id: "1" })),
      // An unordered topic refuses one.
      unordered: await outcome(OrderedTopic.named("events").publish({ id: "1" }, "user-1")),
      // Each message of a batch answers for itself, in order.
      batch: await Topic.named("changes")
        .publishBatch([{ data: { id: "1" } }, { data: { id: "2" } }])
        .then(() => [], (e) => e.results.map((r) => r.error.message)),
      emptyBatch: await Topic.named("events").publishBatch([]),
      // More than 1000 is refused whole.
      overLimit: await outcome(
        Topic.named("events").publishBatch(Array.from({ length: 1001 }, () => ({ data: 1 }))),
      ),
    }));
  `;
  const proc = Bun.spawnSync({
    cmd: [process.execPath, '-e', probe],
    cwd: import.meta.dir,
    env: {...process.env, ENCORE_RUNTIME_CONFIG: runtimeConfig()},
  });
  const stdout = proc.stdout.toString();
  if (proc.exitCode !== 0) {
    throw new Error(
      `publish probe failed (exit ${proc.exitCode}):\n${stdout}\n${proc.stderr.toString()}`,
    );
  }
  // The core logs to stdout as it initializes; the probe's JSON is the last line.
  const lines = stdout.trim().split('\n');
  return JSON.parse(lines[lines.length - 1]!);
})();

describe('ordered topics', () => {
  test('a message is published with its ordering key', () => {
    expect(outcomes.keyed).toContain('topic not configured');
  });

  test('a key cannot be empty', () => {
    expect(outcomes.empty).toContain('orderingKey must be a non-empty string');
  });

  test("an ordered topic's message needs a key", () => {
    expect(outcomes.unkeyed).toContain('needs an ordering key');
  });

  test("an unordered topic's message cannot have one", () => {
    expect(outcomes.unordered).toContain('is not ordered');
  });
});

describe('batches', () => {
  test('each message is held to its topic, and answered for in order', () => {
    expect(outcomes.batch).toHaveLength(2);
    for (const error of outcomes.batch) {
      expect(error).toContain('needs an ordering key');
    }
  });

  test('an empty batch publishes nothing', () => {
    expect(outcomes.emptyBatch).toEqual([]);
  });

  test('more than 1000 messages are refused whole', () => {
    expect(outcomes.overLimit).toContain('at most 1000');
  });
});

/**
 * A serialized `encore.runtime.v1.RuntimeConfig` with an ordered topic,
 * base64-encoded as the runtime expects it. Hand-encoded, as in
 * `app_meta.test.ts`.
 */
function runtimeConfig(): string {
  const varint = (n: number): number[] => {
    const out: number[] = [];
    for (;;) {
      const b = n & 0x7f;
      n >>>= 7;
      out.push(n ? b | 0x80 : b);
      if (!n) return out;
    }
  };
  const tag = (field: number, wire: number) => varint((field << 3) | wire);
  const str = (field: number, value: string): number[] => {
    const raw = [...new TextEncoder().encode(value)];
    return [...tag(field, 2), ...varint(raw.length), ...raw];
  };
  const msg = (field: number, body: number[]): number[] => [
    ...tag(field, 2),
    ...varint(body.length),
    ...body,
  ];
  const varintField = (field: number, value: number): number[] => [
    ...tag(field, 0),
    ...varint(value),
  ];

  // Environment{app_id=1, app_slug=2, env_id=3, env_name=4, env_type=5, cloud=6}
  const environment = [
    ...str(1, 'app-id'),
    ...str(2, 'my-app'),
    ...str(3, 'env-1'),
    ...str(4, 'local'),
    ...varintField(5, 1), // TYPE_DEVELOPMENT
    ...varintField(6, 1), // CLOUD_LOCAL
  ];
  // PubSubTopic{rid=1, encore_name=2, cloud_name=3, ordered=6}
  const topic = (name: string, ordered: boolean) => [
    ...str(1, `topic:${name}`),
    ...str(2, name),
    ...str(3, name),
    ...(ordered ? varintField(6, 1) : []),
  ];
  // PubSubCluster{rid=1, topics=2, encore=5}: Encore Cloud's provider, which
  // the core does not publish to.
  const cluster = [
    ...str(1, 'pubsub:cluster'),
    ...msg(2, topic('changes', true)),
    ...msg(2, topic('events', false)),
    ...msg(5, []),
  ];
  // Infrastructure.Resources{pubsub_clusters=3}; Infrastructure{resources=1}
  const infra = msg(1, msg(3, cluster));
  // Deployment{deploy_id=1, hosted_services=5}
  const deployment = [...str(1, 'deploy-1'), ...msg(5, str(1, 'svc'))];

  // RuntimeConfig{environment=1, infra=2, deployment=3}
  const cfg = [...msg(1, environment), ...msg(2, infra), ...msg(3, deployment)];
  return Buffer.from(Uint8Array.from(cfg)).toString('base64');
}
