# gateway (TypeScript)

A TypeScript app whose gateway has code: a test fixture for gateway Middleware
in Encore's local run, the TypeScript counterpart of `tests/go/gateway` and
`tests/py/gateway`.

- `edge` is a service hosting the app's gateway, also named `edge` (a `gateway` section in
  its `encore.service.json`). Its `main.ts` serves the gateway with three
  Middleware, `gateway.serve(new Authenticate(), moved, new Billing())`:
  - `Authenticate` takes a bearer token (`alice-token` or `bob-token`), tells
    the service who the request is for in `x-user`, replacing what the client
    sent, and answers the others `401`;
  - `moved`, a plain object, answers `/users/old` with a `308` to
    `/users/me`;
  - `Billing` logs each request once it is done, with its user, in its
    `onComplete` hook.
- `users` serves `/users/*` on the gateway, answering with the path it was sent
  and its `x-user`. It is a plain `node:http` server.

Both run on Node, which runs their `.ts` files as they are.

## Running

Build the TypeScript runtime, its gateway variant and the SDK's `dist/` first
(`cargo xtask build-ts-runtime` from the repository root), install `edge`'s
dependencies (`npm install` in `edge/`), then `encore run` here.

```sh
gw=http://127.0.0.1:4000   # the gateway's address, as encore run prints it
curl -i $gw/users/me                                          # 401, from Authenticate
curl -i -H 'Authorization: Bearer alice-token' $gw/users/me   # 200, for alice
```

`encore check < ../check.txt` runs the same requests against a fresh instance.
