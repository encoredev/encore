# Invalid cron schedule

A cron job's schedule is missing, specifies both `every` and `schedule`, or uses an unsupported interval or cron expression.

## Why this happens

Encore translates each cron job into cloud scheduler rules (such as AWS EventBridge / Cloud Scheduler) and enforces a portable subset of scheduling rules at parse time:

- **Exactly one schedule mode**: a cron job must specify *either* `every` (fixed interval) *or* `schedule` (5-field cron expression) — never neither and never both.
- **`every` constraints**: must be a compile-time constant, a positive multiple of **60 seconds** (1 minute), at most **24 hours**, and must **evenly divide 24 hours** (1440 minutes) so occurrences align cleanly on midnight UTC without drifting across days. Valid examples include `1m`, `5m`, `10m`, `15m`, `30m`, `1h`, `2h`, `3h`, `4h`, `6h`, `8h`, `12h`, `24h`; intervals like `90s`, `45m`, or `7h` are rejected.
- **`schedule` constraints**: must be a standard **5-field** cron expression (`minute hour day-of-month month day-of-week`) as a string literal — 6-field (seconds) expressions and non-standard macros are rejected.

## How to fix

1. Specify only one of `every` or `schedule` (remove the other if both are set).
2. If using `every`, pick a duration in whole minutes that divides 24 hours evenly (the diagnostic message suggests the nearest valid divisors).
3. If using `schedule`, write a valid 5-field UTC cron expression (for example, `"0 4 * * *"` for 04:00 UTC daily or `"*/15 * * * *"` for every 15 minutes).

## Workarounds

- **Sub-minute or irregular intervals (e.g., every 30 seconds or every 45 minutes)**: cron schedulers have a 1-minute floor and 24-hour alignment. Run a background Worker (`workers` in `encore.service.json`) with a timer loop that checks `shutdown` signals, or schedule a cron job at a valid divisor (such as every `15m`) and guard execution with a timestamp stored in Postgres or Redis.
- **Triggering a job manually during development**: run `encore cron trigger <name>` (or set `runIn: { local: true }` / `RunIn: cron.RunIn{Local: true}` / `run_in={"local": True}` / `.run_in_local(true)` to run on schedule during `encore run`).

## Related

- [ENC0004: Invalid resource binding](https://encore.dev/docs/errors/ENC0004) — cron jobs must be declared at module scope inside a service
- [ENC0053: Cron job or main-process subscription in a worker-only service](https://encore.dev/docs/errors/ENC0053) — cron jobs require a service with a main HTTP process
- [ENC0042: Gateway service declares endpoints or cron jobs](https://encore.dev/docs/errors/ENC0042) — gateway services cannot declare cron jobs
