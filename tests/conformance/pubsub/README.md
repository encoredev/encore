# pubsub

One app, written once per language (`go/`, `ts/`, `py/`, `rs/`), that uses
the pub/sub APIs every SDK provides, beyond the publish and delivery
[`basics`](../basics) covers: attributes, retries, ordered delivery,
publishing from a subscription, and a message whose field is named
differently in code than on the wire. The smoke tests run `encore check` on each
with [`check.txt`](check.txt), and hold every language to the same
[`check.expected`](check.expected).

Each app is written in its language's usual web framework (`net/http`,
Express, FastAPI, axum) and has one service, `pubsub`, exposed on the gateway
`api` at `/` (the gateway's `encore.gateway.json` in a `gateway/` directory
of its own), with a database, `pubsub`, whose migration
`1_create_tables.up.sql` creates:

- `events (id TEXT PRIMARY KEY, kind TEXT)`
- `flaky (id TEXT PRIMARY KEY, attempt INT NOT NULL)`
- `ordered (seq SERIAL PRIMARY KEY, n INT NOT NULL UNIQUE)`
- `orders (id TEXT PRIMARY KEY)`
- `notes (id TEXT PRIMARY KEY, text TEXT NOT NULL, tags JSONB NOT NULL)`

and these topics and subscriptions. Delivery is at least once, so every
insert a subscription makes ignores a row that is already there (`ON CONFLICT
DO NOTHING`). Subscriptions that are retried set their minimum and maximum
backoff to one second, so that the spec's retries finish quickly.

| Topic | Message | Subscription | What it does with a message |
|---|---|---|---|
| `events` | `{"id": string}` | `record-events` | inserts `id` into `events`, with `kind` the message's attribute `kind` (null if it has none) |
| `flaky` | `{"id": string}` | `flaky-handler`, at most 5 retries | fails on delivery attempts 1 and 2; on attempt 3, inserts `id` and the attempt into `flaky` |
| `ordered`, an ordered topic | `{"n": int}`, ordering key `k` | `record-ordered`, at most 5 retries | fails the first delivery of `n` = 2; otherwise inserts `n` into `ordered` |
| `chain` | `{"id": string}` | `forward` | publishes `{"id": "<id>-forwarded"}` to `events`, with the attribute `kind` = `forwarded` |
| `orders` | `{"order_id": string}`, its field named otherwise in code | `record-orders` | inserts `order_id` into `orders` |
| `notes` | `{"id": string, "text": string, "tags": {string: string}}` | `record-notes` | inserts `id`, `text` and `tags` into `notes` |

Failing means signalling failure the language's way: returning an error, or
throwing. Not panicking.

`orders`' message names its field as each language renames one: Go's
`OrderID` with the tag `json:"order_id"`, and Rust's `id` with
`#[serde(rename = "order_id")]`. Python's `order_id` is a Pydantic field with
the alias `orderId`, which the model is made with: Encore sends a model by
its fields' names, and decodes it by them too. A TypeScript interface's
fields can't be renamed, so it names it `order_id`.

`notes`' messages are what a message's strings may hold beyond plain ASCII.
Each app publishes the same one: its `text` is
`"ünïcödé 中文 🎉 \"quoted\" back\\slash\nnew line\ttab\u2028end"` (non-ASCII
letters, a character outside the Basic Multilingual Plane, quotes, a
backslash, a newline, a tab and a line separator), and its `tags` are
`{"__proto__": "p", "constructor": "c", "toString": "t"}`, the names of
JavaScript's `Object.prototype` and two of its members.

| Request | Response |
|---|---|
| `POST /events/{id}?kind={kind}` | publishes `{"id"}` to `events`, with the attribute `kind` when given; `{"published": id, "has_message_id": <the publish returned a non-empty message ID>}` |
| `GET /events/{id}` | `{"id", "kind"}` once `record-events` recorded it, else 404 `{"error": "not received"}` |
| `POST /flaky/{id}` | publishes `{"id"}` to `flaky`; `{"published": id}` |
| `GET /flaky/{id}` | `{"id", "attempt"}` once `flaky-handler` recorded it, else 404 `{"error": "not received"}` |
| `POST /ordered` | publishes `n` = 1 to 5 to `ordered`, in order, each with the ordering key `k`; `{"published": 5}` |
| `GET /ordered` | `{"order": <the n column, by seq>}` once all five are recorded, else 404 `{"error": "not received"}` |
| `POST /chain/{id}` | publishes `{"id"}` to `chain`; `{"published": id}` |
| `POST /orders/{id}` | publishes `{"order_id": id}` to `orders`; `{"published": id}` |
| `GET /orders/{id}` | `{"order_id": id}` once `record-orders` recorded it, else 404 `{"error": "not received"}` |
| `POST /notes/{id}` | publishes the note `{"id", "text", "tags"}` to `notes`; `{"published": id}` |
| `GET /notes/{id}` | `{"id", "text", "tags"}` once `record-notes` recorded it, else 404 `{"error": "not received"}` |

JSON is compared with its keys sorted and without whitespace. Answer JSON
without a trailing newline.
