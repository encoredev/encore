# 0007 — App config: typed in code, schema from the type, values in files

## Context

Services need configuration that is not a secret and not infrastructure: limits,
feature switches, endpoints, per-environment tuning. Today that means environment
variables or a hand-rolled file, which gives no types, no validation before a
deploy, no way to change a value without a restart, and no way to share one
value between services.

## Decision

### Declared in code, with a type

A config is a resource declared with the Infra SDK, with the same three scopes
secrets have and the same namespace rules:

```rust
#[derive(Deserialize, encore::config::ConfigType)]
struct Checkout {
    /// Most items one order may hold.
    #[config(min = 1, max = 500)]
    max_items: u32,
    stripe: Stripe,
}

static CHECKOUT: Config<Checkout> = Config::new("checkout");    // the service's own
// Config::new("c").shared(): one value for the app, granted to services that read it
// Config::new("c").global(): one value for the app, provided to every service

let cfg = CHECKOUT.get();   // an Arc snapshot; never fails
```

Defaults stay in code (`serde(default)`, `Option`); the schema only says the
field is not required.

### The parser derives the schema from the type

The parser lowers the declared type to JSON Schema (2020-12) and stores it in
the metadata (`meta.v2 Config.json_schema`). No build is needed to know a
config's schema, so a config file is validated as it is typed, `encore check`
needs no compiler, and Encore Cloud can validate a commit's values before
anything builds.

Because the value is decoded by the language's own deserializer, the parser
**refuses any type it cannot describe exactly** (custom `Deserialize`,
`deserialize_with`, `untagged`, unknown external types…) rather than
approximate it. The runtime still deserializes after validating, and a failure
there is reported as a disagreement between the two, never applied in part.

### Secret fields name a secret of the config's own scope

```rust
struct Stripe {
    endpoint: String,
    #[config(secret = "StripeKey")]
    api_key: Secret,
}
```

A config's value can't hold a secret; a field names the secret it reads
instead, and is absent from the values (setting it is an error). The secret
has the config's own scope — a service's own `Config` reads that service's
own secret, a shared config a shared secret, a global config a global
secret — so the field's type is the plain secret type in every SDK, and says
nothing of scope. The secret is declared in code as any secret is, and a
field naming one the app doesn't declare with that scope (for a service's
own config, in that service) is an error. Reading the config records a use
of the secret as reading the secret would: a shared one for each reading
service, the service's own, or none for a global one. The runtime resolves
it through the secrets manager, so it rotates with the secret; a different
secret per environment is what secrets' own per-environment values are for.
A secret field inside a list or map is refused, and so is one inside a union
(a Rust enum's variant): a secret field has one path in the value, where the
runtime puts its placeholder, and inside a union that path depends on the
member a value picks. For the same reason a recursive type (one that refers
to itself, directly or through others) can't hold a secret field: the field
would be at every depth of a value.

### One file per config, layered

```
orders/checkout.config.toml               every environment
orders/checkout.production.config.toml    production-type environments
orders/checkout.@prod-eu.config.toml      the environment named prod-eu
orders/checkout.user.config.toml          the user override: a developer's own values
flags.config.json                         a shared or global config, at the app root
```

TOML and JSON are accepted, not YAML: values are set in files by tools as
well as by hand (`encore config set`, the `config_set` MCP tool), and while
`toml_edit` and `jsonc-parser` edit a file keeping its comments and layout,
nothing comparable is mature for YAML — the candidate, `yaml-edit`, is a
young parser of its own beside the one values are read with. A YAML config
file is reported rather than ignored. Layers, lowest first: code defaults,
the base file, the environment-type overlay, the environment-name overlay,
Encore Cloud's value, the user override. The user override applies on a
developer's own `encore run` only, never in tests, and is gitignored
(`*.user.config.*`); `user` is therefore not a name an environment type can
take. They merge with JSON Merge Patch
(RFC 7396): objects merge, arrays and scalars replace, `null` deletes back to
the code default. Each layer is checked as a partial value so a mistake is
reported in the file that makes it; the merged value is checked in full.

A file named like a config but for none the directory declares is ignored —
other tools use the pattern (`jest.config.json`) — unless the name is close to
a declared config's, which is reported as a likely typo. So is one the app's
`.gitignore` or `.encoreignore` leaves out, as the parser leaves out an
ignored source file: it is no value a deploy from the repository has. The
user override is the exception, gitignored by design and read all the same.

### Editors check files against schemas the daemon serves

The daemon serves each config's schema on its local HTTP listener, at
`/schemas/<app-id>/<config>.json`, and `encore config link` names it in every
config file the way each format's tooling reads it: `#:schema <url>` (TOML,
taplo), or a `"$schema"` key (JSON), which is not part of the value. What is served is for one file:
nothing is required, since most files are overlays, and a secret field
accepts no value. Completeness stays the daemon's to check. The app id is
Encore Cloud's once the app is linked, so a committed URL is the same for the
team; an unlinked app's id is its directory's name.

