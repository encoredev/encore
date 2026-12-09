import {isSpanContextValid, trace, type SpanContext} from '@opentelemetry/api';
import {activeContext} from '../internal/otel/context';
import {encodeLog} from '../internal/runtime/napi/napi.cjs';
import {writeStderr} from './stderr';

/**
 * A field value supported by structured logging.
 */
// eslint-disable-next-line @typescript-eslint/ban-ts-comment
// @ts-expect-error
export type FieldValue =
  string | number | boolean | null | undefined | FieldsObject | FieldValue[];

/**
 * A map of structured fields attached to a log record.
 */
// eslint-disable-next-line @typescript-eslint/ban-ts-comment
// @ts-expect-error
export type FieldsObject = Record<string, FieldValue>;

export enum LogLevel {
  Trace = 1,
  Debug,
  Info,
  Warn,
  Error,
  Fatal,
}

/** Sentinel level above all log levels; disables logging completely. */
export const OFF = LogLevel.Fatal + 1;

/** Level names recognized by `ENCORE_LOG`. */
const LEVELS: Record<LogLevel, string> = {
  [LogLevel.Trace]: 'trace',
  [LogLevel.Debug]: 'debug',
  [LogLevel.Info]: 'info',
  [LogLevel.Warn]: 'warn',
  [LogLevel.Error]: 'error',
  [LogLevel.Fatal]: 'fatal',
};

/**
 * Parses a case-insensitive log level name or `"off"`, defaulting to
 * {@link LogLevel.Trace} for unrecognized or empty values.
 */
export function parseLevel(name: string | undefined): LogLevel {
  const v = name?.toLowerCase();
  if (v === 'off') return OFF;
  const found = Object.entries(LEVELS).find(([, l]) => l === v);
  return found ? (Number(found[0]) as LogLevel) : LogLevel.Trace;
}

/** @internal */
export interface LoggerOptions {
  /** Minimum level to emit. */
  level: LogLevel;
  /** Logger name recorded on each log line. */
  name?: string;
  /** @internal SDK diagnostics carry their originating module target. */
  runtimeTarget?: string;
  /** Default attributes attached to every log record. */
  fields?: FieldsObject;
  /** Sink for encoded log lines; defaults to stderr. */
  write?: (line: Buffer) => void;
}

/** Structured fields for a log record beyond its level and logger name. */
export interface RecordParts {
  /** Timestamp in Unix milliseconds; defaults to the current time. */
  timeUnixMillis?: number;
  message?: string;
  /** 25-byte encoded span context (trace ID, span ID, trace flags). */
  spanCtx?: Buffer;
  exceptionType?: string;
  exceptionMessage?: string;
  /** JavaScript stack trace string. */
  exceptionStacktrace?: string;
  /** Calling function name. */
  codeFunction?: string;
  /** Caller source file, line, and column. */
  codeFile?: string;
  codeLine?: number;
  codeColumn?: number;
  /**
   * Runtime module target for internal runtime logs; replaces the logger name
   * with the runtime logger when set.
   */
  runtimeTarget?: string;
  /** JSON-encoded object of user attributes. */
  attrsJson?: string;
}

/**
 * Structured logger that writes one Encore-formatted log record per line to
 * stderr, including the logger name, bound and per-call attributes, and active
 * span IDs.
 *
 * Lines are encoded by the native SDK core without requiring the full runtime,
 * and are written synchronously so no records are lost on `process.exit`.
 * Attributes colliding with reserved log keys are promoted when valid or stored
 * under `raw.<key>` otherwise; attributes colliding with exception fields are
 * always stored under `raw.<key>`.
 */
export class Logger {
  private readonly level: LogLevel;
  private readonly name: string | undefined;
  private readonly runtimeTarget: string | undefined;
  private readonly fields: FieldsObject;
  private readonly write: (line: Buffer) => void;

  /** @internal */
  constructor(options: LoggerOptions) {
    this.level = options.level;
    this.name = options.name;
    this.runtimeTarget = options.runtimeTarget;
    this.fields = options.fields ?? {};
    this.write = options.write ?? writeStderr;
  }

  /**
   * Returns a new logger with the specified minimum level.
   */
  withLevel(level: LogLevel): Logger {
    return new Logger({...this.options(), level});
  }

  /**
   * Returns a new logger with the given `name` (recorded as `logger` on each
   * log line), inheriting this logger's level and fields.
   */
  withName(name: string): Logger {
    return new Logger({...this.options(), name});
  }

  /** @internal */
  withRuntimeTarget(runtimeTarget: string): Logger {
    return new Logger({...this.options(), runtimeTarget});
  }

  /**
   * Returns a new logger with the given fields merged into its default context.
   */
  with(fields: FieldsObject): Logger {
    return new Logger({
      ...this.options(),
      fields: {...this.fields, ...fields},
    });
  }

  /**
   * Logs a message at the trace level.
   */
  trace(msg: string, fields?: FieldsObject) {
    this.log(LogLevel.Trace, msg, fields);
  }

