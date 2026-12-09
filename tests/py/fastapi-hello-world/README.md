# fastapi-hello-world

A minimal Encore **Python** service built on [FastAPI](https://fastapi.tiangolo.com/)
and managed with [uv](https://docs.astral.sh/uv/), used as a fixture for the
parser and the local run orchestrator. It declares a SQL database (`helloworld`,
migrated from `./migrations`) and object-storage buckets (`uploads`, `public-uploads`,
and `versioned-uploads`). Under
`encore run` the database runs on a local Postgres cluster and the buckets are
served by the built-in GCS emulator.

The Python SDK supports uploads, downloads, metadata, existence checks, listing,
deletion, signed URLs, and public URLs.

`encore.run(app)` serves FastAPI, starts subscriptions, and traces requests.
`GET /` wraps its query in an `encore.tracing.span`; `encore trace list` and
`encore trace get <id>` show the spans. `POST /users/{name}` uses `encore.logs`
for the structured `adding user` record, correlated with its request span.

`GET /` counts greetings by whether the user was known; `encore metrics list`
shows the `greetings` counter.

## Structure

- `main.py` creates the application, registers handlers and routers, and calls `encore.run(app)`.
- `resources.py` declares the database, buckets and metric for Encore to discover.
- `dependencies.py` defines bucket selection and SQL and Redis reader/writer dependencies.
- `routers/objects.py` contains the object-storage router.
- `routers/postgres.py` contains the database and transaction examples.
- `routers/redis.py` stores and reads expiring text values using `redis_db`.
- `errors.py` maps storage exceptions to HTTP responses.

The SQL router injects `SqlReader` for `GET /` and `SqlWriter` for inserts and
transaction examples. These dependencies return `db.read()` and `db.write()`
handles backed by the shared database pool. SQL reader permissions and replica
routing are currently recorded but not enforced by the runtime.

## Endpoints

- `GET /` — greets the most recently added user (or the world).
- `POST /users/{name}` — insert a user.
- `POST /upload` — upload `hello.txt` with a fixed text payload.

The object endpoints accept a `name` query parameter, including keys containing
slashes. Most also accept `bucket=uploads`, `bucket=public-uploads`, or
`bucket=versioned-uploads`; the default is `uploads`.

| Endpoint | Usage |
| --- | --- |
| `PUT /objects` | Upload a raw byte body; optional `content_type` and `not_exists=true`. |
| `GET /objects` | List objects with optional `prefix` and `limit` (default 100). No name required. |
| `GET /objects/attrs` | Read object metadata, optionally selecting `version`. |
| `GET /objects/exists` | Check existence, optionally selecting `version`. |
| `GET /objects/content` | Download bytes with optional `version`, `offset`, and `length`. |
| `DELETE /objects` | Delete an object or selected `version`; returns 204. |
| `GET /objects/signed-upload-url` | Generate a PUT URL with optional `ttl` in seconds. |
| `GET /objects/signed-download-url` | Generate a GET URL with optional `ttl` in seconds. |
| `GET /objects/public-url` | Return a URL for an object in `public-uploads`. No bucket parameter. |

For example, using the service URL printed by `encore run`:

```sh
curl -X PUT "$BASE_URL/objects?name=hello.txt&content_type=text/plain" \
  -H 'Content-Type: application/octet-stream' --data-binary 'Hello!'
curl "$BASE_URL/objects/attrs?name=hello.txt"
curl "$BASE_URL/objects/content?name=hello.txt&offset=1&length=3"
curl "$BASE_URL/objects?prefix=hello&limit=10"
curl -X DELETE "$BASE_URL/objects?name=hello.txt"
```

For version-specific operations, upload to `bucket=versioned-uploads` and pass
the returned `version` to metadata, existence, download, or deletion requests.
For public URLs, upload to `bucket=public-uploads` first. Signed URLs default to
one hour and allow up to seven days. Signed PUT URL generation works locally,
but the emulator does not support uploading through those URLs.

Missing objects return 404, failed upload preconditions return 412, and SDK
argument errors return 400. Invalid HTTP parameter values return FastAPI's 422.
Interactive API documentation is available at `/docs`.

## Redis example

The Redis example uses the `rds` database declared in `resources.py`:

```sh
curl -X PUT "$BASE_URL/redis/values/greeting?ttl_seconds=60" \
  -H 'Content-Type: application/json' --data '{"value":"Hello, Redis!"}'
curl "$BASE_URL/redis/values/greeting"
```

Both calls return `{"value":"Hello, Redis!"}`. The PUT replaces any existing
value and resets its expiry; GET returns 404 after expiration or for a missing
key. `ttl_seconds` defaults to 60 and must be positive. FastAPI injects a
`RedisWriter` into PUT and a `RedisReader` into GET. These dependencies are
defined in `dependencies.py` using `redis_db.write()` and `redis_db.read()`.
The handlers call `db.string.set(..., ex=ttl_seconds)` and
`db.string.get[StoredValue](...)`. The `StoredValue` model handles
UTF-8 conversion through its `encode()` and `decode()` methods.

## Run

```sh
encore run
# or standalone:
uv run main.py
```

`uv` reads `pyproject.toml`, builds an environment (including the local Encore
pure Python SDK at `../../../sdk/py/infra`), and runs the service. The first run
resolves and installs dependencies; subsequent runs reuse the cached
environment.

Build the native runtime first with `cargo xtask build-py-runtime` from the
repository root. For `encore run`, configure `ENCORE_RUNTIMES_PATH` as described
in the [Python SDK development guide](../../../DEVELOPING.md#building-locally).

## Test object storage

From this directory, run `encore test` (or `encore-alpha test` when using the
local development wrapper). The tests upload text, empty, and binary payloads
through the real Python SDK and native extension, checking the returned object
attributes and that downloading returns identical bytes. They also cover metadata,
existence, deletion, ranges, preconditions, listing limits and cleanup, signed URL
generation, signed downloads, and public downloads. Signed upload PUT requests
are not implemented by the emulator, so that operation is tested only through
URL generation. Encore provisions isolated test storage and removes it afterward.
