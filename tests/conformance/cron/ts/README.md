# cron (TypeScript)

The TypeScript app for the [`cron`](..) spec: cron jobs, the counterpart of
the `go/`, `py/` and `rs/` apps.

`jobs` is an Express service, run with Bun, exposed on the gateway `api`
(`gateway/`) at `/`. It holds the database `jobs` and three `CronJob`s, each
of which names a plain Express route of the service as its `path`:

- `record-run`, `every: "1h"`, records each run in `runs`, by the execution
  id and the trigger Encore sends in its headers (`IDEMPOTENCY_KEY_HEADER`,
  `TRIGGER_HEADER`);
- `nightly`, `schedule: "0 3 * * *"`, does nothing;
- `failing`, `every: "1h"`, answers 500.

## Running

Install the dependencies (`bun install`), then `encore run` here, and run a
job with `encore cron trigger <name>`: nothing runs one on its own locally.
