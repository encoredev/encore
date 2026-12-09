# Invalid policy

A policy definition in `encore.app.json` or `encore.domain.json` is malformed or contains a CEL expression that failed to parse or type-check.

## Why this happens

Encore evaluates architectural policies written in [CEL](https://cel.dev) over your app's components, resources, endpoints, and links. Every policy is parsed and statically **type-checked** against Encore's policy model so typos, unknown fields, and invalid types fail immediately rather than producing silent false passes.

A valid policy in `encore.app.json` (app-wide) or `encore.domain.json` (domain-scoped):

```json
{
  "id": "shop",
  "policies": [
    {
      "name": "pci-writes",
      "subjects": ["resource_link"],
      "match": "self.resource.effective_tags.data == 'pci'",
      "require": "within('billing/payments', self.service.domain)",
      "effect": "deny",
      "message": "{self.service.name} writes PCI data in {self.resource.id}"
    }
  ]
}
```

Fields and common mistakes:

- **`name`**: DNS-label format (lowercase letters, digits, `-`, starting with a letter), unique within the file.
- **`subjects`**: one or more of `domain`, `service`, `frontend`, `gateway`, `resource`, `endpoint`, `resource_link`, `service_link`, `subscription_link`, or `exposure_link`. When multiple subject kinds are listed, `self` exposes **only the fields common to all listed kinds** — accessing a field that exists on only one kind fails type-checking.
- **`require`** (required) and **`match`** (optional): CEL expressions returning `bool`, with `app`, `self`, and `domain` in scope.
- **`effect`**: `"deny"` (default) or `"warn"`.
- **`message`** (optional): violation message template where `{...}` interpolates a CEL expression (use `{{` and `}}` for literal braces).
- **Enums vs. strings**: enum fields must be compared against enum constants, not strings — for example, `self.access == Access.WRITE` (not `self.access == "WRITE"`).

## How to fix

1. Check the diagnostic for the exact CEL syntax error, unknown field, or type mismatch.
2. If you listed multiple `subjects` and need subject-specific fields (such as `self.resource`), split the rule into separate policies — one per subject kind.
3. Replace string comparisons on enum fields with enum constants (e.g., `Access.WRITE`).
4. Test candidate expressions interactively against your live app model with `encore policy eval` (or the MCP `policy_eval` tool) and verify all policies with `encore policy check`.

## Related

- [ENC0061: Policy violation](https://encore.dev/docs/errors/ENC0061) — when a valid policy's `require` expression evaluates to `false`
- [ENC0057: Invalid domain definition](https://encore.dev/docs/errors/ENC0057) — declaring domain-scoped policies in `encore.domain.json`
- [ENC0059: Invalid tags](https://encore.dev/docs/errors/ENC0059) — tag rules for `tags` and `effective_tags`
