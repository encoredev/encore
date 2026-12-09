// The connections of stream endpoints: WebSockets carrying a JSON message
// each way per frame, as in Encore v1.

import type {IncomingMessage} from 'node:http';
import type {Duplex} from 'node:stream';
import {WebSocketServer, type RawData, type WebSocket} from 'ws';
import {sdkLogger} from '@encore.dev/sdk/internal/runtime/log';
import {APIError, ErrCode, httpStatus} from '../error';
import type {StreamDirection, StreamInOut} from '../stream';
import type {DecodeOutcome} from './native';

const log = sdkLogger('@encore.dev/framework');

/** The WebSocket subprotocol of Encore's streams. */
const PROTOCOL = 'encore-ws';

/** The most bytes a message a client sends may hold, as in Encore v1. */
const MAX_MESSAGE = 64 * 1024 * 1024;

/** The most bytes of messages kept for a handler to receive, where the
 * client cannot be told to wait (Bun's `ws`). */
const MAX_QUEUED = MAX_MESSAGE;

/** How many messages are kept for a handler to receive before the client is
 * read no further. */
const HIGH_WATER = 16;

/** The most bytes the reason a WebSocket is closed with may hold. */
const MAX_REASON = 123;

/** How long a client has to answer the stream's close, in milliseconds. */
const CLOSE_TIMEOUT = 5000;

const SHUTTING_DOWN = 'the service is shutting down';

/** Rejects what a handler asks of a stream that is closed. */
export class StreamClosedError extends Error {
  override name = 'StreamClosedError';

  constructor() {
    super('the stream is closed');
  }
}

let wss: WebSocketServer | undefined;

function server(): WebSocketServer {
  return (wss ??= new WebSocketServer({
    noServer: true,
    clientTracking: false,
    maxPayload: MAX_MESSAGE,
    perMessageDeflate: false,
    handleProtocols: offered => (offered.has(PROTOCOL) ? PROTOCOL : false),
  }));
}

/** Whether `req` asks to connect with a WebSocket. */
export function wantsWebSocket(req: IncomingMessage): boolean {
  return req.headers.upgrade?.toLowerCase() === 'websocket';
}

/** Throws unless `req` is a WebSocket handshake `ws` accepts, which answers
 * the others itself. */
export function checkHandshake(req: IncomingMessage): void {
  if (req.method !== 'GET' || !wantsWebSocket(req)) {
    throw new APIError(
      ErrCode.InvalidArgument,
      'the endpoint is a stream: connect to it with a WebSocket',
    );
  }
  const key = req.headers['sec-websocket-key'];
  const version = req.headers['sec-websocket-version'];
  if (
    key === undefined ||
    !/^[+/0-9A-Za-z]{22}==$/.test(key) ||
    (version !== '13' && version !== '8')
  ) {
    throw new APIError(
      ErrCode.InvalidArgument,
      'the WebSocket handshake is invalid',
    );
  }
}

/** A stream endpoint's connection. The WebSocket is accepted when the handler
 * is called, or middleware uses the stream, so that what fails before then is
 * answered as any request's is. */
export class Connection {
  private ws: WebSocket | undefined;
  private accepting: Promise<WebSocket> | undefined;
  private closing = false;
  private gone = false;
  private paused = false;
  private readonly queue: {value: unknown; size: number}[] = [];
  private queued = 0;
  private readonly waiting: {
    resolve: (msg: any) => void;
    reject: (err: Error) => void;
  }[] = [];
  private markClosed!: () => void;

  /** Resolves once an accepted connection is closed. */
  readonly closed = new Promise<void>(resolve => (this.markClosed = resolve));

  /** The stream, as the handler and middleware see it. */
  readonly stream: Partial<StreamInOut<unknown, unknown>>;

  constructor(
    private readonly req: IncomingMessage,
    private readonly socket: Duplex,
    private readonly head: Buffer,
    private readonly direction: StreamDirection,
    private readonly endpoint: string,
    private readonly decode: (data: Buffer) => DecodeOutcome,
    /** Called as the connection is taken over, to be a WebSocket's. */
    private readonly takeOver: () => void,
  ) {
    const stream: Partial<StreamInOut<unknown, unknown>> = {};
    if (direction !== 'out') {
      stream.recv = () => this.recv();
      stream[Symbol.asyncIterator] = () => this.messages();
    }
    if (direction !== 'in') {
      stream.send = msg => this.send(msg);
      stream.close = async () => {
        await this.accept();
        this.close(1000, '');
      };
    }
    this.stream = stream;
  }

  /** Whether the WebSocket has been accepted, or is being. */
  get accepted(): boolean {
    return this.accepting !== undefined;
  }

