# api-framework

Two Go services whose endpoints are declared with Encore's declarative Go API
framework (parser ADR 0023):

- `users` declares its `api.Service[*Service]` tree in `package main`, composing
  `admin.Routes` from the `users/admin` subpackage via `api.Sub`, attaches
  middleware with `srv.Use`, and serves with `encore.Run(srv)`.
- `orders` declares its `api.Service[*Service]` tree with service-level
  `Expose: []string{"api"}` and a value-receiver sub-group via `api.Sub`, and
  calls `users`'s private endpoints and streams via its generated client.

Run it with `encore run` from this directory, then `encore check < check.txt`.

`check.txt` sends a body whose object has a member named `__proto__`, which
`Tag` must take as a member like any other; has `Remember` set cookies whose
values hold `+/=` and a date, which `Recall` must read back as they were
set; and ends with requests the framework refuses, to hold it to its error
responses.
