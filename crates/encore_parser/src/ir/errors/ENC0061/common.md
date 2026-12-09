# Policy violation

A component or link in your application (a domain, service, frontend, gateway, resource, endpoint, or link between them) violates an architectural policy whose `require` expression evaluated to `false`.

## Why this happens

Encore evaluates every policy in `encore.app.json` and `encore.domain.json` against the application graph extracted from your code and manifests:

- Policies with `"effect": "deny"` (the default) emit an **error** that blocks deployments.
- Policies with `"effect": "warn"` emit a **warning**.
- Neither blocks local development: `encore run` still serves your app while reporting policy findings alongside it, and `encore policy check` evaluates all policies on demand.

```text
error[ENC0061]: policy violation in `pci-writes`: reports writes PCI data in ledger
 --> reports/api.ts:6:9
  |
6 |   await ledger.exec`update entries set amount = 0`;
  |         ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ reports writes ledger here
  |
 ::: encore.app.json:8:46
  |
8 |       "require": "within('billing/payments', self.service.domain)",
  |                                              ------------------- no domain
  |
 ::: reports/encore.service.json:1:11
  |
1 | { "name": "reports", "lang": "typescript" }
  |           --------- reports is in no domain
```

The diagnostic highlights the exact code or manifest site that triggered the violation, plus each failing sub-expression in `require` and the value that caused it to fail.

> **Policies fail closed**: if evaluating `require` raises a runtime CEL error (most commonly indexing a missing map key such as `app.services['billing']`), Encore treats the subject as violating the policy. Guard optional map lookups with `has()` or `in`. Tags are the one exception: missing tags evaluate to `""`, so `self.tags.data == 'pci'` is simply `false` (use `has(self.tags.data)` to check presence).

## How to fix

1. **Fix the offending code or component** so it satisfies the policy — for example, switch a write handle to read-only (`db.read()`), move a service into the required domain, add the required tag, or route calls through an approved service/gateway.
2. **Narrow the policy's `match` expression** (or add an explicit exception) if the policy should not apply to this subject.
3. **Fix fail-closed CEL runtime errors** in `require` by guarding optional lookups with `'key' in map` or `has(...)`.

## Workarounds

- **Rolling out a new policy incrementally**: set `"effect": "warn"` on the policy while teams fix existing violations, track remaining warnings with `encore policy check`, and flip `"effect"` to `"deny"` once the repo is clean.
- **Debugging why an expression evaluated to `false`**: run `encore policy eval` (or the MCP `policy_eval` tool) to inspect the exact values of `self`, `app`, and `domain` on the failing subject.

## Related

- [ENC0060: Invalid policy](https://encore.dev/docs/errors/ENC0060) — policy syntax, subject kinds, and CEL type-checking rules
- [ENC0057: Invalid domain definition](https://encore.dev/docs/errors/ENC0057) — grouping services into domains for `within(...)` rules
- [ENC0059: Invalid tags](https://encore.dev/docs/errors/ENC0059) — classifying components and resources with tags
