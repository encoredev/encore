# There is no `TypeOf(expr)`; types are resolved from declarations only

The type layer answers "what is the type *declared* here" — declaration
signatures, named/underlying, struct fields with embedded promotion, method
sets, generic substitution by explicit type arguments, constant evaluation —
and deliberately cannot answer "what is the type of this *expression*".
Function bodies get name resolution only ([`body_names`]): each identifier
occurrence is classified (local / package-scope / import / dot / universe),
never typed.

This is the line that keeps the crate from becoming a port of `go/types`
(~24k lines): inference needs assignability, untyped-constant conversion
rules, method-set-based operand resolution, and eventually the whole
checker. Every Encore analysis that touches a type touches a declaration or
an explicit type argument — a Go API handler's signature, a resource
constructor's type argument, a config struct's fields — so the capability
would be pure carrying cost.

## Considered Options

- **Full inference (`go/types` port)**: rejected. An order of magnitude more
  code than the rest of the layer combined, chasing a specification that
  moves with every Go release, to answer questions no consumer asks.
- **Partial inference** (literals, `&T{}`, obvious calls): rejected — the
  worst of both. "Obvious" grows one case at a time until it is the full
  checker, and every consumer must handle the `Unknown` fallback anyway, so
  the fallback path is the contract and the inference is dead weight.

## Consequences

- A future analysis that seems to need expression types should first be
  restated in terms of declarations and reference classification. If a
  genuine need appears, that is a new ADR superseding this one, not an
  incremental patch.
- Type errors are the Go compiler's to report. This layer resolves; it does
  not check. `Ty::Invalid` is a resolution failure value, not a diagnostic
  about the user's Go being ill-typed.
- Reference *sites* are classified syntactically (call / selector / value
  position), which is enough to distinguish a direct method call from taking
  a bare value without knowing any expression's type.
