# A checkout has a test session beside its own

A workspace has at most two sessions open at once: the one `encore run`
attaches to, and a **test session**, a run of the same checkout in test mode
that its system tests run against (parser ADR 0016). The test session is
opened by the first system test process that asks for it, kept by the daemon
between test runs, and closed when no test process has used it for a while.
It serves the app the way any session does: nothing is started up front, and
each service, database and emulator starts when something first reaches it.

**Why:** a system test is a test of the whole app, and the whole app is what a
session runs. Starting the app inside the test process, as a service's tests
start their one service, would mean a second way of running an app, in four
languages, that could not run a service written in another. And the session
`encore run` has is the developer's: its data is theirs, and tests must not
write to it or be slowed by a restart they did not ask for. So tests get a
session of their own, of the same code, which costs what the tests use.

**The decisions:**

- *It is a session of the same workspace, not a workspace of its own.* The
  checkout, the app and the infra namespace are the same. `encore run ls`
  lists it, marked as the test session, and `encore run stop` ends it. It
  is not among the app's workspaces, and a client that names a workspace gets
  the session `encore run` has.
- *It runs in the `test` environment.* Secrets are the test secrets, configs
  resolve for `test`, and the runtime config says the environment's type is
  test, as it does for a service's tests.
- *Its data is its own, and starts empty.* Its databases are in the
  namespace's test cluster, the one a service's tests use, each dropped and
  migrated afresh the first time the session uses it. Its objects, Redis data
  and Pub/Sub messages live in a temporary directory that goes with the
  session. Nothing of it is forked from the namespace.
- *Each test's data is the test's own, in every process.* A test has its own
  instance of each database, Redis database and bucket: a clone of the
  database as its migrations leave it, and for the other two a prefix of the
  test's in the session's. It is made when a process first asks for it,
  whichever does, and dropped when the test ends. The test's process asks
  through its test scope, as a service's test does. A service asks when it
  does something on the resource in a context that carries the test's id:
  the SDK core reads the id where the operation begins and does the
  operation on the test's instance, so nothing in a service's code, or in
  an SDK, enters a test. Each service has a stream to the daemon for it,
  opened when a test's work first reaches the service.
- *A fixture is what the app made of its setup.* A fixture's setup runs as a
  test does, in a scope with an id and data of its own, and calls the app;
  the services write what it asks into that data. When what the setup set in
  motion has finished, the data is the fixture: its databases become
  templates, its buckets' objects are set aside, and its keys stay where
  they are in the session's Redis. A test says which fixture it starts from
  before its data is first used, by itself or by a service, and each
  instance made for it then starts as a copy of the fixture's. The run that
  builds fixtures for the services' tests builds these too, under names of
  their own, so one is built once however many processes ask, and kept with
  the cluster where it holds no Redis keys.
- *The session keeps the run its tests' data is made in.* A run's spare
  clones and fixtures would go when its last test process did, and every
  run of the tests would make them again while the last one's were still
  being dropped. The session holds the run until it closes, or until tests
  of a later source arrive.
- *A test's messages are ordered among its own.* An ordered subscription
  delivers one ordering key's messages one at a time, and tests of one app
  publish the same keys: the session's broker orders a message published
  for a test by the test's id and its key, so that one test's failing
  message does not hold back another's. The message is unchanged.
- *What is done for no test is done on the session's data.* A Worker's loop,
  startup code and a request that lost its context carry no test's id, and
  work on the databases the services were started with. A Suite whose tests
  are of such work says its tests share that data (`"data": "shared"`,
  parser ADR 0016), and its tests are then answered with the session's own
  instances, in the services too.
- *Its telemetry is stored apart,* beside the namespace's own store, so that
  what tests did is not read as what the app did, and is still there to read
  after the session has closed.
- *Its builds are its own.* It has its own build outputs, and is stale on
  its own. It follows the checkout's parse, as the other session does (ADR
  0010): one watcher and one parse of the source for both. A test process that
  joins it has the stale services rebuilt first; a rebuild that fails fails
  the test run with the build's problem, rather than testing the previous
  build.
- *A test process joins it over its orchestration stream,* the one a
  service's test process opens. The daemon knows it is a system test's by the
  directory it runs in, a Suite's, and answers with the session's addresses.
  While a stream is open the process is a client of the session.
- *It closes ten minutes after its last client left.* Long enough that the
  next run of the tests finds the services built and the databases migrated;
  short enough that nothing is left running after a day's work.
- *Every test has an id, which the session's requests carry.* The session
  declares a Request Context field of Encore's own, `encore-test`, which
  travels with calls and Pub/Sub messages and is recorded on every span as
  `encore.test.id`. A test process sets it on what it sends; the app's
  services pass it on as they do any field. What a test caused is then what
  the telemetry store holds under its id.
- *Settled is the session's to say, and is a test's own.* A test waits for
  the app to have finished what it was asked by asking the session, which
  knows the requests in flight and what waits on each subscription, and which
  test each is for: a request by the field it carries, a message by the
  attribute it was published with. The test has settled when nothing of its
  own has been under way for a moment. What carries no test's id counts for
  none: it is done on the session's data, which no such test reads, and
  waiting for it would have every test wait for whatever the app does on
  its own, as for a service that starts for a call without a test. A
  service that drops its request's context loses the id, so its work is not
  waited for either; the test's telemetry names the call that lost it. Only
  the tests of a suite that shares the session's data wait for everything
  in the session, since that data is where such work shows. Messages
  waiting on a subscription whose service fails to start will never be
  handled, and the wait ends early saying so.

**Consequences:**

- A checkout can have each service running twice, once in each session.
- Tests run side by side, in one process or several, without seeing each
  other's rows, and none has to clean up.
- A test's data is gone when it ends. A service that works on for a test
  that has ended, as on a message the test did not wait for, is refused the
  data and fails: a test waits with `settled` before it ends.
- A connection string hands a database to a driver the core does not see
  into: what goes through one is done on the session's data, whichever test
  it is for. So is what a service keeps in its own memory.
- Each process that works for a test holds a pool on each of the test's
  databases it uses. The pools are small, and a test's are closed with its
  databases, but many tests at once across many services is many
  connections to one cluster.
- A test is told which calls between services lost it: those in its trace
  that did not carry its Request Context, and those made while it ran that
  carried nothing, which may be its own or another test's. Their work was
  done on the session's data.
- A fixture that holds Redis keys lasts as long as the session, and is built
  again in the next.
- A test's own code is part of its trace: the spans of what it does with the
  app's resources are children of the test's span, as the requests it makes
  are.
- A request names a workspace, and so reads the session `encore run` has. One
  that reads telemetry can ask for the test session's instead
  (`WorkspaceRef.test_session`; `encore trace list --test`, `test_session` on the
  MCP tools). The Pub/Sub, database and object tools cannot yet: a test
  session's data is read by its tests.
- An app field cannot be named `encore-…`: the prefix is Encore's.
