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
  let buffer = "";
  // Whether the last line ended in a CR at the end of what was read: an LF
  // read next is that CRLF's second half, not a line end of its own.
  let afterCR = false;
  let data: string[] = [];
  let event: string | undefined;
  let id: string | undefined;

  const dispatch = function* (): Generator<SSEEvent> {
    if (data.length === 0) {
      event = undefined;
      return;
    }
    yield { event, data: data.join("\n"), id };
    data = [];
    event = undefined;
  };

  const handleLine = function* (line: string): Generator<SSEEvent> {
    if (line === "") {
      yield* dispatch();
      return;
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
      buffer += decoder.decode(value, { stream: true });
      if (afterCR && buffer !== "") {
        if (buffer.startsWith("\n")) buffer = buffer.slice(1);
        afterCR = false;
      }
      // Line endings per the spec: CRLF, CR, or LF.
      for (;;) {
        const match = /\r\n|\r|\n/.exec(buffer);
        if (match === null) break;
        const line = buffer.slice(0, match.index);
        buffer = buffer.slice(match.index + match[0].length);
        afterCR = match[0] === "\r" && buffer === "";
        yield* handleLine(line);
      }
    }
    buffer += decoder.decode();
    if (buffer !== "") yield* handleLine(buffer);
    // A final event without a trailing blank line still dispatches.
    yield* dispatch();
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
