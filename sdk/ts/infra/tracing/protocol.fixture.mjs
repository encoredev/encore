import assert from 'node:assert/strict';
import {once} from 'node:events';
import {createServer} from 'node:http';
import {connect, createServer as createHTTP2Server} from 'node:http2';
import {buffer} from 'node:stream/consumers';
import {begin, completed} from '@encore.dev/sdk/shutdown';
import {instrumentHTTP as nodeHTTP} from '@encore.dev/sdk/tracing/node';

const request = {
  operationName: 'GetOrder',
  query: 'query GetOrder { order(id: "synthetic") { id } }',
};
const order = {id: 'synthetic'};
const graphql = {data: {order}};
const requests = {};

async function respond(method, url, readJSON) {
  const {pathname} = new URL(url, 'http://127.0.0.1');
  if (method === 'GET' && pathname === '/orders/synthetic') return order;
  assert.equal(method, 'POST');
  assert.equal(pathname, '/graphql');
  assert.deepEqual(await readJSON(), request);
  return graphql;
}

function headers(row, port) {
  const traceId = (Object.keys(requests).length + 1)
    .toString(16)
    .padStart(32, '0');
  requests[row] = {port, traceId};
  return {
    traceparent: `00-${traceId}-1234567890abcdef-01`,
    'user-agent': 'AGENT_SECRET',
  };
}

async function httpRequests(wrapper, port) {
  const base = `http://127.0.0.1:${port}`;
  const get = await fetch(`${base}/orders/synthetic?token=QUERY_SECRET`, {
    headers: {...headers(`${wrapper} GET`, port), connection: 'close'},
  });
  assert.equal(get.status, 200);
  assert.deepEqual(await get.json(), order);
  const post = await fetch(`${base}/graphql`, {
    method: 'POST',
    headers: {
      ...headers(`${wrapper} GraphQL`, port),
      'content-type': 'application/json',
      connection: 'close',
    },
    body: JSON.stringify(request),
  });
  assert.equal(post.status, 200);
  assert.deepEqual(await post.json(), graphql);
}

async function listen(server) {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server.address().port;
}

async function close(server) {
  const closed = once(server, 'close');
  server.close();
  await closed;
}

// Uncompressed gRPC envelopes for a protobuf message with string id = 1.
const getOrderFrame = Buffer.from('000000000b0a0973796e746865746963', 'hex');
const orderFrame = Buffer.from('00000000070a05666f756e64', 'hex');

async function grpcRequest() {
  const server = createHTTP2Server(
    nodeHTTP(async (req, res) => {
      assert.equal(req.httpVersion, '2.0');
      assert.equal(req.method, 'POST');
      assert.equal(req.url, '/orders.Orders/Get');
      assert.equal(req.headers['content-type'], 'application/grpc');
      assert.deepEqual(await buffer(req), getOrderFrame);
      res.setHeader('content-type', 'application/grpc');
      res.addTrailers({'grpc-status': '0'});
      res.end(orderFrame);
    }),
  );
  const port = await listen(server);
  const client = connect(`http://127.0.0.1:${port}`);
  try {
    const stream = client.request({
      ':method': 'POST',
      ':path': '/orders.Orders/Get',
      'content-type': 'application/grpc',
      te: 'trailers',
      ...headers('Node gRPC', port),
    });
    let trailers;
    stream.once('trailers', headers => {
      trailers = headers;
    });
    const response = Promise.all([once(stream, 'response'), buffer(stream)]);
    stream.end(getOrderFrame);
    const [[initial], payload] = await response;
    assert.equal(initial[':status'], 200);
    assert.equal(initial['content-type'], 'application/grpc');
    assert.equal(initial['grpc-status'], undefined);
    assert.deepEqual(payload, orderFrame);
    assert.equal(
      trailers?.['grpc-status'],
      '0',
      'missing or invalid gRPC status trailer',
    );
  } finally {
    client.destroy();
    await close(server);
  }
}

const node = createServer(
  nodeHTTP(async (req, res) => {
    const result = await respond(req.method, req.url, async () =>
      JSON.parse(await buffer(req)),
    );
    res.setHeader('content-type', 'application/json');
    res.end(JSON.stringify(result));
  }),
);
const port = await listen(node);
try {
  await httpRequests('Node', port);
} finally {
  await close(node);
}

if (typeof Bun !== 'undefined') {
  const {instrument} = await import('@encore.dev/sdk/tracing/bun');
  const staticResponse = new Response('static');
  const options = Object.freeze({
    hostname: '127.0.0.1',
    port: 0,
    routes: Object.freeze({
      '/orders/:id': (req, server) => {
        assert.equal(server, bun);
        assert.equal(req.params.id, 'synthetic');
        return Response.json(order);
      },
      '/graphql': Object.freeze({
        async POST(req) {
          return Response.json(
            await respond(req.method, req.url, () => req.json()),
          );
        },
      }),
      '/static': staticResponse,
      '/socket': (req, server) => {
        if (!server.upgrade(req)) return new Response(null, {status: 400});
      },
    }),
    fetch(req, server) {
      assert.equal(this, server);
      return new Response('Not found', {status: 404});
    },
    websocket: {
      message(ws, message) {
        ws.send(message);
      },
    },
  });
  const instrumented = instrument(options);
  assert.equal(instrumented.routes['/static'], staticResponse);
  const bun = Bun.serve(instrumented);
  try {
    await httpRequests('Bun Routes', bun.port);
    const missing = await fetch(new URL('/missing', bun.url), {
      headers: headers('Bun Fallback', bun.port),
    });
    assert.equal(missing.status, 404);
    assert.equal(await missing.text(), 'Not found');
    const staticResult = await fetch(new URL('/static', bun.url));
    assert.equal(await staticResult.text(), 'static');
    const socket = new WebSocket(`ws://127.0.0.1:${bun.port}/socket`, {
      headers: headers('Bun Upgrade', bun.port),
    });
    await once(socket, 'open');
    const message = once(socket, 'message');
    socket.send('echo');
    assert.equal((await message)[0].data, 'echo');
    const closed = once(socket, 'close');
    socket.close();
    await closed;
  } finally {
    bun.stop(true);
  }
}
await grpcRequest();
begin();
assert.equal(await completed(), 'success');
console.log(JSON.stringify(requests));
process.exit(0);
