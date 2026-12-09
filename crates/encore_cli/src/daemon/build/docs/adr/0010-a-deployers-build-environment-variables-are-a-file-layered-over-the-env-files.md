# A deployer's build environment variables are a file layered over the `.env` files

A deployer such as Encore Cloud lets an environment set variables, and some of
them are for the build as much as for the running service: an API URL a
frontend bakes into its files, a token a package install needs, a flag a
compiler reads. The app's `.env` files reach the build commands of its
services from the metadata (parser ADR 0012), but nothing reached them from
the deployer, and a static frontend's build got nothing from Encore at all
(ADR 0009). We decided a deployer hands them to `encore build` as a file,
`--build-env <file>`, on `dist`, `oci` and `docker`:

```toml
# Every service and static frontend.
[all]
API_URL = "https://api.example.com"
LOG_LEVEL = "info"

# A component's own, over [all]: a service or static frontend named <name>.
[billing]
LOG_LEVEL = "debug"

[web]
NPM_TOKEN = "npm_..."
"spring.profiles.active" = "prod"
```

Each top-level table is `[all]`, for every service and every static frontend,
or `[<name>]`, a service's or static frontend's own: they are one namespace,
in which no component may be named `all` (parser ADR 0017). A component's own
value replaces `[all]`'s of the same name, as the runtime config's env vars
are scoped (ADR 0008). A key is a variable's name, quoted when it has a dot,
as TOML requires; a value is a string, plain text: the deployer resolves any
secret before it writes the file. A service's or frontend's build commands run
with, lowest first: the app root's `.env` files, its own (for a service: a
frontend gets none, as before), the file's `[all]`, the file's table of its
own; and the environment of the build itself still wins over all of them, as
it wins over the `.env` files.

The file is checked as the runtime config's env vars are: a key outside any
table, a table within a variables' table, a value that is no string (`PORT_OFFSET
= 5` is refused rather than read as `"5"`), a name an `.env` file could not
set, or a value holding NUL is an error. An error says where in the file it is
— line and column — and which table and variable, never a value: not even the
TOML parser's own message is shown whole, since it quotes the line. A name
Encore sets itself (`ENCORE_*`, `PORT`) is left out with a warning, as the
parser leaves it out of the metadata. A service or frontend the app no longer
has is a warning and ignored: a deployer's settings outlive the commits that
had it.

## Why a file

- **Scoped per service and frontend.** A build runs many services' and
  frontends' build commands, and a value may be one's alone, such as a key
  only `billing`'s install needs, or differ between them. A file says so; one
  environment can't.
- **Kept out of the toolchain's environment.** The values go where the
  `.env` files' go and nowhere else: into the build commands of the services
  and frontends they are for, under the build's own environment, which wins.
  The environment `encore build` itself runs in is left as it was, so a value
  can't change the tools it finds on `PATH` or the registry it pulls and
  pushes with, and in the buildx backend a variable the container sets is
  left as it is too.
- **Both backends, one path.** The daemonless backend runs the build commands
  in the merged environment. The buildx backend's run in a container, and get
  the `.env` values through the BuildKit secret `encore-dotenv`, a script
  sourced by each step that runs a build tool, whose digest
  (`ENCORE_DOTENV_DIGEST`, an HMAC with a key that stays on the machine) is
  all the cache and an image's history see. The file's values join the
  `.env` values before that script is written, so they reach those steps the
  same way: never in an image, its history, a build arg or a cache key, and a
  changed value runs the steps again.
- **Deliverable as a secret.** A deployer can mount the file from its secret
  store, readable by the build alone, and remove it after; `encore build`
  reads it once, and writes its values nowhere but the buildx backend's
  `encore-dotenv` script, readable by its owner only and removed when the
  build ends. The CLI sends the daemon its path, as it does
  `--build-config`'s.

## Considered Options

- **The build process's environment**: rejected. It holds every variable for
  every service and frontend at once, with no scope; it is the environment
  the toolchain runs in, so a value meant for an app's build could change how
  Encore builds; and with the `.env` files under it, a deployer's value could
  not be told from a build machine's.
- **Writing `.env` files into the checkout**: rejected. The parser reads the
  `.env` files into the metadata (parser ADR 0012), so the deployer's values,
  secrets among them, would land in the metadata a build writes for it, and
  the metadata would vary with them: two builds of one commit would differ by
  the environment they were made for. Nor can a file in the checkout reach a
  static frontend alone, whose `.env` files are its build tool's own.
- **JSON, with a list of the services each variable is for**: rejected. A
  table per component says what each gets as the deployer's settings are
  read, and as `secrets.user.toml` keys secrets by service; TOML lets a
  deployer's file carry comments.
- **A field of the daemon's request holding the values**: rejected for now.
  The CLI would read the file for the daemon, which reads a file it is
  pointed at for `--build-config` already; and the values would cross one
  more process boundary to no purpose.

## Consequences

- A build made with a file is not reproducible from its commit alone: what it
  bakes into a frontend's files or a binary depends on the file. Nothing a
  build records says which file it had; a deployer that needs to know keeps
  that itself.
- The values are the build's only. What a running service gets is the runtime
  config's env vars (ADR 0008), which the deployer gives separately.
