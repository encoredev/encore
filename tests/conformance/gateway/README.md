# gateway

One app, written once per language (`go/`, `ts/`, `py/`, `rs/`), whose
gateway has code: Middleware, written with the language's SDK, that every
request to the app passes through. The smoke tests run `encore check` on
each with [`check.txt`](check.txt), and hold every language to the same
[`check.expected`](check.expected).

Each app has:

- **`edge`**, a service hosting the app's gateway, `edge` (a `gateway`
  section in its `encore.service.json`), served with three Middleware, in this
  order:
  - **authenticate** takes a bearer token, `alice-token` for `alice` or
    `bob-token` for `bob`, and tells the service who the request is for in
    `x-user`, replacing whatever the client sent there. Any other request it
    answers `401`, with Encore's error for it: code `unauthenticated`, message
    `missing or unknown token`.
  - **moved** answers `/users/old` with a `308` to `/users/me`.
  - **billing** logs each request once it is done, with its user.
- **`users`**, a service serving `/users/*` on the gateway, which answers
  `{"path": <the path it was sent>, "user": <its x-user>}`.

See [`ts/README.md`](ts/README.md) and [`rs/README.md`](rs/README.md) for how
those two are built, and to run one by hand.

JSON is compared with its keys sorted and without whitespace, so neither
key order nor formatting needs to match between the languages.
