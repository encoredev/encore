# cron

One app, written once per language (`go/`, `ts/`, `py/`, `rs/`), that
declares cron jobs with the cron API every SDK provides. None is declared to
run locally, so nothing runs them on schedule: `cron.rs` runs each app with `encore run`, triggers its
jobs with `encore cron trigger`, as the platform runs them when they are due,
and checks what they did; `meta.rs` holds what the parser makes of the jobs to
`meta.expected`.

Each app is written in its language's usual web framework (`net/http`,
Express, FastAPI, axum) and has one service, `jobs`, exposed on the gateway
`api` at `/` (the gateway's `encore.gateway.json` in a `gateway/` directory
of its own), with a database, `jobs`, whose migration `1_create_tables.up.sql`
creates:

- `runs (execution TEXT PRIMARY KEY, trigger TEXT NOT NULL)`

## Jobs

| Job | Title | Schedule | Path | What it does when run |
|---|---|---|---|---|
| `record-run` | Record a run | every hour | `POST /jobs/record` | inserts the run's id, from the request's `x-encore-cron-execution` header, and its `x-encore-cron-trigger` header into `runs`, ignoring a row already there (`ON CONFLICT DO NOTHING`); answers 200 `{}` |
| `nightly` | Nightly | the cron expression `0 3 * * *` | `POST /jobs/nightly` | answers 200 `{}` |
| `failing` | Always fails | every hour | `POST /jobs/fail` | answers 500 `{"error": "failed"}` |

## Requests

| Request | Response |
|---|---|
| `GET /runs` | `{"runs": [{"execution", "trigger"}, ...]}`: every row of `runs`, by `execution` |

JSON is compared with its keys sorted and without whitespace. Answer JSON
without a trailing newline.
