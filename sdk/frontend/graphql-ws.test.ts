import { describe, expect, test } from "bun:test";

import {
  graphqlSubscribe,
  GraphQLSubscriptionError,
  websocketURL,
  GRAPHQL_TRANSPORT_WS,
} from "./graphql-ws";

/**
 * A scripted server side of a graphql-transport-ws conversation, exposed as
 * a WebSocket class. `script` maps a received message type to the messages
 * the "server" replies with.
 */
function scriptedWebSocket(script: (msg: any, send: (reply: unknown) => void) => void) {
  const sent: any[] = [];
  class FakeWebSocket {
    static instances: FakeWebSocket[] = [];
    url: string;
    protocol: string;
    onopen: (() => void) | null = null;
    onmessage: ((ev: { data: string }) => void) | null = null;
    onerror: ((ev: unknown) => void) | null = null;
    onclose: ((ev: { code: number; reason: string }) => void) | null = null;
    closed?: { code?: number; reason?: string };

    constructor(url: string, protocol: string) {
      this.url = url;
      this.protocol = protocol;
      FakeWebSocket.instances.push(this);
      queueMicrotask(() => this.onopen?.());
    }

    send(text: string) {
      const msg = JSON.parse(text);
      sent.push(msg);
      script(msg, (reply) => {
        queueMicrotask(() => this.onmessage?.({ data: JSON.stringify(reply) }));
      });
    }

    close(code?: number, reason?: string) {
      this.closed = { code, reason };
    }
  }
  return { FakeWebSocket, sent };
}

async function collect<T>(iter: AsyncIterable<T>): Promise<T[]> {
  const out: T[] = [];
  for await (const item of iter) out.push(item);
  return out;
}

