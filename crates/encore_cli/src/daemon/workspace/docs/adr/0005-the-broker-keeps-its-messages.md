# The broker keeps its messages

A Pub/Sub message used to exist locally only while a subscription had not
finished with it. The broker was an in-memory NSQ server owned by the session.
Once a message was acked it was gone, and once the session ended so was
everything waiting. A message that ran out of retries was dropped by the SDK,
and the broker could not tell that from an ack. Now each infra namespace has a
**broker** that keeps its messages on disk, the way its database keeps rows.
For every subscription the broker knows where each message stands, and it
keeps a **message history** after the subscriptions are done. A developer, or
an agent, can see a subscription's **queue**, pause it, discard from it, and
release its **dead letters**.

**Why:** Pub/Sub is where a local app hides what it is doing. A handler that
fails quietly, a backlog that never drains, a message that was never sent:
none of these showed anywhere, short of adding logging to the app. Seeing them
needs the messages themselves, and a broker that only forgets has none to show.

**The decisions, and what each rules out:**

- *The broker belongs to the namespace, not the session.* Its store lives
  under the cache directory, beside the namespace's objects
  (`<cache>/encore/pubsub/<app>/<namespace>`). A session's NSQ listener
  attaches to the broker and leaves it behind. The API reads and changes the
  broker whether or not a session is open, so a subscription can be paused,
  or a poison message discarded, before the app starts again. When a session
  opens with messages waiting, the subscriptions that are not paused start
  their services. The broker answers a publish only once the message is
  stored, and the SDK waits for that answer. A publish the app saw succeed is
  never lost. A delivery's state is written behind, so a crash can at most
  deliver a message again, which Pub/Sub permits anyway. `encore test` and
  `encore exec` keep brokers in memory, as they do for Redis.

- *Message history is the broker's, not the telemetry store's.* A message's
  body and each of its delivery attempts are kept in the broker's store. The
  telemetry store gets what the feed shows: each delivery as a request,
  a message becoming a dead letter, each pause, discard and release. It
  gets them without bodies. A publish is not shown; the deliveries it leads
  to are. That amends [0001](0001-the-daemon-owns-the-run.md), under which
  the telemetry store is the only place history is kept. Bodies can be large,
  and history must not depend on tracing. A trace is extra visibility, and a
  delivery that has none is still in the history. So clearing telemetry
  leaves messages alone, and purging history is the broker's own operation.

- *A message is at most 10 MiB, and a larger one is refused.* The limit
  applies to the message as the broker stores it: body, attributes and the
  SDK's envelope. Nothing is truncated. The SDK refuses a larger message
  before sending it, with an error that gives both sizes, and so do the API
  and MCP. The broker refuses anything that gets past them. 10 MiB is a
  little more than GCP's 10 MB and far more than SQS's 256 KiB. An app that
  publishes near the limit locally can still fail in the cloud.

- *The broker enforces the retry policy, and keeps what exhausts it.* Each
  subscription's declared `MaxAttempts` (1 to 100 deliveries, the first
  included; no infinite retries) is given to the broker. A message whose last
  allowed attempt fails or times out becomes a dead letter of that
  subscription instead of going back on the queue, giving a local dead-letter
  queue per subscription that can be inspected and released by hand once the
  bug is fixed. The SDK's NSQ subscriber does not count attempts itself.
  Releasing puts a message back as waiting, with attempts counted from zero.

- *Pausing stops delivery, not publishing.* A subscription is paused when it
  is paused itself or its topic is. While paused, published messages still
  queue on each subscription, where they can be seen and discarded. This is
  unlike nsqd, which holds a paused topic's messages in the topic itself.
  Deliveries already in flight finish. A pause is kept with the queue, so it
  survives a restart. Resuming a subscription whose topic is paused changes
  nothing until the topic is resumed.

- *Discarding a message in flight waits for its attempt.* A handler cannot be
  stopped from outside. The message is marked, the attempt ends however it
  ends, and the message is then dropped instead of being acked or retried.
  The alternative was to refuse, which would leave a developer chasing a
  message that keeps coming back.

- *History is kept for at most 7 days.* A message every subscription is done
  with is kept for 7 days, within at most 1 GiB of such
  history per namespace: past that, the oldest goes first, sooner than 7
  days. The cap is on history alone. A message still waiting, or dead, is
  kept for as long as the subscription's `MessageRetention` says (7 days
  unless declared) and then expires, as it would in the cloud; what a
  publish loop queues for a subscriber that never takes it is bounded by
  that retention, not by the cap.

- *An ordered topic is ordered locally too.* A message published with an
  ordering key waits in its key's line on each subscription, and only the
  line's head is delivered: the next message is delivered once the head is
  acked, a dead letter, discarded or expired. A head that fails, times out or
  is cut off is retried before anything behind it, so a key waits for its
  retries, as on GCP. A dead letter lets its key move on, as GCP does once a
  message goes to the dead-letter topic; released, it rejoins its line at the
  back, as a message republished from a dead-letter topic would. A deferred
  message (`DPUB`) keeps the place in its line it was published to, and holds
  up what was published behind it until it is due, so a key's messages are
  delivered in the order they were published. Messages with other keys, or
  none, are delivered alongside. NSQ has no ordering keys, so the SDK puts the
  key in its envelope (`ordering_key`), where subscribers read it too; the
  client it uses sends only nsqd's commands, and an nsqd carries the envelope
  along unread. The broker keeps the key with the
  message, and finds each key's head again when it is opened. Pausing a subscription holds every line where it is.

- *Tracing is left for later.* Each attempt has a place for the trace it ran
  in, and the broker does not yet fill it. The SDK starts a delivery's trace
  itself, as before, so a delivery shown in the feed does not yet gather its
  handler's log lines.
