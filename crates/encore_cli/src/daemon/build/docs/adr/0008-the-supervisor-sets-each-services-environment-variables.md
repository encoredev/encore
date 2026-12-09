# The supervisor sets each service's environment variables

A deployed service expects the environment variables its app sets for it: what
the app's `.env` files set (parser ADR 0012), and what the deployer sets per
environment, plain or encrypted. A container can run several services'
processes and their Workers (ADR 0007), so a variable in the container's own
environment reaches all of them and cannot be scoped to one service. The
runtime config therefore carries them per service as
`Infrastructure.Resources.env_vars` (`EnvVar { name, services, value }`), and
the supervisor sets them in the environment of each process of those services.

## What the runtime config says

- **Final values, per service.** The deployer resolves where a value comes from
  and which wins, and gives each service the value it ends up with. Lowest
  first: the app root's `.env` files, the service's own, the deployer's value
  shared by every service, and its value for the service. A value shared by
  several services is one entry naming them; one for a service that differs is
  another entry naming that service.
- **`"*"` for every service, under a service's own.** An entry whose `services`
  is `["*"]` (as `AppSecret.services` has it) is given to every service, and a
  service named by an entry of the same name gets that entry's value instead.
  That is the one precedence the supervisor resolves, matching `.env` scoping:
  a deployer gives app-root values once as `"*"` and names a service only where
  its value differs. Otherwise a service is given at most one value per name:
  `"*"` stands alone in an entry, at most once per name, and a service is named
  by at most one entry per name.
- **Values are `SecretData` (or templates reading secrets).** A plain value is
  embedded; an encrypted one is read from a JSON key of a variable in the
  container's environment, resolved by the supervisor via
  `encore_runtimecfg::secretdata` to UTF-8 text without NUL. A template
  (`EnvVar.template`) resolves `${secret:<name>}` against the service's own
  granted secrets (parser ADR 0012).
- **In `Resources`, beside `app_secrets` and `app_configs`.** Like them, an env
  var is a value given to some of the app's services by name; `Deployment`
  describes only how this container runs.

## Who sets them, and over what

- **Every process of a listed service:** its main process, its gateway program,
  and its Workers. Not the infra proxy or a sidecar, which belong to no
  service.
- **Over the container's environment.** A process starts from the supervisor's
  environment, then its service's env vars replace variables of the same name,
  then come the image's build-time `env` for the process and what the
  supervisor decides (its slice, addresses, and name).
- **Not in any slice.** A process reads its env vars from its environment, so
  `slice::for_service` (and slices built from it) leave them out: a service's
  slice never holds another service's values.
- **Their secrets reach no service.** Any container environment variable an env
  var's secret value was read from is withheld from every service process (by
  its JSON key, leaving the rest of the variable intact), unless that process
  reads the same secret itself.

## What is refused

The supervisor refuses to start the container, naming the variable and never
its value, on:

- a **name** not valid in an `.env` file (ASCII letters, digits, `_`, and `.`,
  not starting with a digit or `.`);
- a name the **image sets** for the process in its container spec's build-time
  `env` (e.g. `PYTHONPATH` for a Python service);
- a name given **twice to one service**, or to `"*"` twice, or an entry naming
  `"*"` beside services;
- a **service** neither the image runs nor the runtime config names (env vars
  for services in other containers are allowed and simply not resolved here);
- a value that does **not resolve**, or is not UTF-8 text without NUL.

Refusing rather than letting one side silently win ensures neither Encore
runtime configuration nor user-configured values are silently overridden.

## What is dropped

Any name reserved by the runtime is dropped with a warning in the supervisor's
log: every name starting with `ENCORE_` and `PORT`. The parser omits these
names from metadata (parser ADR 0012), and `encore infra config generate` omits
them with a warning as well.

## Self-hosting

An infra config gives a service its variables as `services.<name>.env`, each a
string or `{"$env": "VAR"}`, mapped to env vars naming that service alone.
`encore infra config generate` populates it from the build's metadata (app
root `.env` files, with the service's own layered over them).

## Consequences

- What an app's `.env` files set reaches a deployed service through the
  deployer reading the build's metadata; the image itself holds none of it.
- Values are resolved once when the container starts: a changed value requires
  a new runtime config and a restarted container, as for app secrets.