### Values change while the process runs

The runtime config carries each config's schema and value; the runtime
validates every value at startup and refuses to start on an invalid one. New
values come from a config source — locally, a file the daemon rewrites when a
config's resolved value changes, without restarting anything — and are
validated, swapped atomically and announced to `on_change` subscribers; an
invalid one is logged and ignored, keeping the last good value. A subscriber
gets each revision's own value, at most once; values that come faster than it
is called are coalesced to the latest.

Locally the config files are inputs of the parse session, as source files
are: the session lists the directories configs are declared in, the watcher
hands it their edits (a file made or removed included), and each config's
value for an environment, with what is wrong with its files, is a tracked
query over its files and its declaration. An edit to one config's file, or
to the type declaring it, recomputes that config alone, and parses nothing.
`encore run` rewrites its live file, and reports or clears config problems,
when that output changes; the daemon's config API reads the same output.
What has no session (`encore test`, `encore exec`, `encore infra config
generate`) lists the same directories the same way and resolves them with
the same functions.

### Encore Cloud gets its values from the build

Encore Cloud deploys a build without its source, so the build resolves the
values: `encore build --metadata-out` writes `config_values`, every declared
config's value for each environment type Encore Cloud deploys to
(development, preview, production), alone and with each `@<name>` overlay the
files have (build ADR 0005), from the files as the parse the build is made
from has them, so that an edit while it builds is in neither the code nor
the values. A deploy takes the values of its environment's
type and name, or of its type alone when no overlay names it, and puts them
in the runtime config with no schema, which the supervisor gives them from the
image. Values that are wrong for a target are its errors, and a deploy to it
is refused with them; the build goes ahead, since the app may never deploy
there. Each target also says where its values come from, as `encore run`'s
config inspection does: the files each is layered from, each with what it
sets, and which file and line set each field (`sources`), whether or not the
values are valid, so a dashboard without the source can show them and point
at a wrong one. What a file writes into a secret field is redacted there.
Its errors are also written structured (`diagnostics`), each with the file,
place and config it is about, with the warnings beside them. No value holds a secret field: the runtime puts the placeholders in, so
the platform never reads or names a secret through config.

### A config name has one scope, and a service is given only its configs

A config name has one scope across the app, as a secret's has: a name
declared shared or global can't also be a service's own, in any service,
though several services may each declare their own config of one name. So the
configs given to one service have distinct names, and the runtime and every
SDK look a config up by its name alone, whatever its scope.

Each value in the runtime config names the services it is given to
(`AppConfig.services`), as an
app secret's does: a service's own config its service, a shared one the
services whose code reads it, a global one `"*"`. Services' own configs of one
name are separate entries, each naming its service. The supervisor gives a
service's process only the configs given to it, so another service's own
config, or a shared one it doesn't read, never reaches it. The container spec
declares each config's services too, worked out from the same scope and
usage, and a shared value that names none (e.g. from a self-hosted infra config)
is given to those, as it is given the spec's schema.

### Self-hosted environments get their values in the infra config

An environment Encore Cloud doesn't deploy is configured by its infra config,
which lists each config's value (`app_configs`: a name, the service for a
service's own config, and the value). The schemas stay with the code: the
build writes every declared config's schema into each image's container spec,
as it does the app's metrics, and the supervisor gives each value the image's
schema, refusing to start on a value for a config the app doesn't declare. An
infra config therefore holds values a person can edit, and can't go on
validating them against a schema an older build declared. A declared config
the infra config leaves out is read with its code defaults.

