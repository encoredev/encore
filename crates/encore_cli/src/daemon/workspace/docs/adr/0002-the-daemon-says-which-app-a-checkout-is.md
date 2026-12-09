# The daemon says which app a checkout is

An app's local data — its Postgres container and volume, its telemetry
database, its object store — is kept under the app's id. That id used to be
worked out each time it was needed: the Encore Cloud id of a linked app, the
directory's name of an unlinked one. It is now remembered. The daemon keeps an
**app registry**: the first time it sees an app it gives it a **storage key**,
which is never changed and never given to another app, and it records each
checkout of the app as a **workspace**.

**Why:** an id that is worked out changes when what it is worked out from
does. Two unrelated apps in directories of the same name shared one database.
Renaming or moving a directory left the app's data behind, and so did linking
the app, because the Encore Cloud id is assigned by the platform and cannot be
chosen ahead of time. A worktree in a directory of another name was a
different app from the checkout it was a worktree of.

**The decisions, and what each rules out:**

- *A linked checkout belongs to its Encore Cloud app; an unlinked one to its
  repository.* Every checkout whose `encore.app.json` names the same Encore Cloud
  app is that app, wherever it was cloned from. An unlinked checkout is
  recognised by its path, then by its **breadcrumb**, then by the repository it
  shares with a checkout already known (git's common dir, jj's shared repo,
  and the app's path inside the checkout); failing all three it is a new app.
  So two unlinked clones are two apps, and a worktree is the app it is a
  worktree of. This rules out an id committed to `encore.app.json`, which every
  clone and every copied template would share.

- *The storage key is not the app id.* The key names the data and is fixed;
  the id is the Encore Cloud id once there is one and the key until then.
  Linking changes the id and moves nothing. An app first seen linked is keyed
  by its Encore Cloud id, and an unlinked one by its directory's name with a
  number after it only if another app has it, so for an app that shared its
  name with no other nothing moved when the registry arrived.

- *A workspace has a name unique within its app.* It is what version control
  calls the checkout, `default` for the main one. When another checkout of the
  app already has that name — a second clone of a linked app is `default` too
  — it takes its directory's name instead, and with it an infra namespace of
  its own, as a worktree has. Two clones of a linked app used to share one set
  of databases; they no longer do unless `.encore/workspace` says so.

- *The registry is the daemon's own tables.* `app_registry` and `workspace`
  are in the management database and written by nothing else. The `app` and
  `namespace` tables there are the legacy Go daemon's: it replaces an `app`
  row by its root with an id of its own, so anything this daemon kept there
  would be overwritten whenever the Go CLI touched the checkout. This daemon
  no longer reads or writes either, and an app run only with it does not
  appear in the Go daemon's list.

- *A checkout that is gone is dropped from the list, and nothing else.*
  Listing the apps drops a workspace whose directory is no longer there (or
  no longer has an `encore.app.json`, parser ADR 0003), and one can be
  forgotten on request. The app keeps its key and its data, which is why a
  key is never given to another app: one would inherit the databases. A
  checkout that turns up again is known by its breadcrumb.

- *A checkout that changes app says so, once.* Two unlinked apps later linked
  to the same Encore Cloud app become one: the second to be seen linked joins
  the first, as a workspace of it. The local data it had stays under its old
  key, neither merged nor deleted, and the next command run there is told.

**What follows from remembering:**

- A checkout keeps the workspace name it was first given. Renaming a jj
  workspace or re-creating a git worktree at the same path does not move it
  to other databases.
- A commit from before the app was linked, checked out, is still the linked
  app: a known checkout is where it was unless its `encore.app.json` names a
  different Encore Cloud app.
- The breadcrumb is a file the daemon writes into the checkout. `.encore/` is
  ignored in an app made by `encore app create` or `encore app init`; in one
  that does not ignore it, `.encore/identity` shows up as untracked.
- A process with no registry — a test, the CLI itself — gets the id that
  follows from the checkout alone. The CLI therefore asks the daemon for the
  reference `encore test` and `encore exec` hand their runtime, rather than
  working it out.
