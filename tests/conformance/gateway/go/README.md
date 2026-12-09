# gateway (Go)

A Go app whose gateway has code: a test fixture for gateway Middleware in
Encore's local run, the Go counterpart of [`../ts`](../ts) and
[`../rs`](../rs). `tests/go/gateway` is a larger Go app with gateway
Middleware, which also covers Request Context.

- `edge` is a service hosting the app's gateway, also named `edge` (a `gateway` section in
  its `encore.service.json`). Its `main` serves the gateway with three
  `gateway.Middleware` (`sdk.encore.dev/v2/gateway`),
  `gateway.Serve(authenticate, moved, billing)`:
  - `authenticate` takes a bearer token (`alice-token` or `bob-token`), tells
    the service who the request is for in `x-user`, replacing what the client
    sent, and answers the others `401`;
  - `moved`, matching `gateway.Path("/users/old")`, answers it with a `308` to
    `/users/me`;
  - `billing` logs each request once it is done, with its user, in its
    `OnComplete` hook.
- `users` serves `/users/*` on the gateway, answering with the path it was sent
  and its `x-user`. It is a plain `net/http` server.

## Running

Build the SDK core and its gateway variant first (`cargo xtask
build-go-runtime` from the repository root), then `encore run` here.

```sh
gw=http://127.0.0.1:4000   # the gateway's address, as encore run prints it
curl -i $gw/users/me                                          # 401, from authenticate
curl -i -H 'Authorization: Bearer alice-token' $gw/users/me   # 200, for alice
```

`encore check < ../check.txt` runs the same requests against a fresh instance.
