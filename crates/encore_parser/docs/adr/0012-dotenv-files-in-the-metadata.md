# The app's `.env` files are parser input, and what they set is in the metadata

An app sets environment variables in `.env` files, and expects them wherever
it runs: locally, and in every environment it is deployed to. Encore Cloud
also lets them be set per environment in its dashboard. We decided the files
are read by the parser, like the app's other declarations, and that what
they set is in the metadata (`DotEnvVar`), each value with the line that set
it. A deployer takes the values from the metadata of the build it deploys,
so a value from a file changes only with a new commit.

## Which files

- The `.env` and `.env.local` at the app root (beside `encore.app.json`) set
  variables for the whole app.
- Those beside a service's `encore.service.json` set variables for that
  service. A service rooted at the app root shares the app's files.
- An `.env` file anywhere else sets nothing, and is no error: frontends'
  build tools and nested packages keep files of their own.
- A file is read as every file the parser reads is: a regular file in the
  app's tree, reached through no symlink. A `.env` that is a symlink sets
  nothing, so no file outside the app (a developer's credentials, a build
  machine's) ends up in its metadata, and an edit to one restarts nothing.

Per-environment files (`.env.production`, `.env.@staging`) are not read: what
differs per environment is set where the environment is, in the dashboard.

## How a directory's files resolve

In each directory `.env.local` takes precedence over `.env`. `$NAME` and
`${NAME}` resolve within the two files alone: a later line can use an earlier
one, and `.env.local` can use `.env`. They never resolve against the
environment the parser runs in, so a value is the same wherever the app is
built, and a build machine's own variables (`HOME`, `PATH`) never become the
app's. A reference nothing sets is empty, as in a shell, and a warning
(`ENC0049`). A file that does not parse sets nothing, and is an error
(`ENC0048`): a build that silently lost the file would start the app without
configuration the developer believes is set.

`.env.local` is usually gitignored. It is read all the same, as a config's
user override is: being local is the point of it, and a build from git
simply has none.

## Secrets in values

`${secret:<name>}` is not a variable: it is where the value of the secret
`<name>` goes. A file commits the shape of a value and the secret its
credential comes from, never the credential:

```
DATABASE_URL=postgres://app:${secret:DbPassword}@db.internal/app
```

It is read where `${NAME}` is (unquoted and in double quotes), so
`'${secret:X}'` and `\${secret:X}` are text, and a later line's `$NAME` of a
variable reading a secret reads it too. Since the parser can't know a
secret's value, such a value is a template, resolved where a process of a
service starts, from the secrets given to that service: the service's own
secret of the name if it declares one, else the app's shared or global one.
One app root's value can so read each service's own secret of one name.

Every service a variable is given to must have the secret, or the value is an
error of the file (`ENC0063`), at its line. And being given the value counts
as reading the secret, as reading a config with a secret field does: a shared
secret is granted to each service given a value reading it, with a usage
record at the line. A secret is read only by services, so what is no
service's (a frontend's dev server, a build command, a command `encore exec`
runs) is given no value reading one: such a value is left out, with a warning
where there is someone to tell. So is one reading a secret with no value on
this machine, which `encore run` and `encore test` warn of; the code reading
the variable then finds it unset.

Only the daemon holds the secrets' values (the team's, fetched from Encore
Cloud, under `secrets.user.toml`'s), so a service's process gets these values
from it: `encore run`'s, and the test command `encore test` runs for a
service, whose environment the daemon returns with the command, resolved with
the values tests are given. A command `encore exec` (or `encore test` given
one) runs reads the files from disk to start without a round trip, and so
gets none.

The same syntax is how a deployer's own settings read a secret: the runtime
config's `EnvVar.template` carries both, and the supervisor resolves it, per
service, from the app secrets the runtime config gives the service. A
self-hosted app's infra config reads it in a service's `env` text, where
`\${secret:` is that text itself and nothing else is special, so `encore infra
config generate` writes what the files set as they read it.

## Precedence where the app runs

Lowest first: the app root's files, the service's own files, then what the
platform sets. A process reads its environment once, when it starts, so an
edit to a file restarts the services it sets variables for: the app root's
restarts every service, a service's its own.

Locally the values are the parse's too, so what a service starts with is
what it will be deployed with. The environment of the command that starts it
(`encore run`, `encore test`, `encore exec`, `encore build`) takes the place
of the platform's and wins, as a shell's does over a dotenv file anywhere:
setting a variable for one command is how a developer overrides a file. A
service's processes, its build commands included, get the app root's files
and its own; a frontend's dev server the app root's alone. A command that
`encore test` or `encore exec` runs as no service's gets those of the service
whose root holds the directory it is run in, if one does, over the app
root's; these read the files and the services' manifests from disk rather
than parse the app's sources, to start without delay.

A frontend's dev server, and a service hosting a frontend, follow their own
source, so an edit to it leaves them be. An edit to the files they get
variables from leaves them stale instead, behind on what they are run with,
and a rebuild restarts them on their ports.

## In the metadata

`Resources.dotenv` holds the app root's variables and `ServiceDef.dotenv` a
service's, each sorted by name, each with `defined_at`, the line its value
comes from. A value is plain text, or `template` when it reads a secret: text
and the names of the secrets whose values go in it, which a deployer gives
the service as the runtime config's `EnvVar.template`. What is committed to a
repo is no secret; a value that must not be read back reads one.
Reads of variables (ADR 0011) and what the files set sit side by side, so a
consumer can tell which variables the code reads that nothing sets.

The metadata records what a service is given, and a service is never given a
name Encore sets for its processes itself: one starting with `ENCORE_`, or
`PORT` (`encore_runtimecfg::env_vars::is_reserved`). `encore run` sets its own
over the files', and the supervisor drops one a deployer gives. So the parser
leaves them out, and a deployer needs no list of its own. It warns of each
(ENC0062) but `PORT` and `ENCORE_LISTEN_ADDR`: an `.env` file is expected to set
where a program run without Encore listens. A command `encore exec` runs is no service's process: what it reads from
disk keeps them, so a `PORT` for a development server started that way still
works. A value holding a NUL byte, which no environment can hold, is an error
of the file, as one that does not parse is.

## Consequences

- The metadata carries the values, so whatever can read an app's metadata can
  read them. That is no wider than whoever can read its repository, except
  for `.env.local`, which a local `encore build` carries into the metadata it
  writes.
- `$NAME` in a file never resolves against the developer's shell: `DATA=$HOME/data`
  expands to `/data` locally too (with a warning), and `ENCORE_ROOT` is not
  expanded in `.env` files either (though processes still receive it in their
  environment).
