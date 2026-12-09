# A page of another site may write only where it is trusted

A browser lets a page of any site send a GET, a HEAD, or a POST whose body is
a form, `text/plain`, or untyped (a `Blob` or `ArrayBuffer`) to any host, with
the host's cookies, and asks no CORS preflight first: CORS only keeps the
answer from the page. So a page of another site can act as whoever visits it
on any endpoint authenticated by cookie. Encore's Go and TypeScript frameworks
decode a `text/plain` body as JSON, so typed endpoints were open to it; so are
typed endpoints that take no body or only path and query fields, raw
endpoints, and the routes of other frameworks behind the gateway that bring no
CSRF protection of their own (Express, FastAPI, Flask, axum, `net/http`).

We decided that **a gateway refuses a public request
with an unsafe method that a browser sent from another origin, unless the
origin is trusted or the path is exempt**, with 403 `permission_denied`,
before routing, Middleware, or forwarding. The check follows Go's
`net/http.CrossOriginProtection` (Go 1.25), and trusts what the gateway's CORS
policy already allows:

1. **GET, HEAD, and OPTIONS pass.** A preflight is the CORS policy's to answer,
   and a WebSocket's handshake is held to it (ADR 0006).
2. **`Sec-Fetch-Site: same-origin` or `none` passes.** The browser says the
   page is the gateway's own, or that no page sent it (an address typed, a
   bookmark).
3. **Any other `Sec-Fetch-Site`** (`cross-site`, `same-site`) passes only if
   the origin is trusted or the path is exempt. A sibling subdomain is
   another origin.
4. **No `Sec-Fetch-Site` and no `Origin` passes**: no browser sent it, but
   curl, a server, a webhook, or a native app.
5. **No `Sec-Fetch-Site` but an `Origin`**, from a browser older than 2023,
   passes if the origin is of the gateway's own host, compared as ADR 0006
   compares it (the host as a proxy in front names it, ports left out being
   the scheme's, the scheme not compared), or is trusted, or the path is
   exempt.

**An origin is trusted** if it is in the gateway's `csrf.trusted_origins`, or
if the gateway's CORS policy allows it for what the request carries: with
cookies or an `Authorization`, only an origin allowed credentials, which the
frontends that list the gateway are (parser ADR 0020); without, any origin
allowed without credentials, which is every one unless listed. An origin may
read the answer to a request it is allowed to send, so it may send it.
`trusted_origins` adds the origins that may send but not read: another site of
the app's that posts a form to it, as Django's `CSRF_TRUSTED_ORIGINS` does.
With the gateway's CORS off, only `trusted_origins` is trusted, as in Go.

**A path is exempt** if it matches one of `csrf.insecure_bypass_patterns`,
for the flows where a page of another site posts to the app on purpose: a
SAML assertion consumer, Sign in with Apple's `form_post`, a bank's 3-D Secure
return. A pattern is a path, written decoded as Middleware's `path`
predicates are, and matched against the path ADR 0009 prepares, so an
encoded spelling cannot widen it. As in Go, `/a/b` matches that path only,
and `/a/` matches every path under it. A pattern Go would read as more than a
path is refused when the config is read, rather than meaning something else
here: one that does not start with `/` (Go's method or host), or that holds a
`{name}`, `{name...}`, or `{$}` wildcard.

The check is on unless turned off, and both lists default to empty:

```jsonc
{
  "csrf": false
}
```

```jsonc
{
  "csrf": {
    "trusted_origins": ["https://www.example.com"],
    "insecure_bypass_patterns": ["/auth/saml/acs", "/payments/return/"]
  }
}
```

It is set where `cors` and `paths` are: in `encore.gateway.json`, a service's
`gateway` section, and a self-hosted infra config's `gateways.<name>`.
`"csrf": true` is refused, as `"cors": true` is: the check is on unless turned
off, so `true` would say nothing. Leave `csrf` out, or give `{}`, for the
default.

A trusted origin is written exactly as a browser sends `Origin`: `http` or
`https`, a lowercase host, and a port only if it is not the scheme's, with no
path, query, fragment, or trailing `/`, no `*`, and never `null`. Any other
spelling is refused when the config is read, with the one to write instead
(`https://X.com:443` would never match; a browser sends `https://x.com`),
rather than normalized, so that the file says what is compared.

It applies wherever a gateway takes a public request (the container edge,
Gateway Programs, relays, and the local gateways of `encore run`), not to
calls between services, which no page sends. A relayed request is judged
where CORS is (ADR 0004): not by the edge that relays it, which applies no
policy, but by the receiving edge, through the gateway the relay names, with
the host the client sent it to, which the relay carries signed in
`x-forwarded-host`. `Origin` and `Sec-Fetch-Site` are relayed as they came.

A refusal says why in its message (`cross-origin POST from
https://evil.example: origin not trusted, as the CORS policy does not allow it
(origin not allowed), and path not exempt`), and how the app lets it through:
the gateway's `cors`, `csrf.trusted_origins`, or
`csrf.insecure_bypass_patterns`. It carries the CORS policy's headers, so an
allowed page can read it. It is recorded as any of the policy's refusals:
`error.type: cors_rejected` and the reason in `encore.cors.refusal` on the
span, as a WebSocket's is (ADR 0006), so what watches for one sees the other.

## Consequences

- Typed endpoints keep decoding a body whatever its `Content-Type`: a page of
  another site no longer reaches them with one, and clients that are no
  browser (`curl -d`, `fetch` with a string body) keep working.
- No tokens, and nothing for a frontend to send: an app with its frontend on
  the gateway's origin, or on one its CORS policy allows, needs no
  configuration. Neither do public APIs, which the CORS policy allows from any
  origin without credentials.
- A flow in which a page of another site posts to the app with its cookies is
  refused until its path is exempt, including on routes of other frameworks
  that exempted it themselves (Django's `@csrf_exempt`).
- A gateway with its CORS off trusts no origin of another page until
  `trusted_origins` lists it, which an app that took CORS out of the gateway
  may not expect: `encore run` warns at start of each such gateway that says
  nothing of `csrf`. Giving `"csrf": {}` keeps the check and silences it.
- An app with CSRF protection of its own keeps it, and both must pass. A
  Django app's `CSRF_TRUSTED_ORIGINS` needs listing in `trusted_origins` too,
  unless its CORS policy allows them, or `"csrf": false`.
- GET is not checked, as in every framework: an endpoint with side effects
  that answers GET can still be triggered by a link or a redirect, with
  `SameSite=Lax` cookies. Encore gives a typed endpoint with no request GET
  and POST by default, which is a separate decision.
- A request without credentials from an origin the CORS policy allows passes,
  so an endpoint that authenticates by network position alone (an intranet,
  `localhost`) is not protected by this check under the default policy.
- A browser without `Sec-Fetch-Site` is judged by `Origin` and the host,
  without the scheme; HSTS keeps an `http://` page of the same host from
  being one.
- `cors_check` and the dev dashboard, which simulate how a page's request
  fares against a gateway's CORS policy, report this check's verdict beside
  it: trusted by `trusted_origins`, trusted by the CORS policy, exempt by a
  pattern, or refused. Otherwise they would call a POST allowed that the
  gateway refuses.
- The CORS policy's own origin lists are compared exactly too, and checked
  only for `*`; they could be held to the same spelling as `trusted_origins`.
