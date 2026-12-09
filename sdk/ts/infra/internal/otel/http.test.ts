import {expect, test} from 'bun:test';

// Isolate mocks from native runtime tests.
test('HTTP span attributes use only redactor results', () => {
  const child = Bun.spawnSync({
    cmd: [
      process.execPath,
      '-e',
      `
      import {mock, expect} from 'bun:test';
      let safe = {route:'/items/{id}',path:'/items/REDACTED',query:'token=REDACTED'};
      let unavailable = false;
      mock.module('../../otel', () => ({tracerProvider() {throw new Error('unused');}}));
      mock.module('../../reqctx/mod', () => ({extract() {throw new Error('unused');}}));
      mock.module('./propagator', () => ({W3CPropagator: class {}}));
      mock.module('../../redaction/mod', () => ({redactor: () => ({
        http(method, target) {
          expect(method).toBe('GET');
          expect(target).toBe('/items/private?token=secret');
          return {requestUrl() {
            if (unavailable) throw new Error('unavailable policy');
            return safe;
          }, request(input) {
            expect(input).toEqual({headers: [['user-agent', 'agent-private']]});
            return {headers: safe.route ? [['user-agent', '[REDACTED]']] : []};
          }};
        },
      })}));
      const {recordSafeHTTPRequest} = await import('./http');
      const attrs = () => {
        const attributes = {};
        recordSafeHTTPRequest(attributes, 'GET', '/items/private?token=secret', 'agent-private');
        return attributes;
      };
      expect(attrs()).toEqual({'http.route':'/items/{id}','url.path':'/items/REDACTED','url.query':'token=REDACTED','user_agent.original':'[REDACTED]'});
      safe = {route:null,path:null,query:null};
      expect(attrs()).toEqual({});
      safe = {route:'/items',path:'/items',query:''};
      expect(attrs()).toEqual({'http.route':'/items','url.path':'/items','user_agent.original':'[REDACTED]'});
      unavailable = true;
      expect(attrs()).toEqual({});
      `,
    ],
    cwd: import.meta.dir,
  });
  if (child.exitCode !== 0) {
    throw new Error(child.stdout.toString() + child.stderr.toString());
  }
  expect(child.exitCode).toBe(0);
});
