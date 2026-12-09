import { describe, expect, test } from "bun:test";

import { APIError, CallClient, type RequestSpec } from "./client";
import { resolveBaseURL } from "./config";

/** A fetcher that records its call and returns a canned response. */
function recordingFetcher(response?: Response) {
  const calls: { url: string; init: RequestInit | undefined }[] = [];
  const fetcher = async (input: RequestInfo | URL, init?: RequestInit) => {
    calls.push({ url: String(input), init });
    return response ?? new Response("{}", { status: 200 });
  };
  return { calls, fetcher };
}

describe("resolveBaseURL", () => {
  test("returns the given base URL", () => {
    expect(resolveBaseURL("g0", "http://explicit")).toBe("http://explicit");
  });

  test("a missing or empty base URL is an error naming the gateway's variable", () => {
    for (const url of [undefined, ""]) {
      expect(() => resolveBaseURL("my-api", url)).toThrow(
        /no base URL for gateway "my-api".*VITE_ENCORE_GATEWAY_URL_MY_API/,
      );
    }
  });

  test("trailing slashes are stripped", () => {
    expect(resolveBaseURL("g2", "http://explicit//")).toBe("http://explicit");
  });
});

describe("CallClient", () => {
  const spec = (over: Partial<RequestSpec>): RequestSpec => ({
    method: "GET",
    path: "/users",
    ...over,
  });

  test("builds URLs with query parameters, omitting undefined", async () => {
    const { calls, fetcher } = recordingFetcher();
    const c = new CallClient("http://api.test/", { fetcher });
    await c.request(spec({ query: { q: "a b", n: 3, skip: undefined, tags: ["x", "y"] } }));
    expect(calls[0]!.url).toBe("http://api.test/users?q=a+b&n=3&tags=x&tags=y");
  });

  test("passes the call's abort signal to the fetcher", async () => {
    const { calls, fetcher } = recordingFetcher();
    const c = new CallClient("http://api.test", { fetcher });
    const controller = new AbortController();
    await c.request(spec({ signal: controller.signal }));
    expect(calls[0]!.init?.signal).toBe(controller.signal);
  });

  test("an aborted call rejects with the signal's reason", async () => {
    const c = new CallClient("http://api.test", {
      // As fetch does: reject when the signal has aborted, or once it does.
      fetcher: (_input, init) =>
        new Promise((_resolve, reject) => {
          const signal = init?.signal;
          if (signal?.aborted) reject(signal.reason);
          signal?.addEventListener("abort", () => reject(signal.reason));
        }),
    });
    const controller = new AbortController();
    const call = c.json(spec({ signal: controller.signal }));
    controller.abort(new Error("navigated away"));
    await expect(call).rejects.toThrow("navigated away");
  });

  test("merges headers: client < auth < per-request", async () => {
    const { calls, fetcher } = recordingFetcher();
    const c = new CallClient("http://api.test", {
      fetcher,
      headers: { "X-A": "client", "X-B": "client" },
      auth: async () => ({ "X-B": "auth", Authorization: "Bearer t" }),
    });
    await c.request(spec({ headers: { "X-B": "request", "X-Skip": undefined } }));
    const headers = new Headers(calls[0]!.init?.headers);
    expect(headers.get("X-A")).toBe("client");
    expect(headers.get("X-B")).toBe("request");
    expect(headers.get("Authorization")).toBe("Bearer t");
    expect(headers.has("X-Skip")).toBe(false);
  });

  test("merges headers whatever their case", async () => {
    const { calls, fetcher } = recordingFetcher();
    const c = new CallClient("http://api.test", {
      fetcher,
      headers: { authorization: "Bearer static" },
      auth: () => ({ Authorization: "Bearer fresh" }),
    });
    await c.request(
      spec({
        method: "POST",
        json: {},
        headers: { "content-type": "application/merge-patch+json" },
      }),
    );
    const headers = new Headers(calls[0]!.init?.headers);
    expect(headers.get("Authorization")).toBe("Bearer fresh");
    expect(headers.get("Content-Type")).toBe("application/merge-patch+json");
  });

  test("json bodies serialize and set content-type", async () => {
    const { calls, fetcher } = recordingFetcher();
    const c = new CallClient("http://api.test", { fetcher });
    await c.request(spec({ method: "POST", json: { name: "x" } }));
    expect(calls[0]!.init?.body).toBe('{"name":"x"}');
    const headers = new Headers(calls[0]!.init?.headers);
    expect(headers.get("Content-Type")).toBe("application/json");
  });

  test("non-2xx throws APIError with status and body", async () => {
    const { fetcher } = recordingFetcher(new Response("nope", { status: 404 }));
    const c = new CallClient("http://api.test", { fetcher });
    const err = await c.request(spec({})).catch((e) => e);
    expect(err).toBeInstanceOf(APIError);
    expect(err.status).toBe(404);
    expect(err.body).toBe("nope");
  });

  test("json() decodes the response", async () => {
    const { fetcher } = recordingFetcher(new Response('{"id": 7}', { status: 200 }));
    const c = new CallClient("http://api.test", { fetcher });
    expect(await c.json<{ id: number }>(spec({}))).toEqual({ id: 7 });
  });

  test("graphqlSubscribe merges headers and auth and uses webSocket factory", async () => {
    const sent: any[] = [];
    const opened: { url: string; protocols: string[] }[] = [];
    const webSocket = (url: string, protocols: string[]) => {
      opened.push({ url, protocols });
      const sock: any = {
        onopen: null,
        onmessage: null,
        onerror: null,
        onclose: null,
        send(text: string) {
          const msg = JSON.parse(text);
          sent.push(msg);
          if (msg.type === "connection_init") {
            queueMicrotask(() =>
              sock.onmessage?.({ data: JSON.stringify({ type: "connection_ack" }) }),
            );
          } else if (msg.type === "subscribe") {
            queueMicrotask(() => {
              sock.onmessage?.({
                data: JSON.stringify({ type: "next", id: msg.id, payload: { data: { ok: true } } }),
              });
              sock.onmessage?.({ data: JSON.stringify({ type: "complete", id: msg.id }) });
            });
          }
        },
        close() {},
      };
      queueMicrotask(() => sock.onopen?.());
      return sock as WebSocket;
    };

    const c = new CallClient("https://api.test/", {
      headers: { "X-Tenant": "acme", authorization: "Bearer static" },
      auth: async () => ({ Authorization: "Bearer fresh" }),
      webSocket,
    });
    const out: { ok: boolean }[] = [];
    for await (const item of c.graphqlSubscribe<{ ok: boolean }>("/graphql", {
      query: "subscription { ok }",
    })) {
      out.push(item);
    }
    expect(out).toEqual([{ ok: true }]);
    expect(opened).toEqual([
      { url: "wss://api.test/graphql", protocols: ["graphql-transport-ws"] },
    ]);
    expect(sent[0]).toEqual({
      type: "connection_init",
      payload: { "X-Tenant": "acme", Authorization: "Bearer fresh" },
    });
  });
});
