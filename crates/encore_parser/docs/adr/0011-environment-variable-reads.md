# Environment variable reads are recorded where the code names them, best effort

**Status:** accepted (2026-10-25)

Encore Cloud lets an app's environment variables be set per environment, and
its dashboard wants to say which code reads a variable, and which variables
the code reads that nothing sets. The variables are not declared anywhere: an
app reads them through each language's standard library. We decided the
parser records every **read whose name the code writes out**, in every
language, and that this is best effort: a read Encore cannot name is left
out, and nothing about a read is ever an error.

## What is a read

| Language | Reads |
|---|---|
| Go | `os.Getenv("X")`, `os.LookupEnv("X")` |
| TypeScript / JavaScript | `ENV.X`, `ENV["X"]`, `const { X } = ENV`, where `ENV` is `process.env` (the global `process`, or one imported from `process`/`node:process`), `env` imported from those, `Bun.env` or `import.meta.env`; and `Deno.env.get("X")` |
| Rust | `std::env::var("X")`, `std::env::var_os("X")`; `env!("X")` and `option_env!("X")`, read when the code is compiled |
| Python | `os.getenv("X")`, `os.environ.get("X")`, `os.environ["X"]` |

The module or object is resolved the way the language's frontend resolves
SDK names, so an alias (`import sys "os"`, `from os import getenv`, `use
std::env`) is followed and a local that shadows the name is not one. A write
(`os.Setenv`, `process.env.X = …`, `del os.environ["X"]`) is not a read. A
read whose name is computed (`os.Getenv(key)`) is not recorded, and neither
is one through a constant holding the name: following constants is a dataflow
question the frontends do not answer.

## Why best effort, unlike resource usage

ADR 0004 makes resource usage strict because a usage grants a permission: a
usage Encore cannot read must be an error, or the service is denied what it
needs. A read of an environment variable grants nothing. The platform hands
every service the variables its environment sets, whether or not the code is
seen to read them, so a missed read costs a hint in the dashboard and nothing
at runtime. Refusing to build an app over a computed name would cost far more.
So the recorded reads are what the code is *seen* to read, not all it reads,
and a consumer may not take a variable missing from them as unused.

## Whose read it is

A read belongs to the service or file-declared frontend whose root holds its
file, the deepest root when they nest (a usage record's attribution, ADR
0004). A read in no such root is **unowned**: shared library code, which any
service that imports it may run, and the source alone does not say which.
They are kept rather than dropped: a shared config helper is a common place
to read the environment.

## In the metadata

`EnvVarUsage { name, records { recorded_at, at_build } }` appears in a
service's `ResourceUsage.env_vars`, a file-declared frontend's
`FrontendDef.env_vars`, and the app's `Resources.unowned_env_vars`. A
service-hosted frontend's reads are its service's. The reads stay out of the
permission-level usage (`app_usage`), which only says what services are
granted.

## Consequences

- A frontend's reads include the build-time variables its bundler inlines
  (`NEXT_PUBLIC_*`, `import.meta.env.VITE_*`); the metadata does not tell
  those from reads at run time, except for Rust's macros.
- A new way to read the environment (a library, a framework's own object) is
  a new row in a frontend's recognizer, not a new mechanism.
