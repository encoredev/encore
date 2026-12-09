// Serves `/users/*`, answering with the path it was sent and the user the
// gateway's `Authenticate` Middleware said the request is for.

import {createServer} from 'node:http';

const server = createServer((req, res) => {
  res.setHeader('content-type', 'application/json');
  res.end(
    JSON.stringify({path: req.url, user: req.headers['x-user'] ?? null}),
  );
});

// Encore's local run sets ENCORE_LISTEN_ADDR to the "host:port" to bind;
// standalone, port 3000.
const addr = process.env.ENCORE_LISTEN_ADDR ?? '127.0.0.1:3000';
const sep = addr.lastIndexOf(':');
server.listen(Number(addr.slice(sep + 1)), addr.slice(0, sep));
