# Unknown frontend in gateway CORS (no longer reported)

Encore no longer reports this error. Older versions of Encore reported `ENC0067` when a gateway's CORS configuration listed an unknown frontend under `allow_frontends`.

## Why this happens

Gateway CORS policies no longer accept an `allow_frontends` field. Instead, ownership is declared from the frontend side: whenever a frontend (`encore.frontend.json` or a service's `"frontend"` section) lists a gateway in its `"gateways"` array, Encore automatically allows that frontend's origins with credentials on that gateway.

## How to fix

1. Remove `allow_frontends` from `encore.gateway.json` (using `allow_frontends` on current versions of Encore is reported as [ENC0025](https://encore.dev/docs/errors/ENC0025)).
2. List the gateway in the frontend's `"gateways"` array instead:

```json
{
  "name": "web",
  "lang": "typescript",
  "gateways": ["api"]
}
```

## Related

- [ENC0025: Invalid gateway definition](https://encore.dev/docs/errors/ENC0025) — current gateway CORS configuration
- [ENC0022: Unknown gateway](https://encore.dev/docs/errors/ENC0022) — referencing an undeclared gateway in a frontend's `gateways` list
