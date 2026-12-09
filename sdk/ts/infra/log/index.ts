// Structured logging. Each call prints a log record on stderr, one line in
// the Encore log format, with the active span's ids. Needs no runtime: lines
// logged before it loads are printed too.
//
//   import log from "@encore.dev/sdk/log";
//   log.info("adding user", { user: "grace" });
//   const users = log.withName("users"); // `logger` of its records
import {Logger, parseLevel, type FieldsObject} from './logger';

export type {FieldValue, FieldsObject, Logger} from './logger';
export {LogLevel} from './logger';

/** `ENCORE_LOG`: the lowest level logged, `off` for none; trace by default. */
const log = new Logger({level: parseLevel(process.env.ENCORE_LOG)});

/**
 * The default logger for the app
 */
export default log;

/**
 * Trace logs a message at the trace level
 */
export function trace(msg: string, fields?: FieldsObject) {
  log.trace(msg, fields);
}

/**
 * Debug logs a message at the debug level
 */
export function debug(msg: string, fields?: FieldsObject) {
  log.debug(msg, fields);
}

/**
 * Info logs a message at the info level
 */
export function info(msg: string, fields?: FieldsObject) {
  log.info(msg, fields);
}

/**
 * Warn logs a message at the warn level
 */
export function warn(err: Error | unknown, fields?: FieldsObject): void;
export function warn(
  err: Error | unknown,
  msg: string,
  fields?: FieldsObject,
): void;
export function warn(msg: string, fields?: FieldsObject): void;
export function warn(
  errOrMsg: unknown,
  msgOrFields?: unknown,
  fields?: unknown,
) {
  // The casts satisfy tsc; the method has the same overloads.
  log.warn(
    errOrMsg as Error,
    msgOrFields as string,
    fields as FieldsObject | undefined,
  );
}

/**
 * Error logs a message at the error level
 */
export function error(err: Error | unknown, fields?: FieldsObject): void;
export function error(
  err: Error | unknown,
  msg: string,
  fields?: FieldsObject,
): void;
export function error(msg: string, fields?: FieldsObject): void;
export function error(
  errOrMsg: unknown,
  msgOrFields?: unknown,
  fields?: unknown,
) {
  log.error(
    errOrMsg as Error,
    msgOrFields as string,
    fields as FieldsObject | undefined,
  );
}

/**
 * Fatal logs a message at the fatal level
 */
export function fatal(err: Error | unknown, fields?: FieldsObject): void;
export function fatal(
  err: Error | unknown,
  msg: string,
  fields?: FieldsObject,
): void;
export function fatal(msg: string, fields?: FieldsObject): void;
export function fatal(
  errOrMsg: unknown,
  msgOrFields?: unknown,
  fields?: unknown,
) {
  log.fatal(
    errOrMsg as Error,
    msgOrFields as string,
    fields as FieldsObject | undefined,
  );
}
