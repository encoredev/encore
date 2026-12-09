/** The messages a stream's client sends. */
export interface StreamIn<Request> extends AsyncIterable<Request> {
  /**
   * Resolves with the next message the client sends. Rejects once the stream
   * is closed, by the client or the service. A message that does not match its
   * type is logged and skipped.
   *
   * Iterating over the stream instead ends when it is closed:
   *
   * ```ts
   * for await (const msg of stream) { … }
   * ```
   */
  recv: () => Promise<Request>;
}

/** The messages a stream's client is sent. */
export interface StreamOut<Response> {
  /**
   * Sends the client a message, resolving once it is written to the
   * connection. Rejects if the stream is closed. May be called from outside
   * the handler while it runs, for example to broadcast to several streams.
   */
  send: (msg: Response) => Promise<void>;

  /** Closes the stream, as the handler returning does. */
  close: () => Promise<void>;
}

/** A stream of messages both from and to its client. */
export type StreamInOut<Request, Response> = StreamIn<Request> &
  StreamOut<Response>;

/** Handler function for an `api.streamInOut()` endpoint. */
export type StreamInOutHandlerFn<HandshakeData, Request, Response> =
  HandshakeData extends void
    ? (stream: StreamInOut<Request, Response>) => Promise<void>
    : (
        data: HandshakeData,
        stream: StreamInOut<Request, Response>,
      ) => Promise<void>;

/** Handler function for an `api.streamOut()` endpoint. */
export type StreamOutHandlerFn<HandshakeData, Response> =
  HandshakeData extends void
    ? (stream: StreamOut<Response>) => Promise<void>
    : (data: HandshakeData, stream: StreamOut<Response>) => Promise<void>;

/** Handler function for an `api.streamIn()` endpoint. */
export type StreamInHandlerFn<HandshakeData, Request, Response> =
  HandshakeData extends void
    ? (stream: StreamIn<Request>) => Promise<Response>
    : (data: HandshakeData, stream: StreamIn<Request>) => Promise<Response>;

/** Which way a stream's messages travel: from the client, to it, or both. */
export type StreamDirection = 'in' | 'out' | 'inout';
