/**
 * Encore's TypeScript API Framework: declare typed, raw and streaming
 * endpoints with `api()`, served by the entry point that Encore generates for your service.
 *
 * ```ts
 * import { api, APIError, type Header } from "@encore.dev/framework";
 *
 * interface GetParams {
 *   id: number;
 *   locale?: Header<"Accept-Language">;
 * }
 *
 * export const get = api(
 *   { method: "GET", path: "/users/:id" },
 *   async (p: GetParams): Promise<User> => {
 *     const user = await find(p.id);
 *     if (!user) throw APIError.notFound("no such user");
 *     return user;
 *   },
 * );
 * ```
 *
 * @module
 */
export {api} from './api';
export type {
  APIOptions,
  HandlerFn,
  Method,
  RawHandler,
  StreamOptions,
} from './api';
export {APIError, ErrCode} from './error';
export type {ErrDetails} from './error';
export {HttpStatus} from './markers';
export type {
  Cookie,
  CookieWithOptions,
  EndsWith,
  Header,
  IsEmail,
  IsURL,
  MatchesRegexp,
  Max,
  MaxLen,
  Min,
  MinLen,
  Query,
  StartsWith,
} from './markers';
export {
  HandlerResponse,
  middleware,
  MiddlewareRequest,
  ResponseHeader,
} from './middleware';
export type {
  Middleware,
  MiddlewareFn,
  MiddlewareOptions,
  MiddlewareStream,
  Next,
} from './middleware';
export {currentRequest} from './req_meta';
export type {APICallMeta, APIDesc, TraceData} from './req_meta';
export {Service} from './service';
export type {ServiceOptions} from './service';
export type {
  StreamIn,
  StreamInHandlerFn,
  StreamInOut,
  StreamInOutHandlerFn,
  StreamOut,
  StreamOutHandlerFn,
} from './stream';
