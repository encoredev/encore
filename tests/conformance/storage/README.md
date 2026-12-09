# storage

One app, written once per language (`go/`, `ts/`, `py/`, `rs/`), that uses
the object storage, Postgres and Redis APIs every SDK provides, beyond the
reads and writes [`basics`](../basics) covers. The smoke tests run
`encore check` on each with [`check.txt`](check.txt), and hold every language
to the same [`check.expected`](check.expected).

Each app is written in its language's usual web framework (`net/http`,
Express, FastAPI, axum) and has one service, `storage`, exposed on the gateway
`api` at `/` (the gateway's `encore.gateway.json` in a `gateway/` directory
of its own), with:

- a versioned bucket, `files`, and a public bucket, `public-files`;
- a database, `storage`, whose migration `1_create_items.up.sql` creates
  `items (name TEXT PRIMARY KEY)`;
- a Redis database, `cache`.

JSON is compared with its keys sorted and without whitespace, and an object's
`etag` and `version` are redacted. Answer JSON without a trailing newline.

## Object storage

| Request | Response |
|---|---|
| `PUT /objects/{name}` | uploads the body, with the request's `Content-Type`; then answers the object's attributes, read back with `attrs`: `{"name", "size", "content_type", "etag", "version"}` |
| `PUT /objects/{name}?if_not_exists=true` | uploads only if there is no such object; if there is, 412 `{"error": "precondition failed"}` |
| `GET /objects/{name}` | the object's content, or 404 `{"error": "object not found"}` |
| `GET /objects/{name}/exists` | `{"exists": bool}` |
| `GET /objects?prefix={p}` | `{"objects": [{"name", "size"}, ...]}`, the objects whose names start with `p`, sorted by name |
| `POST /objects/{name}/replace` | reads the object's attributes, then uploads the body if it still matches them (upload if-match); `{"replaced": true}` |
| `POST /objects/{name}/replace-stale` | reads the object's attributes, uploads `changed` without a condition, then uploads the body if-match the attributes read first: 412 `{"error": "precondition failed"}` |
| `POST /objects/{name}/aborted-upload` | starts a streaming upload to the object, writes `partial` 10 000 times to it (70 000 bytes, more than an upload holds before it sends), and aborts it; `{"aborted": true}`. The object is left as it was. Go aborts with `Writer.Abort`; TypeScript (`uploadStream`), Python (`upload_stream`) and Rust (`UploadBody::chunks`) have no abort of their own, and abort when the stream they read fails, as it does after that part |
| `POST /objects/{name}/every-byte` | uploads the 256 byte values, 0 to 255, once each; downloads the object and answers `{"size": <its size>, "same": <it holds what was uploaded>}` |
| `POST /objects/{name}/large` | uploads 9 MiB and 17 bytes, streamed 64 KiB at a time (byte `i` is `i % 251`), more than one part of an upload made in parts (8 MiB each, on S3); then answers as `every-byte` does |
| `DELETE /objects/{name}` | removes the object if-match its current attributes; `{"removed": name}` |
| `GET /objects/{name}/signed-download` | makes a signed download URL, fetches it over HTTP, and answers `{"content": <what it got, as text>}` |
| `POST /objects/{name}/signed-upload` | makes a signed upload URL, PUTs the body to it over HTTP, downloads the object with the SDK, and answers `{"content": <its content, as text>}` |
| `POST /versions/{name}` | uploads `first`, keeps its version, uploads `second`, and answers `{"current": <the object's content>, "first": <the content of the version kept>}` |
| `POST /public/{name}` | uploads the body to `public-files`, fetches the object's public URL over HTTP, and answers `{"content": <what it got, as text>}` |

`check.txt` also holds objects to edge cases: an empty object, every byte
value and a large object, each read back by the app and downloaded through
the gateway (curl counts the bytes), and names a URL escapes (a space,
`åäö`, `%` and `+`), each uploaded, listed, downloaded and downloaded through
a signed URL.

## Postgres

| Request | Response |
|---|---|
| `POST /items/{name}` | inserts the item; `{"added": name}`, or 409 `{"error": "already exists"}` on a unique violation (told by its error code, not its message) |
| `GET /items/{name}` | `{"name": name}`, or 404 `{"error": "item not found"}` |
| `POST /items/{name}/commit` | in one transaction, inserts `{name}-1` and `{name}-2`, and commits; `{"committed": 2}` |
| `POST /items/{name}/rollback` | in one transaction, inserts `{name}`, and rolls it back; `{"rolled_back": true}` |
| `POST /items/{name}/read-only` | inserts `{name}` through a read handle (`read()`); answers `{"code": <the error's code>}`, which is `read_only_transaction` |

## Redis

Keys are the ones named here; each request uses its own.

| Request | Response |
|---|---|
| `POST /redis/string` | sets `s` to `hello`; answers `{"value": <get s>, "missing": <get missing-key>}`, the missing one `null` |
| `POST /redis/set-nx` | sets `nx` if absent, twice; `{"first": true, "second": false}` |
| `POST /redis/ttl` | sets `t` with a 100 second expiry, and `p` with none; `{"expiring": <ttl t is between 1 and 100>, "persistent": <ttl p>, "missing": <ttl of missing-key>}`: `true`, `-1`, `-2` |
| `POST /redis/list` | pushes `a`, `b`, `c` to the head of `l` (LPUSH); `{"list": <LRANGE l 0 -1>}` |
| `POST /redis/hash` | sets `f1` to `v1` and `f2` to `v2` in `h`; `{"hash": <HGETALL h>}` |
| `POST /redis/set` | adds `x`, `y` and `x` to `st`; `{"members": <SCARD>, "has_x": true, "has_z": false}` |
| `POST /redis/sorted-set` | adds `a` (score 2), `b` (1) and `c` (3) to `z`; `{"ranked": <ZRANGE z 0 -1>, "score_of_a": <ZSCORE z a, as an integer>}` |
| `POST /redis/transaction` | in one transaction (MULTI/EXEC), increments `tx` by 1 and then by 2; `{"results": <the two replies>}` |
