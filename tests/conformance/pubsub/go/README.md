# pubsub (Go)

The Go app of the [`pubsub`](../README.md) conformance spec: attributes,
retries, ordered delivery and publishing from a subscription, through
`sdk.encore.dev/v2/pubsub`, held to the same [`check.expected`](../check.expected)
as [`../ts`](../ts), [`../py`](../py) and [`../rs`](../rs).

- `pubsub` is the one service, exposed on the gateway `api` at `/`. It is a
  plain `net/http` server, which declares the topics `events`, `flaky`,
  `chain`, `orders` and the ordered topic `ordered`, a subscription to each, and the
  database `pubsub` with its migrations.
- A handler fails by returning an error; the retried subscriptions set
  `MinBackoff` and `MaxBackoff` to a second, and read the attempt from the
  message's `DeliveryAttempt`.

## Running

Build the SDK core first (`cargo xtask build-go-runtime` from the repository
root), then `encore run` here. `encore check < ../check.txt` runs the spec's
requests against a fresh instance.
