# gateway (Python)

A Python app whose gateway has code: a test fixture for gateway Middleware and
Request Context in Encore's local run, the Python counterpart of
`tests/go/gateway`.

- `edge` is a service hosting the app's gateway, also named `edge` (a
  `gateway` section in its `encore.service.json`). Its `main.py` declares the `user` Request Context
  field, `reqctx.Field[User]("user")`, and serves the gateway with two
  Middleware, `gateway.serve(Authenticate(), Billing())`:
  - `Authenticate` takes a bearer token (`alice-token` or `bob-token`), sets
    the `user` field for the requests it lets through (`req.set`), and
    answers the others `401`;
  - `Billing` logs each request once it is done, with the user its Request
    Context names, in its `on_complete` hook.
- `users` serves `/users/*` on the gateway with `encore.run`, answering with
  the path it was sent and the user the request's context names
  (`reqctx.Field[User].named("user")`). It is a plain ASGI app.

## Running

Build the Python runtime and its gateway variant first (`cargo xtask
build-py-runtime` from the repository root), then `encore run` here.

```sh
gw=http://127.0.0.1:4000   # the gateway's address, as encore run prints it
curl -i $gw/users/me                                   # 401, from Authenticate
curl -i -H 'Authorization: Bearer alice-token' $gw/users/me   # 200, for alice
```

`encore check < check.txt` runs the same requests against a fresh instance.
