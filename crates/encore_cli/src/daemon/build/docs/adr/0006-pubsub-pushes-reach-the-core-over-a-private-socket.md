# Pub/Sub pushes reach the core over a private socket

A GCP push subscription's messages are sent by Pub/Sub, as HTTP, to the
container. Apps serve their own HTTP and are not required to mount an Encore
framework route for them, so pushes do not reach the app's server at all. The
container's edge — the supervisor (ADR 0007), or a lone gateway program owning
the external port — takes each push, verifies it, and hands its message to the
SDK core of the process running the subscription's service, over a Unix socket
the supervisor gives that process. Every SDK gets push delivery from the core,
and the app serves nothing for it.

Cron jobs are unchanged: they still call a path on the app's own server.

## The path of a push

```text
Pub/Sub ──HTTPS POST /__encore/pubsub/push/<rid>──▶ container external port
          (supervisor edge, or lone gateway program)
          verify OIDC token, read message
        ──gRPC PubSubPush.Deliver over <push dir>/<service>.sock──▶ SDK core
          run the subscription's handler; OK or an error status
        ◀──204, or an error── Pub/Sub, which redelivers on an error
```

- **Unified push ingress.** The container's external listener answers
  `/__encore/pubsub/push/<rid>`, whether the container hosts gateways or not.
  A push for a service in another container is relayed there and verified by
  that container's edge.
- **Verification and response** live in `encore-pubsub-push`. For a
  subscription of a service in the container, the request's token is verified
  before its body is read: a Google-signed OIDC token for the subscription's
  push service account, and for its audience when one is configured, both from
  the subscription's push config in the runtime config. A subscription with no
  service account takes no pushes. The push body is then parsed, and `Deliver`
  is called on the push socket of the service's process.
- **The core** serves `encore.runtime.push.v1.PubSubPush` on the socket its
  runtime config names (`HostedService.push_socket`), only when it names one.
  `Deliver` runs the message through the subscription's handler, as a pulled
  message is run. OK acknowledges it; `UNAVAILABLE` (no handler yet, or
  shutting down), `NOT_FOUND`, `ABORTED` (the handler failed) and
  `INVALID_ARGUMENT` do not.
- **The answer** to Pub/Sub is 204 for OK, and an error otherwise: 401 for a
  refused token, 503 when the process is not listening, not subscribed or
  shutting down, 500 when the handler failed, 400 for a body that is not a
  push, 405 for anything but a POST. Pub/Sub redelivers every error with its
  backoff.

## The socket

- **The supervisor decides it.** At start it creates a fresh directory under
  the temporary directory, `0700`, and removes it on exit. Each service with a
  `push_only` subscription in the runtime config gets `<dir>/<service>.sock`
  (or `<dir>/<n>.push`, `n` its position among the processes, when that is too
  long for a socket path: a service may be named `1`, so never `<n>.sock`).
  A temporary directory so long that even that is too long fails the plan,
  naming `TMPDIR`, before anything starts. The service's slice names it in its
  `HostedService.push_socket`, and the edge routes each push to the process
  hosting the subscription's service. A socket the deployer names is replaced.
- **The core owns the file.** It binds the socket, replacing one an earlier
  run of the process left (a restarted process finds its own), refuses to
  replace anything that is not a socket, makes it `0600`, and removes it once
  it stops serving.
- **Readiness and shutdown.** Before the process listens, the push socket
  refuses, and the push is answered 503. Before the app subscribes, the core
  answers `UNAVAILABLE`. When the process shuts down, the server stops with the
  subscriptions: it takes no new connections, refuses new deliveries, and the
  core's Pub/Sub drain waits for those in flight, as for pulled messages.

## Security

- The token is verified where the HTTP request ends, before its body is read
  and before anything reaches the app. Services hold no verification config.
- A push's body is read only once its token is verified, only up to 15 MiB,
  and within a minute in all, or the push is answered 408.
- The socket is reachable only by the container's user: its directory is
  `0700`, and it is `0600`. Every process in the container runs as that user,
  so the user (as for the log files and the services' loopback ports) is the
  boundary.
- Only the message crosses the socket, never the request's credentials.

## Considered options

- **A route in each SDK**: rejected. Every SDK would mount and verify pushes
  itself, and every app would expose a path it does not own on its own server.
  The core serves every SDK at once.
- **A separate port for pushes**: rejected. The deployer would have to expose
  and route a second port and point push endpoints at it.
- **Verifying in the core**: rejected. It would send unverified bodies of up to
  15 MiB into the app's process and give each process the push config to check
  them with.
