# cron (Python)

The Python app of the [`cron`](../README.md) conformance spec: one FastAPI
service, `jobs`, exposed on the gateway `api` (`gateway/`), with the cron
jobs `record-run`, `nightly` and `failing`, and the database `jobs`.

- A `cron.Job` is a declaration only: it names the path, and the job's POST
  route is an ordinary FastAPI route on that path.
- A run's id and why it runs are the headers `cron.IDEMPOTENCY_KEY_HEADER`
  and `cron.TRIGGER_HEADER`.

## Running

Build the Python runtime first (`cargo xtask build-py-runtime` from the
repository root), then `encore run` here, and run a job with `encore cron
trigger <name>`.
