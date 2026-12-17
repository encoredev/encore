# Encore v1 for JavaScript and TypeScript

Use `encore.dev` with the [Encore v1 framework](https://encore.dev/docs/v1/ts).
You can recognize a v1 app by its `encore.app` manifest, `encore.service.ts` files
and imports such as `encore.dev/api` or `encore.dev/storage/sqldb`.

For new projects or apps with `encore.app.json`, use the
[Cloud SDK for TypeScript](https://encore.dev/docs/ts) (`@encore.dev/sdk`).
You can keep your own HTTP framework and declare infrastructure in application code.
Moving a v1 app also requires changes to service definitions, gateways and routes.
Follow the [migration guide](https://encore.dev/docs/migrate-from-v1).
