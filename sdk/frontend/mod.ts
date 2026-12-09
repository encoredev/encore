/**
 * Encore's frontend SDK.
 *
 * Provides the client runtime used by generated Gateway Clients
 * (`encore_gen/gateway/<name>.ts`), in the browser and on the server.
 * Pure TypeScript with no backend runtime dependencies.
 *
 * @module
 */

export { resolveBaseURL } from "./config.js";

export { APIError, CallClient } from "./client.js";
export type {
  AuthFn,
  CallOptions,
  ClientOptions,
  Fetcher,
  QueryValue,
  RequestSpec,
} from "./client.js";

export type { StreamSpec } from "./client.js";

export { StreamError } from "./stream.js";
export type { StreamIn, StreamInOut, StreamOut, WebSocketFactory } from "./stream.js";

export { sseEvents, sseStream } from "./sse.js";
export type { SSEEvent } from "./sse.js";

export { GraphQLRequestError } from "./graphql.js";
export type { GraphQLError } from "./graphql.js";

export {
  graphqlSubscribe,
  websocketURL,
  GraphQLSubscriptionError,
  GRAPHQL_TRANSPORT_WS,
} from "./graphql-ws.js";
export type { GraphQLRequest, SubscribeOptions } from "./graphql-ws.js";
