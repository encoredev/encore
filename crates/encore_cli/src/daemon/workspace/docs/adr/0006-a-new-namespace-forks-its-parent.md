# A new namespace forks its parent

A worktree or jj workspace gets an infra namespace of its own (ADR 0002).
Rather than starting empty, a new namespace is created as a **fork** of a
**parent**: its Postgres, Redis, and object storage begin as a copy-on-write
snapshot of the parent's taken at first use, and diverge independently from
then on.

**Why:** the data a developer has built up — accounts, uploads, whatever state
reproduces the bug — is what makes a checkout useful, and copying it has to
cost nothing for it to be the default. A dump and restore takes as long as the
data is big, and doubles the disk it takes.

**The decisions, and what each rules out:**

- *Forks are copy-on-write, in each store's own format.* Postgres branches
  the running cluster with `pg_branch()`, which shares the data files
  frozen beneath it. Redis checkpoints its on-disk store, and object storage
  forks each bucket, both by hard links. So a fork takes milliseconds and no
  disk until one side writes. This rules out dumps, and file copies that only
  share blocks on some filesystems (reflinks): the same mechanism has to work
  on APFS, ext4, and inside rootless containers.

- *Postgres runs natively, as a patched build.* Branching a cluster needs the
  page store, which is not in upstream Postgres. The daemon downloads a build
  of Postgres with it and runs one server per namespace as a process of its
  own, with its data in a directory of the namespace. Docker is no longer
  needed for Postgres. Keeping the container would have meant putting every
  namespace's data on one volume (hard links cannot cross volumes), and Docker
  Desktop's disk is slower than the host's. The cost is a Postgres of our own
  to build, ship and keep current, without the extensions the image had until
  they are added to it.

- *A fork is made once, when the namespace is first used, and never synced.*
  The daemon cannot tell when `git worktree add` runs, only when something
  first needs the namespace. That is when it forks, and what the parent has
  then is what the fork gets. Nothing flows between the two afterwards; a
  developer who wants the parent's data again forks again, replacing what the
  namespace has.

- *A new namespace's parent is `default`, and nothing in the checkout says
  otherwise.* Version control doesn't say which checkout a worktree was made
  from, so the app's `default` namespace is the only parent that can be relied
  on. Choosing it in `.encore/workspace` was considered and rejected: the
  file is untracked, so a new worktree doesn't have it when its namespace is
  first used, and once the namespace has data the setting would do nothing.
  Another parent, or starting empty, is asked for when it is wanted, with a
  command (`encore namespace fork <parent> --replace`, `encore namespace
  empty`) that an agent can call as well as a developer. A machine-wide
  setting turns forking off.

- *A namespace is recorded.* The daemon keeps which namespaces it has made and
  what each was forked from. Without the record, an empty namespace could not
  be told apart from a new one, and would be forked again the next time it is
  used, over a developer who had emptied it on purpose.

- *Pub/Sub messages are not copied.* Messages in flight belong to the moment:
  delivered again in the fork, they would run their handlers twice, once in
  each checkout, against the same outside world. The telemetry store is not
  copied either: a fork's history begins with it.

- *Test clusters use the page store too.* A test database is cloned from a
  migrated template with `CREATE DATABASE … STRATEGY = SNAPSHOT`, which shares
  the template's files, after the template is frozen with
  `pg_pagestore_freeze()`. A clone then takes the same 70 ms or so whatever
  the template's size, where a file copy took 740 ms for 1.1 GB. Test clusters
  keep their data on disk with `fsync` off rather than in memory.

**What follows:**

- Every native cluster runs on Encore's patched Postgres build. Because the
  page store has no `pg_upgrade`, major-version upgrades migrate via dump and
  restore.
- A fork has the parent's schema, and the migrations the parent has run. A
  checkout whose own migrations differ — fewer, or numbered below the parent's
  latest — is told so rather than left with a schema it does not expect.
