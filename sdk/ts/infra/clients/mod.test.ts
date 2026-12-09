import {beforeEach, describe, expect, mock, test} from 'bun:test';
import {SpanKind, SpanStatusCode} from '@opentelemetry/api';
import {recordSpans} from '../internal/otel/client.fixture.test';
import type {RuntimeConfig} from '../internal/runtime/mod';
import {Field} from '../reqctx/mod';

const config: RuntimeConfig = {services: {}};
const {backend, spans} = recordSpans();
beforeEach(() => (spans.length = 0));

mock.module('../internal/runtime/mod', () => ({
  runtimeConfig: () => config,
  RT: {telemetry: () => backend},
  Runtime: {},
}));

const env = await import('../env/mod');
const {serviceClient, fetch, wrapFetch} = await import('./mod');
const {service} = await import('../internal/clients/mod');
const {withContext} = await import('../internal/otel/context');
const {ROOT_CONTEXT, trace, createTraceState, TraceFlags} =
  await import('@opentelemetry/api');

/** What a server received. */
interface Received {
  path: string;
  method: string;
  headers: Record<string, string>;
  body: string;
}

/** A local server recording what it receives; `routes` answers some paths
 * itself. */
function server(routes: Record<string, (req: Request) => Response> = {}) {
  const received: Received[] = [];
  const srv = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    async fetch(req) {
      const url = new URL(req.url);
      received.push({
        path: url.pathname + url.search,
        method: req.method,
        headers: Object.fromEntries(req.headers),
        body: await req.text(),
      });
      return routes[url.pathname]?.(req) ?? new Response('ok');
    },
  });
  return {
    received,
    url: `http://127.0.0.1:${srv.port}`,
    stop: () => srv.stop(true),
  };
}

/** That `received` carried no Request Context header. */
function no(received: Received): void {
  for (const name of Object.keys(received.headers)) {
    expect(name).not.toStartWith('x-encore-meta-ctx-');
  }
}

const TRACE_ID = '0af7651916cd43dd8448eb211c80319c';
const SPAN_ID = 'b7ad6b7169203331';
const TRACEPARENT = `00-${TRACE_ID}-${SPAN_ID}-01`;
const plan = new Field<string>('plan', {trace: true});

/** A request's context: a span with Encore's mark, and a field. */
const callContext = trace.setSpanContext(plan.context('pro', ROOT_CONTEXT), {
  traceId: TRACE_ID,
  spanId: SPAN_ID,
  traceFlags: TraceFlags.SAMPLED,
  isRemote: true,
  traceState: createTraceState('encore=rc,vendor=1'),
});

/** The headers a handler received, as one copying them onto its own
 * requests passes them on. */
const inbound = () => ({
  'x-encore-meta-ctx-plan': 'InN0YWxlIg',
  'x-encore-meta-ctx-stale': 'x',
  accept: 'application/json',
});

