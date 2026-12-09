import {describe, expect, test} from 'bun:test';
import {context, ROOT_CONTEXT, trace} from '@opentelemetry/api';
import {ContextManager} from '../internal/otel/context_manager';
import {Logger, LogLevel, OFF, parseLevel} from './logger';

// A no-op when another test file registered one first.
context.setGlobalContextManager(new ContextManager());

function setup(level = LogLevel.Trace) {
  const lines: string[] = [];
  const log = new Logger({
    level,
    write: line => lines.push(line.toString()),
  });
  return {
    log,
    lines: () => lines,
    records: () => lines.map(l => JSON.parse(l) as Record<string, unknown>),
  };
}

describe('Logger', () => {
  test('a line: attributes, span, exception, collision', () => {
    const {log, lines} = setup();
    const err = new TypeError('boom');
    err.stack = 'TypeError: boom\n    at f (a.ts:1:1)';
    const spanCtx = {
      traceId: '4bf92f3577b34da6a3ce929d0e0e4736',
      spanId: '00f067aa0ba902b7',
      traceFlags: 1,
    };
    context.with(trace.setSpanContext(ROOT_CONTEXT, spanCtx), () =>
      log.withName('users').error(err, 'failed', {
        'exception.type': 'mine',
        id: 7n as unknown as number,
        nested: {ok: true},
        message: 1,
        skipped: undefined,
      }),
    );
    expect(lines()[0]!.replace(/"time":"[^"]+",/, '')).toBe(
      '{"level":"error","message":"failed","logger":"users",' +
        '"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7",' +
        '"sampled":true,"exception.message":"boom",' +
        '"exception.stacktrace":"TypeError: boom\\n    at f (a.ts:1:1)",' +
        '"exception.type":"TypeError","id":"7","nested":{"ok":true},' +
        '"raw.exception.type":"mine","raw.message":1}\n',
    );
  });

  test('a line per call: time, level, message, attributes', () => {
    const {log, lines, records} = setup();
    log.info('adding user', {user: 'grace', n: 2, nested: {a: 1}});
    expect(lines()).toHaveLength(1);
    expect(lines()[0]!.endsWith('}\n')).toBe(true);
    const {time, ...rest} = records()[0]!;
    expect(time).toMatch(/^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\.\d+)?Z$/);
    expect(rest).toEqual({
      level: 'info',
      message: 'adding user',
      user: 'grace',
      n: 2,
      nested: {a: 1},
    });
  });

  test('levels', () => {
    const {log, records} = setup();
    log.trace('t');
    log.debug('d');
    log.info('i');
    log.warn('w');
    log.error('e');
    log.fatal('f');
    expect(records().map(r => r.level)).toEqual([
      'trace',
      'debug',
      'info',
      'warn',
      'error',
      'fatal',
    ]);
  });

  test("a named logger's records carry its name; children keep it", () => {
    const {log, records} = setup();
    const users = log.withName('users');
    users.info('a');
    users.with({k: 1}).withLevel(LogLevel.Info).info('b');
    log.info('c');
    expect(records().map(r => r.logger)).toEqual(['users', 'users', undefined]);
  });

  test('with merges fields; call fields win', () => {
    const {log, records} = setup();
    const child = log.with({svc: 'a', k: 1}).with({k: 2});
    child.info('hi');
    child.info('again', {k: 3});
    log.info('root');
    const attrs = records().map(({svc, k}) => ({svc, k}));
    expect(attrs).toEqual([
      {svc: 'a', k: 2},
      {svc: 'a', k: 3},
      {svc: undefined, k: undefined},
    ]);
  });

  test('errors become exception attributes', () => {
    const {log, records} = setup();
    const err = new TypeError('boom');
    log.error(err, 'failed', {id: 1});
    log.fatal(err);
    const [failed, fatal] = records();
    const exception = {
      'exception.type': 'TypeError',
      'exception.message': 'boom',
      'exception.stacktrace': err.stack!,
    };
    expect(failed).toMatchObject({
      level: 'error',
      message: 'failed',
      id: 1,
      ...exception,
    });
    expect(fatal!.message).toBeUndefined();
    expect(fatal).toMatchObject(exception);
  });

  test('an empty message is distinct from an omitted message', () => {
    const {log, records} = setup();
    const err = new Error('boom');
    log.error(err, '');
    log.error(err);
    expect(records().map(r => r.message)).toEqual(['', undefined]);
  });

  test('a message is not an error; a non-error is wrapped', () => {
    const {log, records} = setup();
    log.warn('plain failure', {id: 1});
    log.warn({some: 'thing'}, {id: 2});
    const [plain, wrapped] = records();
    expect(plain!.message).toBe('plain failure');
    expect(plain!['exception.type']).toBeUndefined();
    expect(wrapped).toMatchObject({
      id: 2,
      'exception.type': 'Error',
      'exception.message': '[object Object]',
    });
  });

  test('records below the level are dropped', () => {
    const {log, records} = setup(LogLevel.Warn);
    log.info('dropped');
    log.with({a: 1}).debug('dropped');
    log.warn('kept');
    log.withLevel(LogLevel.Trace).trace('kept too');
    log.withLevel(LogLevel.Error).warn('dropped');
    log.withLevel(OFF).fatal('dropped');
    expect(records().map(r => r.message)).toEqual(['kept', 'kept too']);
  });

  test('the record carries the span active at the log call', () => {
    const {log, records} = setup();
    const spanCtx = {
      traceId: '0102030405060708090a0b0c0d0e0f10',
      spanId: '0a0b0c0d0e0f1011',
      traceFlags: 1,
    };
    context.with(trace.setSpanContext(ROOT_CONTEXT, spanCtx), () =>
      log.info('inside'),
    );
    log.info('outside');
    const [inside, outside] = records();
    expect(inside).toMatchObject({
      trace_id: spanCtx.traceId,
      span_id: spanCtx.spanId,
      sampled: true,
    });
    expect(outside!.trace_id).toBeUndefined();
  });

  test('a failing write does not throw', () => {
    const log = new Logger({
      level: LogLevel.Trace,
      write: () => {
        throw new Error('closed');
      },
    });
    expect(() => log.info('x')).not.toThrow();
  });
});

describe('parseLevel', () => {
  test('level names, any case; off; unset or unknown is trace', () => {
    expect(parseLevel('warn')).toBe(LogLevel.Warn);
    expect(parseLevel('Warn')).toBe(LogLevel.Warn);
    expect(parseLevel('FATAL')).toBe(LogLevel.Fatal);
    expect(parseLevel('off')).toBe(OFF);
    expect(parseLevel(undefined)).toBe(LogLevel.Trace);
    expect(parseLevel('loud')).toBe(LogLevel.Trace);
  });
});
