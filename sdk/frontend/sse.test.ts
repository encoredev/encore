import { describe, expect, test } from "bun:test";

import { sseEvents, sseStream, type SSEEvent } from "./sse";

/** A text/event-stream Response delivering `chunks` one read at a time. */
function sseResponse(chunks: (string | Uint8Array)[]): Response {
  const encoder = new TextEncoder();
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      for (const chunk of chunks) {
        controller.enqueue(typeof chunk === "string" ? encoder.encode(chunk) : chunk);
      }
      controller.close();
    },
  });
  return new Response(stream, {
    status: 200,
    headers: { "Content-Type": "text/event-stream" },
  });
}

async function collect<T>(iter: AsyncIterable<T>): Promise<T[]> {
  const out: T[] = [];
  for await (const item of iter) out.push(item);
  return out;
}

describe("sseEvents", () => {
  test("parses events split across chunks", async () => {
    const events = await collect(
      sseEvents(sseResponse(['data: {"a"', ': 1}\n\ndata: {"a": 2}\n\n'])),
    );
    expect(events.map((e) => e.data)).toEqual(['{"a": 1}', '{"a": 2}']);
  });

  test("joins multi-line data and reads event/id fields", async () => {
    const events = await collect(
      sseEvents(sseResponse(["event: update\nid: 7\ndata: line1\ndata: line2\n\n"])),
    );
    expect(events).toEqual([{ event: "update", id: "7", data: "line1\nline2" } as SSEEvent]);
  });

  test("ignores comments; handles CRLF; dispatches a trailing event", async () => {
    const events = await collect(
      sseEvents(sseResponse([": keep-alive\r\ndata: x\r\n\r\ndata: last\n"])),
    );
    expect(events.map((e) => e.data)).toEqual(["x", "last"]);
  });

  test("a CRLF split across chunks is one line end", async () => {
    const events = await collect(sseEvents(sseResponse(["data: a\r", "\ndata: b\r\n\r\n"])));
    expect(events.map((e) => e.data)).toEqual(["a\nb"]);
  });

  test("handles split UTF-8, empty chunks, mixed line endings and an unterminated field", async () => {
    const bytes = new TextEncoder().encode(
      "id: 7\revent: msg\r\ndata: 🌍\r\ndata: café\n\ndata: end",
    );
    const chunks = Array.from(bytes, (byte) => [Uint8Array.of(byte), ""]).flat();
    expect(await collect(sseEvents(sseResponse(chunks)))).toEqual([
      { id: "7", event: "msg", data: "🌍\ncafé" },
      { id: "7", event: undefined, data: "end" },
    ]);
  });

  test("events without data are not dispatched", async () => {
    const events = await collect(sseEvents(sseResponse(["event: noop\n\n"])));
    expect(events).toEqual([]);
  });
});

describe("sseStream", () => {
  test("yields JSON-decoded data payloads", async () => {
    const items = await collect(
      sseStream<{ n: number }>(sseResponse(['data: {"n": 1}\n\ndata: {"n": 2}\n\n'])),
    );
    expect(items).toEqual([{ n: 1 }, { n: 2 }]);
  });

  test("joins a long fragmented JSON line and resumes in the same chunk", async () => {
    const parts = Array(256).fill("x".repeat(1024));
    const resp = sseResponse(['data: "', ...parts, '!"\r\n\r\ndata: 42\n\n']);
    expect(await collect(sseStream(resp))).toEqual([parts.join("") + "!", 42]);
  });

  test("breaking out early cancels the body", async () => {
    let cancelled = false;
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(new TextEncoder().encode('data: {"n": 1}\n\ndata: {"n": 2}\n\n'));
      },
      cancel() {
        cancelled = true;
      },
    });
    const resp = new Response(stream, { status: 200 });
    for await (const item of sseStream<{ n: number }>(resp)) {
      expect(item).toEqual({ n: 1 });
      break;
    }
    expect(cancelled).toBe(true);
  });
});