describe('fetch', () => {
  test('sends Request Context to services without recording it on the CLIENT span', async () => {
    const svc = server();
    const third = server();
    try {
      config.services = {billing: `${svc.url}/billing`};
      const billing = serviceClient('billing');
      await withContext(callContext, async () => {
        await billing.fetch('/invoices', {headers: inbound()});
        await fetch(`${third.url}/hook`, {headers: inbound()});
      });
      const [toService] = svc.received;
      expect(toService!.path).toBe('/billing/invoices');
      expect(toService!.headers['x-encore-meta-ctx-plan']).toBe('InBybyI');
      expect(toService!.headers['x-encore-meta-ctx-stale']).toBeUndefined();
      expect(spans).toHaveLength(1);
      expect(spans[0]).toEqual({
        name: 'GET',
        scope: 'encore.sdk',
        kind: SpanKind.CLIENT,
        status: SpanStatusCode.UNSET,
        traceparent: toService!.headers.traceparent,
        parent: SPAN_ID,
        attributes: {
          'http.request.method': 'GET',
          'http.response.status_code': 200,
        },
        events: 0,
      });
      expect(toService!.headers.traceparent).toStartWith(`00-${TRACE_ID}-`);
      expect(toService!.headers.traceparent).not.toBe(TRACEPARENT);
      expect(toService!.headers.tracestate).toBe('encore=rc,vendor=1');
      expect(toService!.headers.accept).toBe('application/json');

      const [toThirdParty] = third.received;
      for (const name of Object.keys(toThirdParty!.headers)) {
        expect(name).not.toStartWith('x-encore-meta-ctx-');
      }
      expect(toThirdParty!.headers.traceparent).toBeUndefined();
      expect(toThirdParty!.headers.accept).toBe('application/json');
    } finally {
      svc.stop();
      third.stop();
    }
  });

  test('replaces a tracestate the request carries without a traceparent', async () => {
    const svc = server();
    try {
      config.services = {billing: svc.url};
      await withContext(callContext, () =>
        serviceClient('billing').fetch('x', {
          headers: {tracestate: 'encore=r,stale=1'},
        }),
      );
      expect(svc.received[0]!.headers.tracestate).toBe('encore=rc,vendor=1');
    } finally {
      svc.stop();
    }
  });

  test('keeps a traceparent the request carries', async () => {
    const svc = server();
    try {
      config.services = {billing: svc.url};
      const own = `00-${'1'.repeat(32)}-${'2'.repeat(16)}-01`;
      const req = new Request(`${serviceClient('billing').baseUrl}/x`, {
        headers: {TraceParent: own, Tracestate: 'other=2'},
      });
      await withContext(callContext, () => fetch(req));
      expect(svc.received[0]!.headers.traceparent).toBe(own);
      expect(svc.received[0]!.headers.tracestate).toBe('other=2');
      expect(spans).toHaveLength(0);
    } finally {
      svc.stop();
    }
  });

  test('takes a Request, whose headers and body it sends', async () => {
    const svc = server();
    try {
      config.services = {billing: svc.url};
      const base = serviceClient('billing').baseUrl;
      const req = new Request(`${base}/charge`, {
        method: 'POST',
        headers: {'content-type': 'text/plain'},
        body: 'ten',
      });
      await withContext(callContext, () => fetch(req));
      expect(svc.received[0]).toMatchObject({
        path: '/charge',
        method: 'POST',
        body: 'ten',
        headers: {
          'content-type': 'text/plain',
          'x-encore-meta-ctx-plan': 'InBybyI',
        },
      });
    } finally {
      svc.stop();
    }
  });

  test('a redirect away from a service does not carry its Request Context', async () => {
    const third = server();
    const svc = server({
      '/away': () => Response.redirect(`${third.url}/landed`, 307),
      '/here': () => Response.redirect('/billing/landed', 303),
    });
    try {
      config.services = {billing: `${svc.url}/billing`};
      const billing = serviceClient('billing');
      const [away, here] = await withContext(callContext, () =>
        Promise.all([
          billing.fetch(`${svc.url}/away`, {
            method: 'PUT',
            body: 'payload',
            headers: {authorization: 'Bearer t'},
          }),
          billing.fetch(`${svc.url}/here`, {method: 'POST', body: 'form'}),
        ]),
      );
      expect(away.status).toBe(200);
      expect(here.status).toBe(200);
      expect([away.redirected, away.url]).toEqual([
        true,
        `${third.url}/landed`,
      ]);

      // 307 keeps the method and body, but not the credentials, fields or
      // trace, as a request made to the third party directly does not.
      const landed = third.received[0]!;
      expect(landed).toMatchObject({
        path: '/landed',
        method: 'PUT',
        body: 'payload',
      });
      expect(landed.headers.authorization).toBeUndefined();
      for (const name of Object.keys(landed.headers)) {
        expect(name).not.toStartWith('x-encore-meta-ctx-');
      }
      expect(landed.headers.traceparent).toBeUndefined();
      expect(landed.headers.tracestate).toBeUndefined();

      // 303 within the services turns into a GET, and still carries them.
      const within = svc.received.find(r => r.path === '/billing/landed')!;
      expect(within.method).toBe('GET');
      expect(within.body).toBe('');
      expect(within.headers['x-encore-meta-ctx-plan']).toBe('InBybyI');
      const first = svc.received.find(r => r.path === '/here')!;
      expect(within.headers.traceparent).toBe(first.headers.traceparent);
      expect(within.headers.traceparent).not.toBe(TRACEPARENT);
      expect(within.headers.tracestate).toBe('encore=rc,vendor=1');
      expect(spans).toHaveLength(2);
      expect(spans.find(s => s.name === 'POST')?.traceparent).toBe(
        within.headers.traceparent,
      );
    } finally {
      svc.stop();
      third.stop();
    }
  });

  test('a redirect away from a service keeps a traceparent the request carries', async () => {
    const third = server();
    const svc = server({
      '/away': () => Response.redirect(`${third.url}/landed`, 307),
    });
    try {
      config.services = {billing: svc.url};
      const own = `00-${'1'.repeat(32)}-${'2'.repeat(16)}-01`;
      await withContext(callContext, () =>
        serviceClient('billing').fetch('away', {headers: {traceparent: own}}),
      );
      expect(third.received[0]!.headers.traceparent).toBe(own);
    } finally {
      svc.stop();
      third.stop();
    }
  });

  test("a Request's body is streamed, so only a redirect that drops it is followed", async () => {
    const svc = server({
      '/again': () => Response.redirect('/landed', 307),
      '/other': () => Response.redirect('/landed', 303),
    });
    try {
      config.services = {billing: svc.url};
      const base = serviceClient('billing').baseUrl;
      const post = (path: string) =>
        new Request(`${base}${path}`, {method: 'POST', body: 'upload'});
      const res = await withContext(callContext, () => fetch(post('/other')));
      expect(res.status).toBe(200);
      expect(svc.received.map(r => [r.method, r.path, r.body])).toEqual([
        ['POST', '/other', 'upload'],
        ['GET', '/landed', ''],
      ]);
      await expect(
        withContext(callContext, () => fetch(post('/again'))),
      ).rejects.toThrow('streamed body');

      // Its fetch policies go with it, those the runtime keeps on a Request.
      const sent = mock(globalThis.fetch);
      const real = globalThis.fetch;
      globalThis.fetch = sent as unknown as typeof globalThis.fetch;
      try {
        // Node's types have no `cache` or `mode`; its Request has them.
        const req = new Request(`${base}/other`, {
          cache: 'no-store',
          mode: 'same-origin',
        } as RequestInit);
        await withContext(callContext, () => fetch(req)).catch(() => {});
      } finally {
        globalThis.fetch = real;
      }
      const init = sent.mock.calls[0]![1] as Record<string, unknown>;
      expect(init.cache).toBe('no-store');
      expect(init.mode).toBe('same-origin');
    } finally {
      svc.stop();
    }
  });

  test('a redirect from a third party to a service carries the context there', async () => {
    const svc = server();
    const third = server({
      '/hop': () => Response.redirect(`${svc.url}/billing/landed`, 302),
    });
    try {
      config.services = {billing: `${svc.url}/billing`};
      serviceClient('billing');
      const res = await withContext(callContext, () =>
        fetch(`${third.url}/hop`),
      );
      expect(res.status).toBe(200);
      no(third.received[0]!);
      const landed = svc.received[0]!;
      expect(landed.path).toBe('/billing/landed');
      expect(landed.headers['x-encore-meta-ctx-plan']).toBe('InBybyI');
      expect(landed.headers.traceparent).toBe(TRACEPARENT);
      expect(spans).toHaveLength(0);
    } finally {
      svc.stop();
      third.stop();
    }
  });

  test("an option set to undefined leaves the Request's own", async () => {
    const svc = server();
    try {
      config.services = {billing: svc.url};
      const base = serviceClient('billing').baseUrl;
      const req = new Request(`${base}/charge`, {method: 'PUT', body: 'ten'});
      await withContext(callContext, () =>
        fetch(req, {body: undefined, method: undefined}),
      );
      expect(svc.received[0]).toMatchObject({method: 'PUT', body: 'ten'});
    } finally {
      svc.stop();
    }
  });

  test("a redirect without Request Context is fetch's own", async () => {
    const third = server();
    const svc = server({
      '/away': () => Response.redirect(`${third.url}/landed`, 302),
    });
    try {
      config.services = {billing: svc.url};
      const res = await serviceClient('billing').fetch('/away');
      expect(res.redirected).toBe(true);
      expect(third.received[0]!.path).toBe('/landed');
    } finally {
      svc.stop();
      third.stop();
    }
  });

  test('traces generated HTTP and GraphQL once, even with an already wrapped fetch', async () => {
    const svc = server({
      '/users/secret': () => Response.json({code: 'not_found'}, {status: 404}),
      '/graphql': () => Response.json({data: {user: {id: 1}}}),
    });
    try {
      config.services = {billing: svc.url};
      const billing = service('billing');
      const options = {fetch};
      await withContext(callContext, async () => {
        await expect(
          billing.json(options, undefined, {
            method: 'GET',
            path: '/users/secret',
            query: [['token', 'secret']],
          }),
        ).rejects.toMatchObject({code: 'not_found'});
        expect(
          await billing.graphql(
            options,
            undefined,
            '/graphql',
            'query { user { id } }',
            {},
            'user',
          ),
        ).toEqual({id: 1});
      });
      expect(spans.map(s => s.traceparent)).toEqual(
        svc.received.map(r => r.headers.traceparent),
      );
      expect(spans.map(s => [s.name, s.kind, s.status, s.attributes])).toEqual([
        [
          'GET',
          SpanKind.CLIENT,
          SpanStatusCode.ERROR,
          {
            'http.request.method': 'GET',
            'http.response.status_code': 404,
          },
        ],
        [
          'POST',
          SpanKind.CLIENT,
          SpanStatusCode.UNSET,
          {
            'http.request.method': 'POST',
            'http.response.status_code': 200,
          },
        ],
      ]);
    } finally {
      svc.stop();
    }
  });

  test('traces HTTP on a shared origin regardless of path or routing override', async () => {
    const svc = server();
    try {
      config.services = {
        billing: `${svc.url}/billing/`,
        catalog: `${svc.url}/catalog`,
      };
      const billing = serviceClient('billing');
      const catalog = env.service('catalog').url;
      await withContext(callContext, async () => {
        await fetch(new URL(`${env.service('billing').url}/invoices`));
        await fetch(`${svc.url}/unknown`);
        await billing.fetch('/invoices', {
          headers: {'X-Encore-Service': 'catalog'},
        });
        await service('billing').empty({baseUrl: catalog}, undefined, {
          method: 'GET',
          path: '/items',
        });
      });
      expect(svc.received.map(r => r.path)).toEqual([
        '/billing/invoices',
        '/unknown',
        '/billing/invoices',
        '/catalog/items',
      ]);
      expect(svc.received[2]!.headers['x-encore-service']).toBe('catalog');
      expect(spans.map(s => s.traceparent)).toEqual(
        svc.received.map(r => r.headers.traceparent),
      );
      expect(spans.map(s => [s.kind, s.parent, s.attributes])).toEqual(
        Array.from({length: 4}, () => [
          SpanKind.CLIENT,
          SPAN_ID,
          {
            'http.request.method': 'GET',
            'http.response.status_code': 200,
          },
        ]),
      );
    } finally {
      svc.stop();
    }
  });

  test('ends a failed fetch without recording the error message or an invented status', async () => {
    config.services = {billing: 'http://127.0.0.1:1'};
    const base = serviceClient('billing').baseUrl;
    const err = new Error(`${base}/private?token=secret`);
    const send = wrapFetch((async () => {
      throw err;
    }) as unknown as typeof globalThis.fetch);
    await expect(
      withContext(callContext, () =>
        send(`${base}/private`, {method: 'PRIVATE_TOKEN'}),
      ),
    ).rejects.toBe(err);
    expect(spans).toHaveLength(1);
    expect(spans[0]).toMatchObject({
      name: 'HTTP',
      status: SpanStatusCode.ERROR,
      events: 0,
    });
    expect(spans[0]!.attributes).toEqual({'http.request.method': '_OTHER'});
  });

  test('does not start a span without a valid sampled parent', async () => {
    const svc = server();
    try {
      config.services = {billing: svc.url};
      const billing = serviceClient('billing');
      const parent = trace.getSpanContext(callContext)!;
      await billing.fetch('/rootless');
      await withContext(
        trace.setSpanContext(callContext, {...parent, spanId: '0'.repeat(16)}),
        () => billing.fetch('/invalid'),
      );
      await withContext(
        trace.setSpanContext(callContext, {
          ...parent,
          traceFlags: TraceFlags.NONE,
        }),
        () => billing.fetch('/unsampled'),
      );
      expect(spans).toHaveLength(0);
      expect(svc.received.map(r => r.headers.traceparent)).toEqual([
        undefined,
        undefined,
        `00-${TRACE_ID}-${SPAN_ID}-00`,
      ]);
    } finally {
      svc.stop();
    }
  });

  test("is a typeof fetch, with the global fetch's members", () => {
    for (const key of Object.getOwnPropertyNames(globalThis.fetch)) {
      expect(key in fetch).toBe(true);
    }
  });
});

describe('serviceClient', () => {
  test('joins paths with one slash and takes absolute URLs as they are', () => {
    config.services = {users: 'http://127.0.0.1:4000/users/'};
    expect(serviceClient('users').baseUrl).toBe('http://127.0.0.1:4000/users');
  });

  test('throws for an unknown service', () => {
    config.services = {};
    expect(() => serviceClient('nope')).toThrow('unknown service');
  });
});
