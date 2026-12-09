# gateway (Python)

A Python app whose gateway has code: a test fixture for gateway Middleware in
Encore's local run, the Python counterpart of [`../ts`](../ts) and
[`../rs`](../rs). `tests/py/gateway` is its sibling for Request Context.

- `edge` is a service hosting the app's gateway, also named `edge` (a `gateway` section in
  its `encore.service.json`). Its `main.py` serves the gateway with three
  Middleware, `gateway.serve(Authenticate(), Moved(), Billing())`:
  - `Authenticate` takes a bearer token (`alice-token` or `bob-token`), tells
    the service who the request is for in `x-user`, replacing what the client
    sent (`req.set_header`), and answers the others `401`
    (`raise gateway.reject(...)`);
  - `Moved`, matching `/users/old`, answers it with a `308` to `/users/me`
    (`raise gateway.respond(...)`);
  - `Billing` logs each request once it is done, with its user, in its
    `on_complete` hook.
- `users` serves `/users/*` on the gateway with `encore.run`, answering with
  the path it was sent and its `x-user`. It is a plain ASGI app.

## Running

Build the Python runtime and its gateway variant first (`cargo xtask
build-py-runtime` from the repository root), then `encore run` here.

```sh
gw=http://127.0.0.1:4000   # the gateway's address, as encore run prints it
curl -i $gw/users/me                                          # 401, from Authenticate
curl -i -H 'Authorization: Bearer alice-token' $gw/users/me   # 200, for alice
```

`encore check < ../check.txt` runs the same requests against a fresh instance.
