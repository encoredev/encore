import log from './index';
import {LogLevel, type Logger} from './logger';

/** One runtime log line (the napi `RuntimeLogLine`). */
export interface RuntimeLine {
  /** 1 ERROR, 2 WARN, 3 INFO, 4 DEBUG, 5 TRACE. */
  level: number;
  /** The module path, or `file:line`, the line comes from. */
  target: string;
  message: string;
  /** A JSON object. */
  fields: string;
  /** 25 bytes: trace id, span id, flags. */
  spanCtx?: Buffer;
}

const LEVELS: Record<number, LogLevel> = {
  1: LogLevel.Error,
  2: LogLevel.Warn,
  3: LogLevel.Info,
  4: LogLevel.Debug,
  5: LogLevel.Trace,
};

/** Prints a runtime line through `logger`'s level and writer, under the
 * runtime's logger: its target and fields as attributes, its span's ids. */
export function runtimeLinePrinter(
  logger: Logger,
): (line: RuntimeLine) => void {
  return line =>
    logger.emit(LEVELS[line.level] ?? LogLevel.Info, {
      message: line.message,
      spanCtx: line.spanCtx,
      runtimeTarget: line.target,
      attrsJson: line.fields,
    });
}

/** Prints runtime lines through the default logger. */
export const printRuntimeLine = runtimeLinePrinter(log);
