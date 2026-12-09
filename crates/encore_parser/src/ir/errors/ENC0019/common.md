# Infrastructure resource declared in a frontend

An infrastructure resource (such as a database, object storage bucket, Pub/Sub topic, cache, config, or secret) is declared in source code inside a standalone frontend directory (`encore.frontend.json`).

## Why this happens

A standalone `encore.frontend.json` builds static assets served to end-user browsers. Browser code has no server process, no cloud IAM role, and cannot safely hold database credentials, secrets, or direct infrastructure handles.

## How to fix

Choose the option that matches your architecture:

1. **Client-only SPA calling a backend**: move the infrastructure resource into a backend service, expose the endpoints your frontend needs on a gateway, list that gateway in `encore.frontend.json`'s `"gateways"` array, and call the backend using the generated Gateway Client (`encore_gen/gateway/<gateway>.ts`).
2. **Full-stack / SSR frontend (Next.js, SvelteKit, Remix, etc.)**: replace `encore.frontend.json` with an `encore.service.json` containing a `"frontend"` section so the server-side code runs as an Encore service with full Infra SDK access:

```json
{
  "$schema": "https://encore.dev/schemas/service.schema.json",
  "name": "web",
  "lang": "typescript",
  "frontend": {
    "gateways": ["api"]
  }
}
```

## Workarounds

- **Direct browser file uploads/downloads**: do not declare or access a `Bucket` from browser code. Instead, declare the bucket in a backend service and expose an endpoint that returns a short-lived `signedUploadUrl` or `signedDownloadUrl` (or set `public: true` for public read-only assets).
- **Shared types between frontend and backend**: keep pure type definitions in a separate shared package or file outside the infrastructure declaration module so importing types into the frontend does not pull resource constructors into the frontend directory.

## Related

- [ENC0017: Invalid frontend definition](https://encore.dev/docs/errors/ENC0017) — standalone vs. service-hosted frontends
- [ENC0027: Infrastructure resource declared in a gateway](https://encore.dev/docs/errors/ENC0027) — the same rule for standalone gateways
- [ENC0066: Infrastructure resource declared in a system test suite](https://encore.dev/docs/errors/ENC0066) — the same rule for system test suites
