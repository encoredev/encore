/**
 * Server-sent events (SSE) parser that turns a `text/event-stream` response
 * into a typed async iterable. Used by generated streaming methods.
 */

/** A single parsed SSE event. */
export interface SSEEvent {
  /** The `event:` field, if sent by the server. */
  event?: string;
  /** The concatenated `data:` lines. */
  data: string;
  /** The `id:` field, if sent by the server. */
  id?: string;
}

/**
 * Parses a `text/event-stream` response body into SSE events according to the
 * WHATWG EventSource format. Fields accumulate until a blank line dispatches
 * an event, comment lines starting with `:` are ignored, and multiple `data:`
 * lines are joined with newlines.
 */
export async function* sseEvents(resp: Response): AsyncGenerator<SSEEvent, void, undefined> {
  if (resp.body === null) return;

  const decoder = new TextDecoder();
  const lineEnd = /\r\n?|\n/g;
  const fragments: string[] = [];
  // Whether the last line ended in a CR at the end of what was read: an LF
  // read next is that CRLF's second half, not a line end of its own.
  let afterCR = false;
  const data: string[] = [];
  let event: string | undefined;
  let id: string | undefined;

  const handleLine = (line: string): SSEEvent | undefined => {
    if (line === "") {
      const result = data.length ? { event, data: data.join("\n"), id } : undefined;
      data.length = 0;
      event = undefined;
      return result;
    }
    if (line.startsWith(":")) return; // comment
    const colon = line.indexOf(":");
    const field = colon === -1 ? line : line.slice(0, colon);
    let value = colon === -1 ? "" : line.slice(colon + 1);
    if (value.startsWith(" ")) value = value.slice(1);
    switch (field) {
      case "data":
        data.push(value);
        break;
      case "event":
        event = value;
        break;
      case "id":
        if (!value.includes("\0")) id = value;
        break;
      // "retry" configures EventSource reconnection; meaningless here.
    }
  };

  const reader = resp.body.getReader();
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      const chunk = decoder.decode(value, { stream: true });
      if (chunk === "") continue;
      let start = afterCR && chunk.startsWith("\n") ? 1 : 0;
      afterCR = chunk.endsWith("\r");

      // Scan only new text. Join a fragmented line once, when it ends.
      lineEnd.lastIndex = start;
      let match: RegExpExecArray | null;
      while ((match = lineEnd.exec(chunk)) !== null) {
        let line = chunk.slice(start, match.index);
        start = lineEnd.lastIndex;
        if (fragments.length > 0) {
          fragments.push(line);
          line = fragments.join("");
          fragments.length = 0;
        }
        const result = handleLine(line);
        if (result) yield result;
      }
      if (start < chunk.length) fragments.push(chunk.slice(start));
    }
    const tail = fragments.join("") + decoder.decode();
    if (tail !== "") handleLine(tail);
    // A final event without a trailing blank line still dispatches.
    const last = handleLine("");
    if (last) yield last;
  } finally {
    reader.releaseLock();
    // Stop the transfer if the consumer broke out early.
    await resp.body.cancel().catch(() => {});
  }
}

/**
 * Parses a `text/event-stream` response and yields each event's JSON-decoded
 * `data` payload.
 */
export async function* sseStream<T = unknown>(resp: Response): AsyncGenerator<T, void, undefined> {
  for await (const event of sseEvents(resp)) {
    yield JSON.parse(event.data) as T;
  }
}
