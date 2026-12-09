# gateway (Rust)

A Rust app whose gateway has code: a test fixture for gateway Middleware in
Encore's local run, the Rust counterpart of `tests/go/gateway`,
`tests/py/gateway` and [`../ts`](../ts).

- `edge` is a service hosting the app's gateway, also named `edge` (a `gateway` section in
  its `encore.service.json`). Its Middleware implement the Gateway Core's own
  `Middleware` trait (`encore::gateway`, with `encore-dev`'s `gateway`
  feature), and `main` serves the gateway with three of them:
  - `authenticate` takes a bearer token (`alice-token` or `bob-token`), tells
    the service who the request is for in `x-user`, replacing what the client
    sent, and answers the others `401`;
  - `moved` answers `/users/old` with a `308` to `/users/me`;
  - `billing` logs each request once it is done, with its user, in its
    `on_complete` hook.
- `users` serves `/users/*` on the gateway, answering with the path it was sent
  and its `x-user`. It is a plain HTTP server on the standard library.

The fixture is a Cargo workspace of its own, so that the repository's does not
build every crate with `encore-dev`'s `gateway` feature.

## Running

`encore run` here, then:

```sh
gw=http://127.0.0.1:4000   # the gateway's address, as encore run prints it
curl -i $gw/users/me                                          # 401, from authenticate
curl -i -H 'Authorization: Bearer alice-token' $gw/users/me   # 200, for alice
```

`encore check < ../check.txt` runs the same requests against a fresh instance.
