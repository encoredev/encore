# Invalid sensitive annotation in API spec

An OpenAPI specification contains a malformed `x-encore` sensitive annotation.

## Why this happens

Encore uses `x-encore` vendor extensions in OpenAPI specs to redact sensitive fields (replaced with `[REDACTED]` in traces and logs) or mark entire endpoints as sensitive (omitting request/response bodies, headers, query strings, and path parameter values from telemetry). To prevent typos from silently disabling redaction, Encore strictly validates the shape and placement of `x-encore` blocks:

- `x-encore` must be a mapping/object, and `sensitive` must be a boolean (`true` or `false` — not a string like `"true"`).
- **Document root, Path Item, or Operation**: marks endpoints as sensitive (the most specific level overrides outer levels).
- **Schema, Parameter, or Header**: marks an individual field/parameter/header as sensitive. At these locations, `sensitive` is the **only** allowed key inside `x-encore`.

## How to fix

Write `x-encore: { sensitive: true }` with a boolean value at a supported location:

```yaml
paths:
  /auth/login:
    post:
      operationId: login
      # ✅ mark the entire endpoint as sensitive
      x-encore:
        sensitive: true
components:
  schemas:
    PaymentCard:
      type: object
      properties:
        cardNumber:
          type: string
          # ✅ mark a single field as sensitive
          x-encore:
            sensitive: true
```

Check the diagnostic message for the exact OpenAPI path (such as `document root` or a schema property) and fix any unknown keys or non-boolean values.

## Related

- [ENC0012: Invalid API specification](https://encore.dev/docs/errors/ENC0012) — general OpenAPI, GraphQL, and gRPC spec validation errors
- [ENC0045: Invalid API endpoint](https://encore.dev/docs/errors/ENC0045) — marking endpoints or fields sensitive in Encore's API framework
