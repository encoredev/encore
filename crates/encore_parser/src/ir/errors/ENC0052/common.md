# Subscription references an unknown worker

A Pub/Sub subscription's `worker` option names a Worker that is not declared in its service's `encore.service.json` (or the subscription itself is declared outside any service).

## Why this happens

A **Worker** is a background process declared under `"workers"` in a service's `encore.service.json` that does not serve HTTP traffic. When a subscription specifies `worker: "fulfillment"`, Encore delivers messages exclusively to that Worker process instead of the service's main process.

Because a Worker only runs its own service's code, two rules apply:

1. The subscription must live inside a service directory (`encore.service.json`).
2. The `worker` string must exactly match a key declared under `"workers"` in **that same service's** `encore.service.json` (remember to also import the subscription's module from the Worker's entry point so it registers at startup!).

## How to fix

1. **Declare the worker** under `"workers"` in the service's `encore.service.json` (matching the exact spelling used in the subscription):

```json
{
  "$schema": "https://encore.dev/schemas/service.schema.json",
  "name": "orders",
  "lang": "python",
  "workers": {
    "fulfillment": { "module": "fulfillment_worker" }
  }
}
```

   Worker target keys by language: `"entry"` in TypeScript, `"package"` in Go, `"module"` in Python, and `"bin"` in Rust.

2. **Fix a typo** in the subscription's `worker` option (for example, `"fulfilment"` vs `"fulfillment"`).
3. **Consume in the main process instead**: if the service has a main process (not `"api": false`) and you do not need a dedicated worker, remove the `worker` option.
4. **Move the subscription inside the service**: if the subscription was declared in shared code outside any service, move it into the service that declares the worker.

## Related

- [ENC0053: Cron job or main-process subscription in a worker-only service](https://encore.dev/docs/errors/ENC0053) — when `"api": false` requires every subscription to name a worker
- [ENC0010: Invalid service definition](https://encore.dev/docs/errors/ENC0010) — DNS-label naming rules for worker names
- [ENC0032: Subscription on an unknown topic](https://encore.dev/docs/errors/ENC0032) — binding subscriptions to topics
