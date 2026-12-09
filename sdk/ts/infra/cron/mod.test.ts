import {describe, expect, test} from 'bun:test';

import {CronJob} from './mod';

describe('CronJob', () => {
  test('reads as it was declared', () => {
    const job = new CronJob('cleanup', {
      title: 'Nightly cleanup',
      every: '24h',
      path: '/internal/cleanup',
    });
    expect(job.name).toBe('cleanup');
    expect(job.cfg).toEqual({
      title: 'Nightly cleanup',
      every: '24h',
      path: '/internal/cleanup',
    });
  });

  test('keeps where it runs', () => {
    const job = new CronJob('refresh', {
      every: '30m',
      path: '/internal/refresh',
      runIn: {local: true},
    });
    expect(job.cfg.runIn).toEqual({local: true});
    expect(
      new CronJob('cleanup', {every: '24h', path: '/c'}).cfg.runIn,
    ).toBeUndefined();
  });

  // Encore requests the declared path: a route from a changed one would
  // never be called. `tsc` refuses the writes (below); an app run without it
  // has them throw.
  test('cannot be changed', () => {
    const cfg = {every: '24h' as const, path: '/internal/cleanup'};
    const job = new CronJob('cleanup', cfg);
    const writable = job as unknown as {name: string; cfg: {path: string}};
    expect(() => {
      writable.cfg.path = '/other';
    }).toThrow(TypeError);
    expect(() => {
      writable.cfg = {path: '/other'};
    }).toThrow(TypeError);
    expect(() => {
      writable.name = 'other';
    }).toThrow(TypeError);
    expect(job.cfg.path).toBe('/internal/cleanup');
    // The declaration's own object is the app's, and is left as it was.
    expect(Object.isFrozen(cfg)).toBe(false);
  });
});

// Compile-only: `tsc` checks that a job's config can be read but not changed.
// Never called.
function _cfgTyping(job: CronJob) {
  const path: string = job.cfg.path;
  void path;
  // @ts-expect-error Encore requests the declared path, not a changed one
  job.cfg.path = '/other';
  // @ts-expect-error the title is read from the source, too
  job.cfg.title = 'Other';
}
void _cfgTyping;
