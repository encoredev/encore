# gateway (Go)

A Go app whose gateway has code: a test fixture for gateway Middleware,
Request Context and the propagation check in Encore's local run.

- `edge` is a service hosting the app's gateway, also named `edge` (a
  `gateway` section in its `encore.service.json`). Its `main` serves the gateway with three
  Middleware, `gateway.Serve(authenticate, limit, billing)`:
  - `authenticate` takes a bearer token (`alice-token` or `bob-token`), sets
    the `auth.User` Request Context field for the requests it lets through,
    and answers the others `401`;
  - `rate-limit` lets each user make 3 requests a minute, counted in this
    process, and answers the fourth `429`, with `Retry-After`;
  - `billing` logs each request once it is done, in its `OnComplete` hook.
- `users` serves `/users/*` on the gateway. `GET /users/me` reads the user
  from the request's context and calls `billing` through
  `clients.Transport(nil)`, which records a client span and propagates the
  trace and Request Context. `GET /users/broken` calls `billing`
  with `http.DefaultClient` and no context: billing sees no user, and the
  run proxy reports the call as `untraced`.
- `billing` answers `GET /charge` with the user its call's Request Context
  names, and `401` without one. It is not exposed on the gateway.
- `auth` is shared code declaring the field:
  `reqctx.NewField[UserInfo]("user", reqctx.FieldConfig{PubSub: true})`.

`users` and `billing` wrap their routers in `tracing.Middleware`, which
records server spans and extracts the incoming trace and Request Context.
`edge` adds `user.id` to the gateway span with `gateway.Request.SetAttributes`.

`users` exposes its endpoints on `edge` with the rules of its `api.expose`,
`{ "gateway": "edge", "path": "/users" }` and `/users/{*rest}`: a gateway a
service hosts takes the service's name.

## Running

Run `cargo xtask build-go-runtime` from the repository root, then
`encore run` here.

```sh
gw=http://127.0.0.1:4000   # the gateway's address, as encore run prints it
curl -i $gw/users/me                                           # 401, from authenticate
curl -i $gw/users/me -H 'Authorization: Bearer alice-token'    # 200: alice, billed as alice
curl -i $gw/users/broken -H 'Authorization: Bearer alice-token' # billing saw no one
for i in 1 2 3 4; do curl -s -o /dev/null -w '%{http_code}\n' $gw/users/me -H 'Authorization: Bearer bob-token'; done  # 200 200 200 429
```

`encore check < check.txt` runs the same requests against a fresh instance.
