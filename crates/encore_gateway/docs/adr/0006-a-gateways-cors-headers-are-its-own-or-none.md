# A gateway's CORS headers are its own (or none), and WebSockets obey the CORS policy

## CORS headers

- **The gateway's headers replace a service's.** Rather than appending duplicate
  `Access-Control-Allow-Origin` headers (which browsers reject), the gateway's
  policy replaces any CORS headers set by the upstream service.
- **`*` is sent as `*`.** A browser refuses a literal `*` on a credentialed
  request, which is the protection the standard intends; echoing the origin
  instead would turn `*` into "any origin, with credentials". Wildcard patterns
  (`https://*.example.com`) are still answered with the matched origin.
- **There is no "every origin, with credentials".** Credentialed requests are
  allowed only from explicitly listed origins and the origins of frontends
  listing the gateway (ADR 0005, parser ADR 0020). The legacy
  `unsafe_allow_all_origins_with_credentials` field remains in the shared
  runtime config proto, but a gateway given it allows no credentialed origin
  and warns.
- **Opting out (`"cors": false`).** When CORS is disabled on a gateway,
  preflights are routed and forwarded to Middleware and the service like any
  other request, and responses keep whatever CORS headers the service sets.

## WebSocket handshakes

Browsers allow any page to open a WebSocket to any host with that host's
cookies and apply no CORS check to the response — they only send `Origin` for
the server to judge. **The gateway therefore refuses a WebSocket handshake from
an origin its CORS policy does not allow** with 403 `permission_denied`, before
Middleware or the service sees it:

- **The gateway's own host is allowed** regardless of the policy (compared
  against `X-Forwarded-Host` / `Host`, ignoring default ports and scheme so TLS
  termination at a load balancer works).
- **A handshake with no `Origin`** (server-to-server, native client) is
  allowed.
- **Any other `Origin`** is judged like an HTTP request: if the handshake
  carries cookies or `Authorization`, the origin must be allowed with
  credentials (e.g. a frontend listing the gateway); otherwise any origin
  allowed without credentials passes.
- **When `"cors": false`**, WebSocket origin checks are left to the service.

This applies to every WebSocket through the gateway (Stream Endpoints, raw
endpoints, GraphQL subscriptions, passthroughs). Because browsers cannot omit
cookies from a handshake, an origin allowed only without credentials is refused
as soon as cookies are present rather than silently dropping cookies and
connecting unauthenticated. Subprotocol-packed headers (`encore.dev.headers.`)
refuse origin/host spoofing headers (`X-Forwarded-*`, `Forwarded`, `Host`,
`Origin`). Refusals record `error.type: cors_rejected` and
`encore.cors.refusal` on the span.
