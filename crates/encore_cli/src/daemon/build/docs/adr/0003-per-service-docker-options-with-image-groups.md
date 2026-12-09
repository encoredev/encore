# Per-service docker options, image groups in encore.build.toml

Docker options (`base_image`, `entrypoint`) are declared **per service** under
the `docker` key in `encore.service.json`. The service→image **grouping** (which
services share one image) is declared separately in a dedicated, committed
**`encore.build.toml`** (path overridable via `--build-config`). Services sharing
a group must have **compatible** docker options, enforced by a **compatibility
check** in the daemon.

## Considered options

- **Group owns the options** (declared once per image) — makes "shared options"
  structurally impossible to violate, but forces a group definition even for the
  common one-service-one-image case and splits config oddly.
- **Service owns the options + a compatibility check (chosen)** — keeps docker
  config next to the service, makes the zero-config default (one image per
  service, configured in its own `encore.service.json`) need no grouping file at
  all; grouping is purely additive. The cost is that "grouped services must agree"
  is a validated error rather than a structural impossibility.

## Why a separate file (not `encore.app.json` / `.encore/settings.toml`)

Image grouping is committed, team-shared **release topology** — it doesn't belong
in `.encore/settings.toml` (machine-local settings, often gitignored) and
shouldn't bloat `encore.app.json` (app identity, and JSON not TOML). It is
build-only: the parser never reads it; only the daemon's build orchestrator does.

## Consequences

- Image names must be unique across the app (a group name may not collide with an
  ungrouped service name); a service belongs to at most one group (partition).