`encore infra config generate` writes every declared config's value for the
environment `--env-type` and `--env` name, taken from the build's
`config_values` as Encore Cloud's deployer takes them, so the values are the
build's wherever it is deployed from, and no checkout is needed. A secret field
is left out, as in every value.

### Every SDK, the same model

Each SDK declares configs with the same three scopes, reads a snapshot that
never fails, hears of new values, and states constraints and secret fields
in its own idiom. The parser lowers each language's types with the same
refusal rule, against how that language's decoder reads them.

| | Rust | Go | TypeScript | Python |
|---|---|---|---|---|
| Declare | `static C: Config<T> = Config::new("c")` | `var c = config.New[T]("c")` | `export const c = config<T>("c")` | `c = Config[T]("c")` |
| Shared / global | `Config::new("c").shared()`, `.global()` | `config.New[T]("c", config.Options{Scope: config.Shared})`, `config.Global` | `config<T>("c", {scope: "shared"})`, `"global"` | `Config[T]("c", scope="shared")`, `"global"` |
| Read | `C.get()` → `Value<T>` | `c.Get()` → `T` | `c()` → `T` | `c.value` → `T` |
| Changes | `C.on_change(f)` | `c.OnChange(f)` | `c.onChange(f)` | `c.on_change(f)` |
| Type | `#[derive(Deserialize, ConfigType)]` struct/enum | struct, `json` tags | interface / type alias | `@dataclass`, `TypedDict`, `Enum` |
| Optional | `Option<T>`, `serde(default)` | pointer, `omitempty`, `config:"optional"` | `field?:` | a default, `NotRequired` |
| Constraints | `#[config(min = 1)]` | `config:"min=1"` | `number & Min<1>` | `Annotated[int, Min(1)]` |
| Duration | `config::Duration` | `config.Duration` | `Duration` | `datetime.timedelta` |
| Secret field | `#[config(secret = "K")] k: Secret` | `K *secrets.Secret[string]` + `config:"secret=K"` | `k: Secret<"K">` | `k: Secret[str] = Secret[str]("K")` |

The constraint names are the same everywhere: `min`, `max`, `min_len`,
`max_len`, `pattern`, `min_items`, `max_items` (TypeScript and Python spell
them as types: `Min`, `MaxLen`, …). A field without a default must be set:
in Go, whose decoder takes a missing field as its zero value, a field is
required unless it is a pointer or tagged optional, so that a forgotten
value is caught rather than read as zero. Test-scoped values
(`testing::set_config`) are Rust's alone for now, as test-scoped secrets
are; the other SDKs' tests read the `test` overlay.

## Considered Options

- **Schema derived by the SDK at build time** (`schemars`, pydantic, zod, Go
  reflection) and extracted by running the built service. Exact by
  construction, but needs a build to know any schema, and four different
  derivers. Rejected in favour of the parser's static view.
- **A hand-written JSON Schema per config, with generated types.** Language
  neutral, but a second artefact to keep in step and a codegen step.
- **Secrets named in config values** (`api_key = { secret = "StripeKey" }`).
  Lets a value pick a secret per environment, but makes grants depend on
  values. Deferred: if a dynamic set of credentials needs it, it gets its own
  clearly marked type.
- **One `encore.config.toml` per directory with a table per config.** One file
  per config instead: the file is the value, a schema maps to a file, and
  errors point at a file that belongs to one config.
- **CUE**, as Encore v1 used: a barrier for most users, and v1 config could not
  change at runtime.

## Consequences

- Every SDK needs a lowering from its types to the shared schema model
  (`encore_appconfig::schema`), each with its own refusal list; Go and
  TypeScript build on their existing type layers, Rust and Python on narrow
  type-definition resolution.
- In v1 a shared config is declared once, as a shared secret is; several
  services reading it with their own (partial) types is a later relaxation.
- Encore Cloud's layer and a dashboard editor are follow-ups. A self-hosted
  environment gets its values from its infra config at startup, so a new
  value needs a restart: a config source it can be given new values through
  is a follow-up too.
