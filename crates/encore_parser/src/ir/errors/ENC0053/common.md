# Cron job or main-process subscription in a worker-only service

A worker-only service (configured with `"api": false` in `encore.service.json`) declares a cron job or a Pub/Sub subscription without a `worker` option.

## Why this happens

Setting `"api": false` in `encore.service.json` tells Encore that the service has **no main HTTP process** — it runs only the background processes declared under `"workers"`:

```json
{
  "$schema": "https://encore.dev/schemas/service.schema.json",
  "name": "orders",
  "lang": "python",
  "api": false,
  "workers": {
    "fulfillment": { "module": "fulfillment_worker" }
  }
}
```

Two resource declarations require a main process and therefore fail in a worker-only service:

- **Subscriptions without a `worker` option**: subscriptions without `worker` are delivered to the service's main process, so in a worker-only service no process would ever consume their messages.
- **Cron jobs**: Encore invokes cron jobs by sending an HTTP `POST` request to the service's main process; workers serve no HTTP.

## How to fix

1. **For a Pub/Sub subscription**: set `worker` / `Worker` / `.worker(...)` to one of the worker names declared under `"workers"` in `encore.service.json` (and import the subscription's module from that worker's entry point).
2. **For a cron job**: move the cron job to a service that has a main process — or remove `"api": false` if this service should run a main HTTP process after all.

## Workarounds

- **Running scheduled work inside a worker-only service**: declare the `CronJob` in a service that has a main process, have its `POST` handler publish a message to a Pub/Sub topic (such as `"daily-sync-triggered"`), and have the worker-only service subscribe to that topic with `worker: "<name>"`. Alternatively, for simple periodic polling, run a sleep loop inside a worker (optionally with `"instances": "one"`) that exits cleanly on Encore's shutdown signal.

## Related

- [ENC0052: Subscription references an unknown worker](https://encore.dev/docs/errors/ENC0052) — declaring workers under `"workers"` in `encore.service.json`
- [ENC0007: Invalid cron schedule](https://encore.dev/docs/errors/ENC0007) — valid `every` and `schedule` options for cron jobs
- [ENC0042: Gateway service declares endpoints or cron jobs](https://encore.dev/docs/errors/ENC0042) — gateway services also cannot declare cron jobs
