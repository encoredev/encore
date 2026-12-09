# A path is matched as its services read it

The gateway matched routes and Middleware on a request's path as it arrived,
while the services behind it decode a path before routing it, each its own
way: Go decodes each segment, keeping `%2F` inside it; TypeScript previously
decoded parameters but not literals; Python decodes the whole path, so `%2F`
becomes a separator; and middleware such as chi's `CleanPath` collapses `//`
in place. So `/py/site/secure%2Fdata` and `/py/site/%73ecure/data` reached a
FastAPI service's `/py/site/secure/data` past the Middleware guarding it, and
`/py/items/1%2Finternal`, routed as the exposed `/py/items/{id}`, reached an
unexposed `/py/items/{item_id}/internal`. Conversely, matching decoded while
forwarding needless escapes raw lets `/users/%68ealth` match a static exposed
`/users/health` at the gateway while falling through to a sibling
`/users/{id}` on any router that compares literal segments raw.

We decided that **a gateway validates and (when configured) normalizes a
public request's path gateway-wide before routing, Middleware, and
forwarding, matches routes and Middleware on its segments decoded, and
forwards valid remaining escapes untouched**:

- **Always refused** with 400 `invalid_argument`: a raw `\` or `%5C`, a
  control character (raw or `%00`–`%1F`, `%7F`), a `%` not followed by two
  hex digits, invalid UTF-8, a `.` or `..` segment (encoded or not), and a
  percent-encoded RFC 3986 unreserved character (`A–Z`, `a–z`, `0–9`, `-`,
  `.`, `_`, `~`, such as `%73ecure`).
- **Configurable gateway-wide** via `paths` in `encore.gateway.json` (or a
  service's `gateway` section, and self-hosted infra config), both defaulting
  to `"reject"`:
  ```json
  {
    "paths": {
      "encoded_slashes": "reject",
      "duplicate_slashes": "reject"
    }
  }
  ```
  - `encoded_slashes` (`%2F`, `%2f`): `"reject"` returns 400; `"normalize"`
    decodes `%2F` to `/` before dot-segment checks, duplicate-slash handling,
    routing, Middleware, and forwarding.
  - `duplicate_slashes` (`//`): `"reject"` returns 400; `"normalize"` merges
    runs of `/` into `/` before routing, Middleware, and forwarding.
- **Decoded for matching**: each segment of the prepared path is decoded once.
  With no encoded slash or duplicate-slash ambiguity left, every service
  splits the path where the gateway does. Middleware `path` predicates are
  written decoded (`/a:b`, not `/a%3Ab`); case is kept.
- **Forwarded without re-encoding remaining escapes**: under the `"reject"`
  defaults, accepted paths are forwarded verbatim, preserving signed paths
  and route-rewrite parameters (`%20`, `%3A`, `%C3%A9`). Under `"normalize"`,
  only `%2F` / `//` are rewritten before routing, Middleware, and forwarding.

This amends "as it arrived" in ADR 0001 and parser ADR 0020: Middleware
sees the prepared request path and matches it decoded as the router does. It
applies wherever a gateway takes a public request (container edge, Gateway
Programs, relays, and the local gateways of `encore run`), not to calls
between services.

## Consequences

- A slash can no longer be sent inside a single-segment parameter, as
  Encore's generated clients send one (`%2F`): under `"reject"` it returns
  400, and under `"normalize"` it splits into separate segments. Such values
  need a catch-all.
- Encore's Python server keeps decoding the whole path, as ASGI requires.
- Encore's TypeScript router (`sdk/ts-api`) now decodes literal segments
  before matching, aligning with Go and Python for valid escapes such as
  `%3A` and UTF-8 (`%C3%A9`).
- Both `"reject"` and `"normalize"` are safe against gateway↔service path
  confusion: `"reject"` preserves raw-path signatures and fails loud;
  `"normalize"` tolerates messy clients (`//`, `%2F`) at the cost of
  mutating the forwarded path.
- Case-insensitive third-party routers (such as Express's default) remain
  outside what path normalization can align.

## Considered Options

- **Allow `%2F` untouched (`keep_unchanged`), gateway-wide or per expose
  rule**: unsafe gateway-wide whenever a Python/ASGI service sits behind the
  gateway; per-expose-rule options cannot express structural rules (`//`,
  `..`, or `%2F` normalization) anyway because those change which route
  matches in the first place.
- **Let `//` or needless unreserved escapes (`%73ecure`) through raw**: `//`
  reopens Middleware bypasses against in-place path cleaners (chi's
  `CleanPath`), and forwarding `%73ecure` raw lets a request match a static
  route at the gateway while falling through to a sibling parameter route on
  raw-literal routers.
- **Refuse only `%2F`**: `%73ecure`, `//`, and `.`/`..` still bypass
  Middleware.
- **Forward a fully decoded path**: breaks signed paths, and a raw decoded
  path is not always a valid HTTP request target (`%20`, `%3F`).
- **Have each service check the route its gateway matched**: the runtime
  cannot learn the route from FastAPI, Flask, Django or most other routers
  before the handler runs.
