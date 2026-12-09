# basics

One app, written once per language (`go/`, `ts/`, `py/`, `rs/`), that uses
each resource every SDK provides. The smoke tests run `encore check` on each
with [`check.txt`](check.txt), and hold every language to the same
[`check.expected`](check.expected). A change that makes one language behave
differently fails that language's test.

Each app is written in its language's usual web framework (`net/http`,
Express, FastAPI, axum) and has:

- **An exposed service, `basics`**, on the gateway `api` at `/`, with:
  - a database, `basics`, whose migration `1_create_tables.up.sql` creates
    `users (name TEXT PRIMARY KEY)` and `events (id TEXT PRIMARY KEY)`;
  - a bucket, `files`;
  - a topic, `events`, with messages `{"id": string}`, and a subscription to
    it, `record-events`, that inserts each message's `id` into `events`;
  - a cache cluster, `cache`, holding the counter.
- **An internal service, `greeter`**, not exposed, with:
  - a secret of its own, `Greeting`, which the test sets to `Hello`;
  - `GET /greet/{name}`, answering `{"greeting": "<Greeting>, <name>!"}`.

The Rust app declares the topic `events`, and its message, in a module of
their own (`basics/src/topics.rs`), which `main.rs` subscribes to and
publishes to: what the parser makes of it (`meta.expected`) depends on
finding a resource outside the crate's root, and resolving a reference to it
from another module.

The `basics` service answers:

| Request | Response |
|---|---|
| `POST /users/{name}` | inserts the user; `{"added": name}` |
| `GET /users/{name}` | `{"name": name}`, or 404 `{"error": "user not found"}` |
| `PUT /files/{name}` | writes the body as the object; `{"name": name, "size": <bytes>}` |
| `GET /files/{name}` | the object's content |
| `POST /events/{id}` | publishes `{"id": id}` to `events`; `{"published": id}` |
| `GET /events/{id}` | `{"received": id}` once the subscription recorded it, else 404 `{"error": "event not received"}` |
| `POST /counter` | increments the counter; `{"count": <the new value>}` |
| `GET /greetings/{name}` | calls `greeter`'s `GET /greet/{name}`, and answers what it does |
| `POST /slow/{id}` | sets the cache's `slow:{id}`, then holds the request until the service is asked to stop (the SDK's shutdown begins), or ten minutes pass; `{"slow": id, "stopping": <whether it was asked>}` |
| `GET /slow/{id}` | `{"started": true}` once `POST /slow/{id}` set `slow:{id}`, else 404 `{"error": "not started"}` |

`check.txt` doesn't use `/slow`: the `encore run` smoke tests (`run.rs`)
send a request to it, wait until it has begun, and then stop the service,
for a reload, as the run quits, or as the app stops. The service must answer
the request first, with `"stopping": true`.

JSON is compared with its keys sorted and without whitespace, so neither
key order nor formatting needs to match between the languages.
