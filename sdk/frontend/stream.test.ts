import { afterAll, beforeAll, describe, expect, test } from "bun:test";

import { CallClient } from "./client";
import { StreamError, streamProtocols } from "./stream";

// A server answering each path as a gateway does a stream endpoint's.
let server: ReturnType<typeof Bun.serve>;
let core: CallClient;

beforeAll(() => {
  server = Bun.serve<{ url: URL; protocols: string }, never>({
    port: 0,
    fetch(req, server) {
      const url = new URL(req.url);
      if (url.pathname === "/refused") return new Response("no", { status: 403 });
      const protocols = req.headers.get("sec-websocket-protocol") ?? "";
      const ok = server.upgrade(req, {
        data: { url, protocols },
        headers: { "sec-websocket-protocol": "encore-ws" },
      });
      return ok ? undefined : new Response("no", { status: 400 });
    },
    websocket: {
      open(ws) {
        switch (ws.data.url.pathname) {
          case "/head": {
            const packed = ws.data.protocols.split(", ")[1]!.replace("encore.dev.headers.", "");
            const headers = JSON.parse(Buffer.from(packed, "base64url").toString());
            ws.send(JSON.stringify({ search: ws.data.url.search, headers }));
            ws.close(1000);
            break;
          }
          case "/fail":
            ws.send('"first"');
            ws.close(1008, "not_found: no such log: 7");
            break;
          case "/shutdown":
            ws.close(1001, "the service is shutting down");
            break;
        }
      },
      message(ws, data) {
        switch (ws.data.url.pathname) {
          case "/echo":
            ws.send(data);
            break;
          case "/sum":
            if (data === "0") {
              ws.send('{"n":6}');
              ws.close(1000);
            }
            break;
          case "/take":
            ws.close(1000);
            break;
        }
      },
    },
  });
  core = new CallClient(`http://127.0.0.1:${server.port}/`);
});
afterAll(() => void server.stop(true));

async function failure(p: Promise<unknown>): Promise<StreamError> {
  const err = await p.then(
    () => undefined,
    (e: unknown) => e,
  );
  expect(err).toBeInstanceOf(StreamError);
  return err as StreamError;
}

async function collect<T>(stream: AsyncIterable<T>): Promise<T[]> {
  const out: T[] = [];
  for await (const msg of stream) out.push(msg);
  return out;
}

describe("streams", () => {
  test("both ways", async () => {
    const s = await core.streamInOut<{ a: number }, { a: number }>({ path: "/echo" });
    await s.send({ a: 1 });
    expect(await s.next()).toEqual({ a: 1 });
    const pending = s.next();
    s.close();
    expect(await pending).toBeUndefined();
    expect((await failure(s.send({ a: 2 }))).code).toBe("canceled");
  });

  test("a handshake carries the client's headers, its auth hook's and its own", async () => {
    const c = new CallClient(core.baseURL, {
      headers: { "X-A": "client", "X-B": "client" },
      auth: async () => ({ Authorization: "Bearer é", "X-B": "auth" }),
    });
    const s = await c.streamIn<unknown>({
      path: "/head",
      query: { q: "x y", skip: undefined, n: [1, 2] },
      headers: { "X-C": "own", "X-D": undefined },
    });
    expect(await collect(s)).toEqual([
      {
        search: "?q=x+y&n=1&n=2",
        headers: { authorization: "Bearer é", "x-a": "client", "x-b": "auth", "x-c": "own" },
      },
    ]);
  });

  test("no headers, no second subprotocol", () => {
    expect(streamProtocols(new Headers())).toEqual(["encore-ws"]);
    // What a subprotocol may hold.
    expect(streamProtocols(new Headers({ a: "???>>>" }))[1]).toMatch(/^[\w.-]+$/);
  });

  test("from the client, with a response and without", async () => {
    const s = await core.streamOut<number, { n: number }>({ path: "/sum", response: true });
    for (const n of [1, 2, 3, 0]) await s.send(n);
    expect(await s.response()).toEqual({ n: 6 });
    const missing = await core.streamOut<number, number>({ path: "/take", response: true });
    await missing.send(1);
    expect((await failure(missing.response())).code).toBe("unavailable");
    const quiet = await core.streamOut<number, void>({ path: "/take" });
    await quiet.send(1);
    expect(await quiet.response()).toBeUndefined();
  });

  test("a stream fails as its endpoint did", async () => {
    const s = await core.streamIn<string>({ path: "/fail" });
    expect(await s.next()).toBe("first");
    const err = await failure(s.next());
    expect([err.code, err.message]).toEqual(["not_found", "no such log: 7"]);
    expect((await failure(collect(await core.streamIn({ path: "/shutdown" })))).code).toBe(
      "unavailable",
    );
  });

  test("one that cannot be opened is unavailable", async () => {
    expect((await failure(core.streamIn({ path: "/refused" }))).code).toBe("unavailable");
  });

  test("the WebSocket can be replaced", async () => {
    const urls: string[] = [];
    const c = new CallClient(core.baseURL, {
      webSocket: (url, protocols) => {
        urls.push(url);
        return new WebSocket(url, protocols);
      },
    });
    (await c.streamIn({ path: "/echo" })).close();
    expect(urls).toEqual([`ws://127.0.0.1:${server.port}/echo`]);
  });
});
