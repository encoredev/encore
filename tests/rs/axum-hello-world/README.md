# axum-hello-world

A minimal Encore **Rust** service built on [axum](https://github.com/tokio-rs/axum),
used as a fixture for the parser and the local run orchestrator. It declares a
SQL database (`helloworld`, migrated from `./migrations`) and an object-storage
bucket (`uploads`). Under `encore run` the database runs on a local Postgres
cluster and the bucket is served by the built-in GCS emulator.

## Endpoints

- `GET /` — greets the most recently added user (or the world).
- `POST /users/{name}` — insert a user.
- `PUT /files/{name}` — store the request body as object `{name}`.
- `GET /files/{name}` — return the object's contents.
- `DELETE /files/{name}` — remove the object.

Axum middleware uses `encore::telemetry::http::start_span` to continue
incoming traces. `GET /` runs its SQL query in a child `load greeting` span
from `encore::telemetry::tracer`. `with_context` activates each span while
polling its future so resource spans inherit the right parent.
`POST /users/{name}` logs `adding user` with Encore's logger and records user
metrics with `encore::metrics`. Use `encore trace list` and
`encore trace get <id>` to inspect the spans.

## Try it

```sh
encore run
# then, against the service's address:
curl -X POST localhost:<port>/users/ada
curl localhost:<port>/                       # Hello, ada!
curl -X PUT --data-binary @photo.png localhost:<port>/files/photo.png
curl localhost:<port>/files/photo.png --output got.png
```

`encore check < check.txt` runs the routes above.
