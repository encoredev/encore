import {Buffer} from 'node:buffer';
import type {DescMethod} from '@bufbuild/protobuf';
import {RT} from '../internal/runtime/mod';

/** HTTP headers or gRPC metadata in wire form. gRPC binary values use base64. */
export type Headers = Iterable<readonly [name: string, value: string]>;

export interface RequestUrl {
  readonly route: string | null;
  /** Safe path; never substitute the original if null. */
  readonly path: string | null;
  /** Safe query without the leading question mark. */
  readonly query: string | null;
}

export type Payload =
  | {readonly kind: 'omit'}
  | {
      readonly kind: 'recorded';
      readonly body: Uint8Array;
      readonly truncated: boolean;
    }
  | {readonly kind: 'withheld'; readonly reason: string};

export interface HttpExchange {
  readonly headers: Headers;
  readonly body?: Uint8Array;
}

export interface SafeHttpExchange {
  readonly headers: [string, string][];
  readonly body?: Payload;
}

export interface GrpcRequest {
  readonly metadata: Headers;
  readonly message?: Uint8Array;
}

export interface GrpcResponse extends GrpcRequest {
  readonly trailers?: Headers;
}

export interface SafeGrpcRequest {
  readonly metadata: [string, string][];
  readonly message?: Payload;
}

export interface SafeGrpcResponse extends SafeGrpcRequest {
  readonly trailers?: [string, string][];
}

type HttpSpec = {kind: 'http'; method: string; target: string};
type GrpcSpec = {
  kind: 'grpc';
  service: string;
  method: string;
  client_streaming: boolean;
  server_streaming: boolean;
};
type TopicSpec = {kind: 'topic'; name: string} & (
  {operation: 'publish'} | {operation: 'delivery'; subscription: string}
);
type HeaderPairs = [string, string][];
type Spec =
  | (HttpSpec & {operation: 'request_url'})
  | (HttpSpec & {
      operation: 'exchange';
      response: boolean;
      headers: HeaderPairs;
      capture: boolean;
    })
  | (GrpcSpec & {
      operation: 'exchange';
      response: boolean;
      metadata: HeaderPairs;
      trailers: HeaderPairs;
      capture: boolean;
    })
  | TopicSpec;
type EncodedPayload =
  | Exclude<Payload, {kind: 'recorded'}>
  | {kind: 'recorded'; body: string; truncated: boolean};
type Result =
  | ({kind: 'request_url'} & RequestUrl)
  | {kind: 'http'; headers: HeaderPairs; body: EncodedPayload | null}
  | {
      kind: 'grpc';
      metadata: HeaderPairs;
      message: EncodedPayload | null;
      trailers: HeaderPairs;
    }
  | EncodedPayload;

function apply(spec: Spec, payload: Uint8Array = new Uint8Array()): Result {
  return JSON.parse(
    RT.redact(
      JSON.stringify(spec),
      Buffer.from(payload.buffer, payload.byteOffset, payload.byteLength),
    ),
  ) as Result;
}

function headerPairs(headers: Headers): HeaderPairs {
  return Array.from(headers, ([name, value]) => [name, value]);
}

function payload(result: EncodedPayload): Payload {
  switch (result.kind) {
    case 'omit':
    case 'withheld':
      return result;
    case 'recorded':
      return {...result, body: Buffer.from(result.body, 'base64')};
    default:
      throw new Error('unexpected payload redaction result');
  }
}

/** Applies the service's deployed policy to copies, without emitting telemetry. */
export class Redactor {
  http(method: string, pathAndQuery: string) {
    const spec = {kind: 'http', method, target: pathAndQuery} as const;
    const exchange = (
      response: boolean,
      original: HttpExchange,
    ): SafeHttpExchange => {
      const result = apply(
        {
          ...spec,
          operation: 'exchange',
          response,
          headers: headerPairs(original.headers),
          capture: original.body !== undefined,
        },
        original.body,
      );
      if (result.kind !== 'http')
        throw new Error('unexpected HTTP redaction result');
      return {
        headers: result.headers,
        ...(result.body === null ? {} : {body: payload(result.body)}),
      };
    };
    return {
      requestUrl: (): RequestUrl => {
        const result = apply({...spec, operation: 'request_url'});
        if (result.kind !== 'request_url')
          throw new Error('unexpected request URL redaction result');
        return {route: result.route, path: result.path, query: result.query};
      },
      request: (original: HttpExchange) => exchange(false, original),
      response: (original: HttpExchange) => exchange(true, original),
    };
  }

  grpc(descriptor: DescMethod) {
    const spec = {
      kind: 'grpc',
      service: descriptor.parent.typeName,
      method: descriptor.name,
      client_streaming:
        descriptor.methodKind === 'client_streaming' ||
        descriptor.methodKind === 'bidi_streaming',
      server_streaming:
        descriptor.methodKind === 'server_streaming' ||
        descriptor.methodKind === 'bidi_streaming',
    } as const;
    const exchange = (
      response: boolean,
      original: GrpcResponse,
    ): SafeGrpcResponse => {
      const result = apply(
        {
          ...spec,
          operation: 'exchange',
          response,
          metadata: headerPairs(original.metadata),
          trailers: headerPairs(original.trailers ?? []),
          capture: original.message !== undefined,
        },
        original.message,
      );
      if (result.kind !== 'grpc')
        throw new Error('unexpected gRPC redaction result');
      return {
        metadata: result.metadata,
        ...(result.message === null ? {} : {message: payload(result.message)}),
        ...(original.trailers === undefined ? {} : {trailers: result.trailers}),
      };
    };
    return {
      request: (original: GrpcRequest): SafeGrpcRequest =>
        exchange(false, original),
      response: (original: GrpcResponse) => exchange(true, original),
    };
  }

  topic(name: string) {
    const redact = (spec: TopicSpec, original: Uint8Array): Payload => {
      const result = apply(spec, original);
      if (
        result.kind !== 'omit' &&
        result.kind !== 'withheld' &&
        result.kind !== 'recorded'
      )
        throw new Error('unexpected payload redaction result');
      return payload(result);
    };
    return {
      /** Redact a publish payload using the topic's deployed policy. */
      publish: (original: Uint8Array) =>
        redact({kind: 'topic', name, operation: 'publish'}, original),
      /** Redact a delivery payload using the subscription's deployed policy. */
      delivery: (subscription: string, original: Uint8Array) =>
        redact(
          {kind: 'topic', name, operation: 'delivery', subscription},
          original,
        ),
    };
  }
}

export function redactor(): Redactor {
  return new Redactor();
}
