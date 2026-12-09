/**
 * Internal runtime helpers invoked by the entry point Encore generates for a
 * service. Not intended for direct use in application code.
 *
 * @module
 */
export {serve, setTracerProviderForTesting} from './serve';
export type {Served} from './serve';
export type {
  EndpointEntry,
  Param,
  RequestEncoding,
  ResponseEncoding,
  ServeOptions,
} from './descriptor';