  /** Accepts the WebSocket, unless it has been already. */
  accept(): Promise<WebSocket> {
    return (this.accepting ??= new Promise<WebSocket>((resolve, reject) => {
      const lost = () => {
        this.end();
        reject(new StreamClosedError());
      };
      if (this.socket.destroyed) return lost();
      this.takeOver();
      this.socket.once('close', lost);
      server().handleUpgrade(this.req, this.socket, this.head, ws => {
        this.socket.off('close', lost);
        this.ws = ws;
        ws.on('message', data => this.receive(data));
        ws.on('close', () => this.end());
        // A protocol error or a lost connection, which close follows.
        ws.on('error', () => {});
        if (this.closing) this.closeSocket(ws, 1001, SHUTTING_DOWN);
        resolve(ws);
      });
    }));
  }

  async send(msg: unknown): Promise<void> {
    const text = JSON.stringify(msg);
    if (text === undefined) {
      throw new TypeError(
        `a stream's message must have a JSON form, unlike ${String(msg)}`,
      );
    }
    const ws = await this.accept();
    if (this.closing || ws.readyState !== ws.OPEN) {
      throw new StreamClosedError();
    }
    await new Promise<void>((resolve, reject) => {
      ws.send(text, err => {
        if (err) reject(new StreamClosedError());
        else resolve();
      });
    });
  }

  private async recv(): Promise<unknown> {
    await this.accept();
    const next = this.closing ? undefined : this.queue.shift();
    if (next) {
      this.queued -= next.size;
      if (this.queue.length === 0) this.resume();
      return next.value;
    }
    if (this.closing || this.gone) throw new StreamClosedError();
    return new Promise((resolve, reject) => {
      this.waiting.push({resolve, reject});
    });
  }

  private async *messages(): AsyncGenerator<unknown, undefined, undefined> {
    for (;;) {
      let msg;
      try {
        msg = await this.recv();
      } catch {
        return;
      }
      yield msg;
    }
  }

  /** Takes a message the client sent. */
  private receive(data: RawData): void {
    if (this.closing) return;
    if (this.direction === 'out') {
      this.close(1008, 'the stream takes no messages');
      return;
    }
    const bytes = Buffer.isBuffer(data)
      ? data
      : Array.isArray(data)
        ? Buffer.concat(data)
        : Buffer.from(data);
    const out = this.decode(bytes);
    if (out.error !== undefined) {
      log.warn(
        "api: skipped a message a stream's client sent, which is not of its type",
        {endpoint: this.endpoint, error: out.error},
      );
      return;
    }
    const waiter = this.waiting.shift();
    if (waiter) {
      waiter.resolve(out.value);
      return;
    }
    this.queue.push({value: out.value, size: bytes.length});
    this.queued += bytes.length;
    if (this.queue.length < HIGH_WATER && this.queued < MAX_QUEUED) return;
    // Bun's `ws` cannot pause.
    if (typeof this.ws?.pause === 'function') {
      this.paused = true;
      this.ws.pause();
    } else if (this.queued >= MAX_QUEUED) {
      this.close(1008, 'too many messages are waiting to be received');
    }
  }

  private resume(): void {
    if (!this.paused) return;
    this.paused = false;
    this.ws?.resume();
  }

  /** Closes the stream, once. Messages sent before are delivered. */
  close(code: number, reason: string): void {
    if (this.closing) return;
    this.closing = true;
    if (this.ws) this.closeSocket(this.ws, code, reason);
    this.abandon();
    // Read on, for the client's close.
    this.resume();
  }

  private closeSocket(ws: WebSocket, code: number, reason: string): void {
    ws.close(code, reason);
    const timer = setTimeout(() => ws.terminate(), CLOSE_TIMEOUT);
    void this.closed.then(() => clearTimeout(timer));
  }

  /** Closes the stream because the service is shutting down. */
  shutdown(): void {
    this.close(1001, SHUTTING_DOWN);
  }

  /** Closes the stream because the handler failed with `err`. */
  fail(err: APIError): void {
    this.close(
      httpStatus(err.code) < 500 ? 1008 : 1011,
      cut(`${err.code}: ${err.message}`),
    );
  }

  private end(): void {
    this.gone = true;
    this.abandon();
    this.markClosed();
  }

  /** Rejects whoever waits for a message. */
  private abandon(): void {
    for (const w of this.waiting.splice(0)) w.reject(new StreamClosedError());
  }
}

/** `reason` cut to what a WebSocket may be closed with, between characters. */
function cut(reason: string): string {
  const bytes = Buffer.from(reason);
  if (bytes.length <= MAX_REASON) return reason;
  let end = MAX_REASON;
  while ((bytes[end]! & 0xc0) === 0x80) end--;
  return bytes.subarray(0, end).toString();
}