  /**
   * Logs a message at the debug level.
   */
  debug(msg: string, fields?: FieldsObject) {
    this.log(LogLevel.Debug, msg, fields);
  }

  /**
   * Logs a message at the info level.
   */
  info(msg: string, fields?: FieldsObject) {
    this.log(LogLevel.Info, msg, fields);
  }

  /**
   * Logs a message or error at the warn level.
   */
  warn(err: Error | unknown, fields?: FieldsObject): void;
  warn(err: Error | unknown, msg: string, fields?: FieldsObject): void;
  warn(msg: string, fields?: FieldsObject): void;
  warn(errOrMsg: unknown, msgOrFields?: unknown, fields?: unknown) {
    this.log(LogLevel.Warn, errOrMsg, msgOrFields, fields);
  }

  /**
   * Logs a message or error at the error level.
   */
  error(err: Error | unknown, fields?: FieldsObject): void;
  error(err: Error | unknown, msg: string, fields?: FieldsObject): void;
  error(msg: string, fields?: FieldsObject): void;
  error(errOrMsg: unknown, msgOrFields?: unknown, fields?: unknown) {
    this.log(LogLevel.Error, errOrMsg, msgOrFields, fields);
  }

  /**
   * Logs a message or error at the fatal level.
   */
  fatal(err: Error | unknown, fields?: FieldsObject): void;
  fatal(err: Error | unknown, msg: string, fields?: FieldsObject): void;
  fatal(msg: string, fields?: FieldsObject): void;
  fatal(errOrMsg: unknown, msgOrFields?: unknown, fields?: unknown) {
    this.log(LogLevel.Fatal, errOrMsg, msgOrFields, fields);
  }

  private options(): LoggerOptions {
    return {
      level: this.level,
      name: this.name,
      runtimeTarget: this.runtimeTarget,
      fields: this.fields,
      write: this.write,
    };
  }

  private log(
    level: LogLevel,
    errOrMsg: unknown,
    msgOrFields?: unknown,
    possibleFields?: unknown,
  ) {
    if (level < this.level) return;

    let err: Error | undefined;
    let msg: string | undefined;
    let fields: FieldsObject | undefined;
    if (typeof errOrMsg === 'string') {
      // log(msg, fields?)
      msg = errOrMsg;
      fields = msgOrFields as FieldsObject | undefined;
    } else {
      // log(err, msg, fields?) or log(err, fields?)
      if (errOrMsg) {
        err =
          errOrMsg instanceof Error ? errOrMsg : new Error(String(errOrMsg));
      }
      if (typeof msgOrFields === 'string') {
        msg = msgOrFields;
        fields = possibleFields as FieldsObject | undefined;
      } else {
        fields = msgOrFields as FieldsObject | undefined;
      }
    }

    const span = trace.getSpan(activeContext())?.spanContext();
    this.emit(level, {
      message: msg,
      spanCtx: span && isSpanContextValid(span) ? spanBytes(span) : undefined,
      exceptionType: err?.name,
      exceptionMessage: err?.message,
      exceptionStacktrace: err?.stack,
      runtimeTarget: this.runtimeTarget,
      attrsJson: attrsJson({...this.fields, ...fields}),
    });
  }

  /**
   * Writes a log record if `level` is at or above this logger's minimum level.
   * @internal
   */
  emit(level: LogLevel, parts: RecordParts): void {
    if (level < this.level) return;
    try {
      this.write(encode((level - 1) * 4 + 1, this.name || undefined, parts));
    } catch {
      // Logging never throws.
    }
  }
}

/** Encodes a log record in the Encore format using an OpenTelemetry severity number. */
function encode(
  severity: number,
  logger: string | undefined,
  p: RecordParts,
): Buffer {
  return encodeLog(
    severity,
    p.timeUnixMillis,
    p.message,
    logger,
    p.spanCtx,
    p.exceptionType,
    p.exceptionMessage,
    p.exceptionStacktrace,
    p.codeFunction,
    p.codeFile,
    p.codeLine,
    p.codeColumn,
    p.runtimeTarget,
    p.attrsJson,
  );
}

/** Encodes `span` into its 25-byte wire form (trace ID, span ID, flags). */
function spanBytes(span: SpanContext): Buffer {
  const b = Buffer.allocUnsafe(25);
  b.write(span.traceId, 0, 16, 'hex');
  b.write(span.spanId, 16, 8, 'hex');
  b[24] = span.traceFlags & 0xff;
  return b;
}

/** Serializes `attrs` to JSON, converting bigints, errors, and non-serializable values to strings. */
function attrsJson(attrs: Record<string, unknown>): string {
  try {
    return JSON.stringify(attrs, replacer);
  } catch {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(attrs)) {
      try {
        JSON.stringify(v, replacer);
        out[k] = v;
      } catch {
        out[k] = String(v);
      }
    }
    return JSON.stringify(out, replacer);
  }
}

function replacer(_key: string, v: unknown): unknown {
  if (typeof v === 'bigint') return v.toString();
  if (v instanceof Error) return String(v);
  return v;
}
