# pubsub (Python)

The Python app of the [`pubsub`](../README.md) conformance spec: one FastAPI
service, `pubsub`, exposed on the gateway `api` (`gateway/`), with the
topics `events`, `flaky`, `ordered` (an `OrderedTopic`), `chain` and
`orders`, their subscriptions, and the database `pubsub`.

- A handler fails by raising, and reads which attempt a delivery is from
  `Message.delivery_attempt`.
- `Topic.publish` returns the message ID, and takes the attributes as
  `attributes=`; `OrderedTopic.publish` takes the `ordering_key` too.

## Running

Build the Python runtime first (`cargo xtask build-py-runtime` from the
repository root), then `encore run` here. `encore check < ../check.txt` runs
the spec's requests against a fresh instance.
