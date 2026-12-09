# pubsub (Rust)

The Rust app of the [`pubsub`](..) conformance spec: pub/sub beyond the
publish and delivery [`basics`](../../basics) covers, the Rust counterpart of
`../go`, `../ts` and `../py`.

- `pubsub` is the app's one service, an axum server on the gateway `api`
  (`gateway/`), with a database, `pubsub`, and the topics `events`, `flaky`,
  `ordered` (an `OrderedTopic`), `chain` and `orders`, each with the subscription
  [`../README.md`](../README.md) gives it, as are its endpoints.

The fixture is a Cargo workspace of its own, as the app is copied out of the
repository to be run.

## Running

`encore run` here, or `encore check < ../check.txt` to run the spec's requests
against a fresh instance.
