# Experimental features are opted into in `encore.app.json`

Some features are ready to try before their declaration or behavior is
stabilized. An app opts into each **experimental feature** by name in the
`features` list of `encore.app.json`, and the parser rejects uses of an
experimental feature that the app has not opted into, explaining what to add:

```jsonc
{
  "features": ["example"]
}
```

## Decisions

- **Explicit per-feature opt-in.** Listing one feature never enables others.
- **Enforced by the parser.** The parser validates `features` names (rejecting
  unknown names) and checks experimental feature uses at their declaration
  sites. Nothing downstream re-checks because an app with parser errors does
  not run, build, or deploy.

## Consequences

- When a feature graduates to stable, its opt-in is no longer required, and
  its name remains accepted in `features` with a warning (`ENC0047`) so apps
  listing it continue to parse without breaking (for example, `"workers"` and
  `"clickhouse"` graduated and now warn as no-ops).
- The `encore.app.json` JSON schema enumerates valid `features` names for
  editor validation.
