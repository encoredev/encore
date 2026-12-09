# Encore Error Code Explanations (`ENC####`)

Every directory here corresponds to one [`ErrorCode`](../errors.rs) registered in
`register_errors!`. These markdown files are the single source of truth for four
surfaces:

1. **Terminal (`encore explain ENC####`)** — rendered by
   `encore_parser::render::explain`.
2. **Local MCP (`docs_get` / `docs_search`)** — served as full Markdown via
   `encore_parser::render::explain_markdown`.
3. **Website (`https://encore.dev/docs/errors/ENC####`)** — synced to
   `encoredev/www` with `npm run sync:error-codes`.
4. **LLM Markdown (`https://encore.dev/docs/errors/ENC####.md`, `/llms.txt`,
   `/llms-full.txt`)** — served directly from the synced docs pages.

## Directory layout

```text
ENC####/
  common.md       Required. Shared explanation, starting with `# <Title>`.
  typescript.md   Optional. Starts with `## TypeScript`.
  go.md           Optional. Starts with `## Go`.
  python.md       Optional. Starts with `## Python`.
  rust.md         Optional. Starts with `## Rust`.
```

Every `<lang>.md` file on disk must be listed in the code's `examples: [...]`
list in `../errors.rs`, and every language in `examples` must be in `applies`.

## Recommended structure for `common.md`

Use plain CommonMark/GFM (no MDX/JSX) so the files render cleanly in the
terminal, MCP, GitHub, and the website:

```markdown
# <Short title>

<1–2 sentence summary of what happened. Used as the page meta description and
opening paragraph.>

## Why this happens

<Detailed explanation of the underlying Encore rule, why it exists (static
analysis, IAM least-privilege, cloud provisioning limits, routing), and the
distinct causes that trigger this code.>

## How to fix

<Concrete, actionable steps to resolve each cause — exact manifest keys, SDK
patterns, or CLI commands.>

## Workarounds

<Optional. Include when there are real-world patterns where static analysis or
cloud limits get in the way (e.g. dynamic names, shared libraries, third-party
wrappers, gradual migrations). Omit if no meaningful workaround exists.>

## Related

- [Relevant docs page](https://encore.dev/docs/...) — brief context
- [ENC####: Related error](https://encore.dev/docs/errors/ENC####) — brief context
```

### Section ordering and website rendering

- Both `ErrorCode::explanation(lang)` (Rust) and `scripts/sync-error-codes.ts`
  (in `www`) automatically insert the per-language section(s) immediately before
  `## Related` (if present), keeping related links at the bottom of the page.
- On the website, codes with two or more `<lang>.md` files render their language
  sections in tabs (`<CodeTabs>`); `/docs/errors/ENC####.md` expands every tab
  with its language label for LLMs.
- Use full `https://encore.dev/docs/...` URLs for internal docs links:
  `encore explain` and MCP keep clickable absolute URLs, while `www` rewrites
  them to relative `/docs/...` paths and verifies every target with
  `npm run check:docs`.

## Per-language files (`<lang>.md`)

- Start with `## TypeScript`, `## Go`, `## Python`, or `## Rust`.
- Show realistic **before (`❌`) and after (`✅`)** code using Encore v2 SDK
  APIs (`@encore.dev/sdk/...`, `sdk.encore.dev/v2/...`, `encore.*`, `encore::*`).
- Use `###` subheadings when showing multiple scenarios (such as a direct fix
  and a workaround or cross-service pattern).
- Keep each `explain_markdown(code, lang)` response under 24 KiB (the MCP
  response budget, enforced by `tests/error_codes.rs`).

## Testing and syncing

```bash
# In encore: validate registry, markdown structure, links, and renderer
cargo test -p encore-parser --test error_codes
cargo test -p encore-parser render::explain_tests

# In www: sync into content/docs/errors/ and verify
npm run sync:error-codes
npm run check:docs
```
