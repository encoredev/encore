# Encore SDK loaded with `require()`

A JavaScript or TypeScript file loads an `@encore.dev/sdk` module using CommonJS `require()` instead of an ES module `import`.

## Why this happens

Encore's static analyzer discovers infrastructure resources (databases, Pub/Sub topics, object storage buckets, caches, secrets, configs) and computes least-privilege service permissions exclusively by analyzing **ES module `import` statements**. It does not follow CommonJS `require()` calls.

This diagnostic is reported as a warning, but if left unaddressed any resource loaded via `require()` will **not** be provisioned or granted IAM permissions to your service, leading to missing-resource or permission errors at runtime.

## How to fix

1. Replace `require("@encore.dev/sdk/...")` with a static ES module `import`:

```ts
// ❌ ignored by Encore's static parser
const { Database } = require("@encore.dev/sdk/storage/postgres");

// ✅ analyzed statically by Encore
import { Database } from "@encore.dev/sdk/storage/postgres";
```

2. If your package currently defaults to CommonJS:
   - Add `"type": "module"` to `package.json` (recommended for new Node/TypeScript services), **or**
   - Rename the file using `@encore.dev/sdk` to `.mjs` (or `.mts` for TypeScript).

## Workarounds

- **Legacy CommonJS codebase that cannot switch `"type": "module"` all at once**: keep your Encore resource declarations in a dedicated `.mjs` (or `.mts`) file using ES `import` statements, export permissioned helper functions or handles from it, and load that module asynchronously from CommonJS code via dynamic `await import("./infra.mjs")`. Encore analyzes the `.mjs` module statically while the rest of your CJS code remains untouched.

## Related

- [ENC0001: Syntax error](https://encore.dev/docs/errors/ENC0001) — JavaScript/TypeScript parse errors
- [ENC0004: Invalid resource binding](https://encore.dev/docs/errors/ENC0004) — declaring resources at module scope
- [ENC0034: Invalid use of an infrastructure resource](https://encore.dev/docs/errors/ENC0034) — passing permissioned handles across modules
