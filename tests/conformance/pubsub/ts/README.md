# pubsub (TypeScript)

The TypeScript app for the [`pubsub`](..) spec: pub/sub beyond the publish
and delivery `basics` covers, the counterpart of the `go/`, `py/` and `rs/`
apps.

`pubsub` is an Express service, run with Bun, exposed on the gateway `api`
(`gateway/`) at `/`. It holds the database `pubsub` and five topics, each
with one subscription:

- `events`, published with and without the attribute `kind`, which
  `record-events` reads from the message's `attributes`;
- `flaky`, whose `flaky-handler` throws on its first two delivery attempts
  (`deliveryAttempt`) and is retried after a second (`retryPolicy`);
- `ordered`, an `OrderedTopic` published to with the ordering key `k`, whose
  `record-ordered` throws on the first delivery of 2, holding back the rest;
- `chain`, whose `forward` publishes to `events` from its handler;
- `orders`, whose message's field is `order_id`, as it is on the wire, and
  which `record-orders` records.

## Running

Install the dependencies (`bun install`), then `encore run` here.
`encore check < ../check.txt` runs the spec's requests against a fresh
instance.