describe("graphqlSubscribe", () => {
  test("full happy path: init/ack, subscribe, next*, complete", async () => {
    const { FakeWebSocket, sent } = scriptedWebSocket((msg, send) => {
      if (msg.type === "connection_init") send({ type: "connection_ack" });
      if (msg.type === "subscribe") {
        send({ type: "next", id: msg.id, payload: { data: { tick: 1 } } });
        send({ type: "next", id: msg.id, payload: { data: { tick: 2 } } });
        send({ type: "complete", id: msg.id });
      }
    });

    const items = await collect(
      graphqlSubscribe<{ tick: number }>(
        { url: "ws://test/graphql", webSocket: FakeWebSocket as unknown as typeof WebSocket },
        { query: "subscription { tick }" },
      ),
    );
    expect(items).toEqual([{ tick: 1 }, { tick: 2 }]);
    expect(sent[0]).toEqual({ type: "connection_init" });
    expect(sent[1].payload.query).toBe("subscription { tick }");
    // The socket used the right subprotocol.
    expect((FakeWebSocket as any).instances[0].protocol).toBe(GRAPHQL_TRANSPORT_WS);
  });

  test("connectionParams flow into connection_init", async () => {
    const { FakeWebSocket, sent } = scriptedWebSocket((msg, send) => {
      if (msg.type === "connection_init") send({ type: "connection_ack" });
      if (msg.type === "subscribe") send({ type: "complete", id: msg.id });
    });
    await collect(
      graphqlSubscribe(
        {
          url: "ws://test/graphql",
          webSocket: FakeWebSocket as unknown as typeof WebSocket,
          connectionParams: async () => ({ token: "t" }),
        },
        { query: "subscription { x }" },
      ),
    );
    expect(sent[0]).toEqual({ type: "connection_init", payload: { token: "t" } });
  });

  test("server error message throws GraphQLSubscriptionError", async () => {
    const { FakeWebSocket } = scriptedWebSocket((msg, send) => {
      if (msg.type === "connection_init") send({ type: "connection_ack" });
      if (msg.type === "subscribe") {
        send({ type: "error", id: msg.id, payload: [{ message: "boom" }] });
      }
    });
    const err = await collect(
      graphqlSubscribe(
        { url: "ws://test/graphql", webSocket: FakeWebSocket as unknown as typeof WebSocket },
        { query: "subscription { x }" },
      ),
    ).catch((e) => e);
    expect(err).toBeInstanceOf(GraphQLSubscriptionError);
    expect(err.message).toBe("boom");
  });

  test("pings are answered with pongs", async () => {
    const { FakeWebSocket, sent } = scriptedWebSocket((msg, send) => {
      if (msg.type === "connection_init") {
        send({ type: "ping" });
        send({ type: "connection_ack" });
      }
      if (msg.type === "subscribe") send({ type: "complete", id: msg.id });
    });
    await collect(
      graphqlSubscribe(
        { url: "ws://test/graphql", webSocket: FakeWebSocket as unknown as typeof WebSocket },
        { query: "subscription { x }" },
      ),
    );
    expect(sent.some((m) => m.type === "pong")).toBe(true);
  });

  test("breaking out early sends complete and closes", async () => {
    const { FakeWebSocket, sent } = scriptedWebSocket((msg, send) => {
      if (msg.type === "connection_init") send({ type: "connection_ack" });
      if (msg.type === "subscribe") {
        send({ type: "next", id: msg.id, payload: { data: 1 } });
        send({ type: "next", id: msg.id, payload: { data: 2 } });
      }
    });
    for await (const item of graphqlSubscribe(
      { url: "ws://test/graphql", webSocket: FakeWebSocket as unknown as typeof WebSocket },
      { query: "subscription { x }" },
    )) {
      expect(item).toBe(1);
      break;
    }
    expect(sent.at(-1)).toEqual({ type: "complete", id: "1" });
    expect((FakeWebSocket as any).instances[0].closed?.code).toBe(1000);
  });

  test("rejects oversized messages and closes with 1009", async () => {
    const { FakeWebSocket } = scriptedWebSocket((msg, send) => {
      if (msg.type === "connection_init") send({ type: "connection_ack" });
      if (msg.type === "subscribe") {
        // Send a raw string larger than 16 MiB directly via onmessage.
        const sock = (FakeWebSocket as any).instances[0];
        queueMicrotask(() => sock.onmessage?.({ data: "x".repeat(16 * 1024 * 1024 + 1) }));
      }
    });
    const err = await collect(
      graphqlSubscribe(
        { url: "ws://test/graphql", webSocket: FakeWebSocket as unknown as typeof WebSocket },
        { query: "subscription { x }" },
      ),
    ).catch((e) => e);
    expect(err).toBeInstanceOf(Error);
    expect(err.message).toContain("exceeds maximum size");
    expect((FakeWebSocket as any).instances[0].closed?.code).toBe(1009);
  });

  test("rejects unbounded server floods when queue overflows", async () => {
    const { FakeWebSocket } = scriptedWebSocket((msg, send) => {
      if (msg.type === "connection_init") send({ type: "connection_ack" });
      if (msg.type === "subscribe") {
        const sock = (FakeWebSocket as any).instances[0];
        queueMicrotask(() => {
          for (let i = 0; i < 260; i++) {
            sock.onmessage?.({
              data: JSON.stringify({ type: "next", id: msg.id, payload: { data: i } }),
            });
          }
        });
      }
    });
    const err = await (async () => {
      for await (const _ of graphqlSubscribe(
        { url: "ws://test/graphql", webSocket: FakeWebSocket as unknown as typeof WebSocket },
        { query: "subscription { x }" },
      )) {
        // Slow consumer: yield control so the burst fills the queue.
        await new Promise((r) => setTimeout(r, 10));
      }
    })().catch((e) => e);
    expect(err).toBeInstanceOf(Error);
    expect(err.message).toContain("buffer exceeded");
    expect((FakeWebSocket as any).instances[0].closed?.code).toBe(1008);
  });

  test("rejects server floods exceeding aggregate queue byte budget", async () => {
    const chunk = "a".repeat(4 * 1024 * 1024);
    const { FakeWebSocket } = scriptedWebSocket((msg, send) => {
      if (msg.type === "connection_init") send({ type: "connection_ack" });
      if (msg.type === "subscribe") {
        const sock = (FakeWebSocket as any).instances[0];
        queueMicrotask(() => {
          // 5 messages of ~4 MiB each (> 16 MiB aggregate) stay well under the
          // message-count limit but must still trigger buffer overflow before parsing.
          for (let i = 0; i < 5; i++) {
            sock.onmessage?.({
              data: JSON.stringify({ type: "next", id: msg.id, payload: { data: chunk } }),
            });
          }
        });
      }
    });
    const err = await (async () => {
      for await (const _ of graphqlSubscribe(
        { url: "ws://test/graphql", webSocket: FakeWebSocket as unknown as typeof WebSocket },
        { query: "subscription { x }" },
      )) {
        await new Promise((r) => setTimeout(r, 10));
      }
    })().catch((e) => e);
    expect(err).toBeInstanceOf(Error);
    expect(err.message).toContain("buffer exceeded");
    expect((FakeWebSocket as any).instances[0].closed?.code).toBe(1008);
  });
});

describe("websocketURL", () => {
  test("maps http(s) to ws(s)", () => {
    expect(websocketURL("http://localhost:4000", "/graphql")).toBe("ws://localhost:4000/graphql");
    expect(websocketURL("https://api.example.com/", "/graphql")).toBe(
      "wss://api.example.com/graphql",
    );
  });
});
