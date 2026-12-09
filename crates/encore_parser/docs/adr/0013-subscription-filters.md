# A subscription's filter is a CEL condition portable across clouds

A subscription can filter which messages from its topic it receives. GCP
Pub/Sub and Amazon SNS both filter in the cloud so unwanted messages are never
stored, delivered, or billed (SQS filters via its feeding SNS subscription).
The two clouds do not share syntax or capabilities: GCP supports `=`, `!=`,
`hasPrefix`, presence checks, and general `AND`/`OR`/`NOT`; SNS supports
policy objects without general negation and enforces distinct attribute and
combination limits.

A subscription's filter is written in a portable subset of
[CEL](https://cel.dev) — the same expression language used by Encore policies —
parsed by the `cel` crate in the parser, validated against both clouds' limits,
and stored in app metadata as a normalized tree (`PubSubFilter`) that each
deployer renders for its cloud.

## The language

```text
attrs.region in ["eu-west-1", "eu-north-1"] && !attrs.kind.startsWith("test-")
```

- `attrs.k == "v"`, `attrs.k != "v"` (either operand order),
  `attrs.k in ["a", "b"]`, `attrs.k.startsWith("p")`. Attribute names with
  characters outside letters/digits/`_` or CEL reserved words use bracket
  syntax: `attrs["iana.org-lang"]`.
- `has(attrs.k)` or `"k" in attrs`: presence check.
- `&&`, `||`, `!`, and parentheses. Negated list membership is
  `!(attrs.k in [...])`.
- Values are non-empty strings (double or single quoted with CEL escapes),
  without `"`, `\`, or control characters, at most 1024 bytes. Numbers,
  ordering, `endsWith`, `contains`, `matches`, macros, ternary `?:`,
  attribute-to-attribute comparisons, and body filtering are rejected (GCP
  cannot express them).

## Missing attributes

Standard CEL errors when indexing a missing map key. Filters instead evaluate
a missing attribute as the empty string (matching how policies read absent
tags). Because no filter value or prefix may be empty, any positive value test
evaluates false when an attribute is absent and its negation evaluates true
(`attrs.kind != "test"` matches messages without `kind`). Every test therefore
has an exact negation, letting the parser push `!` down to leaf predicates —
required by SNS.

Because SNS `anything-but` does not match absent attributes, negated tests
render alongside `{"exists": false}` unless the filter also requires the
attribute's presence. SNS `{"exists": false}` requires at least one attribute
on the message, which Encore-published messages satisfy via
`encore_traceparent`.

## Limits and validation

A filter failing validation is `ENC0051` and excludes its subscription from
metadata so it cannot accidentally receive unfiltered traffic:

- Attribute names must be valid on both clouds (letters, digits, `_`, `-`, `.`;
  no leading/trailing `.` or `..`; ≤ 256 bytes) and may not use reserved
  prefixes (`AWS.`, `Amazon.`, `goog`, `encore_`, `encore-`) or SNS policy
  keywords (`prefix`, `exists`, `anything-but`, …).
- No single attribute may have two conjunctive value tests in the same
  disjunctive alternative (SNS forbids `attrs.k.startsWith("a") && attrs.k != "ab"`),
  nor contradictory presence/absence tests.
- Rendered filters must fit within GCP's 256-byte limit and SNS's 5-attribute /
  150-combination limits.

## Cloud translation and runtime evaluation

The parser stores the normalized tree (`all_of`, `any_of`, leaf predicates) in
metadata; `encore_pubsub_filter` implements the canonical GCP and SNS
renderers:

- **GCP** renders the tree directly (`AND`/`OR`/`NOT`, `hasPrefix`, explicit
  parentheses). Changing a filter on GCP replaces the subscription (moving
  backlog via snapshot and seek).
- **SNS** expands to disjunctive normal form (`$or` across alternatives when
  needed) so each alternative tests each attribute at most once and combination
  counts are exact.
- **Only the parser parses CEL.** Both the daemon's local broker and the SDK
  core's test runner evaluate the pre-parsed `PubSubFilter` tree directly
  (`encore_pubsub_filter` keeps `parse` behind a cargo feature disabled in
  `encore_sdk_core`), keeping the `cel` / ANTLR parser out of every SDK native
  library.
- **Local broker semantics.** The local broker filters at enqueue time and
  again at delivery. Changing a subscription's filter discards non-matching
  waiting/retrying messages (in-flight deliveries finish; dead letters remain
  inspectable and are discarded on release if excluded).

## Considered Options

- **GCP's filter syntax or cloud-specific filters**: rejected — non-portable
  across clouds and diverges between local and cloud behavior.
- **Custom expression language (`expr` subset)**: rejected in favor of CEL so
  Encore has one expression language across policies and subscription filters,
  using the existing `cel` crate AST.
- **Shipping `cel` in `encore_sdk_core`**: rejected — adds ~2 MB and ANTLR to
  every language SDK just to re-parse what the parser already parsed.
- **Body filtering**: deferred — SNS supports it, GCP Pub/Sub attribute filters
  do not.
