# cron (Go)

The Go app of the [`cron`](../README.md) conformance spec: cron jobs declared
with `sdk.encore.dev/v2/cron`, triggered by `cron.rs` with `encore cron trigger`,
as are [`../ts`](../ts), [`../py`](../py) and [`../rs`](../rs).

- `jobs` is the one service, exposed on the gateway `api` at `/`. It is a
  plain `net/http` server, which declares the jobs `record-run`, `nightly` and
  `failing`, and the database `jobs` with its migrations.
- A job runs as a `POST` of its path, which the server routes from the job's
  `Path`, as `cron.NewJob`'s doc suggests.

## Running

Build the SDK core first (`cargo xtask build-go-runtime` from the repository
root), then `encore run` here, and run a job with `encore cron trigger
record-run`.
