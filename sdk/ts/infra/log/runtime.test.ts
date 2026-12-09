import {describe, expect, test} from 'bun:test';
import {Logger, LogLevel} from './logger';
import {runtimeLinePrinter} from './runtime';

function setup() {
  const lines: string[] = [];
  const logger = new Logger({
    level: LogLevel.Trace,
    name: 'app',
    write: line => lines.push(line.toString()),
  });
  return {
    logger,
    print: runtimeLinePrinter(logger),
    records: () => lines.map(l => JSON.parse(l) as Record<string, unknown>),
  };
}

describe('runtime lines', () => {
  test('level, message, target, fields, and span', () => {
    const {print, records} = setup();
    const ctx = Buffer.from(
      '0102030405060708090a0b0c0d0e0f10' + '0a0b0c0d0e0f1011' + '01',
      'hex',
    );
    print({
      level: 2,
      target: 'encore_sdk_core::pubsub',
      message: 'redelivering',
      fields: '{"attempt":3,"exception.message":"boom","message":7}',
      spanCtx: ctx,
    });
    const {time, ...rest} = records()[0]!;
    expect(typeof time).toBe('string');
    expect(rest).toEqual({
      level: 'warn',
      message: 'redelivering',
      logger: 'encore.sdk',
      trace_id: '0102030405060708090a0b0c0d0e0f10',
      span_id: '0a0b0c0d0e0f1011',
      sampled: true,
      'encore.runtime.target': 'encore_sdk_core::pubsub',
      attempt: 3,
      'exception.message': 'boom',
      'raw.message': 7,
    });
  });

  test('adapter diagnostics do not change app log scopes', () => {
    const {logger, records} = setup();
    logger.withRuntimeTarget('adapter').info('diagnostic');
    logger.withName('user').info('app log');
    expect(records()[0]).toMatchObject({
      logger: 'encore.sdk',
      'encore.runtime.target': 'adapter',
    });
    expect(records()[1]!.logger).toBe('user');
    expect(records()[1]!['encore.runtime.target']).toBeUndefined();
  });

  test('levels map; no span without a context; bad fields kept raw', () => {
    const {print, records} = setup();
    for (const level of [1, 2, 3, 4, 5]) {
      print({level, target: 't', message: 'm', fields: '{}'});
    }
    print({level: 3, target: 't', message: 'm', fields: 'nope'});
    expect(records().map(r => r.level)).toEqual([
      'error',
      'warn',
      'info',
      'debug',
      'trace',
      'info',
    ]);
    expect(records()[0]!.trace_id).toBeUndefined();
    expect(records()[5]!['raw.attributes']).toBe('nope');
  });
});
