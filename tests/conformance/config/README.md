# config

One app, written once per language (`go/`, `ts/`, `py/`, `rs/`), that uses
the config API every SDK provides: a service's own config, layered from its
files for the environment, and a shared one. The smoke tests run `encore
check` on each with [`check.txt`](check.txt), and hold every language to the
same [`check.expected`](check.expected). `run.rs` also edits a value under
`encore run`, and checks that the app reads the new one, and that its change
listener is told of it.

Each app is written in its language's usual web framework (`net/http`,
Express, FastAPI, axum) and has one service, `configs`, exposed on the
gateway `api` at `/` (the gateway's `encore.gateway.json` in a `gateway/`
directory of its own), with a secret of its own, `ApiKey`, which the tests set
to `s3cret`.

## Configs

`settings`, the service's own config:

| Field | Type | Notes |
|---|---|---|
| `greeting` | string | |
| `max_items` | integer | at least 1, at most 500 |
| `tags` | list of strings | |
| `timeout` | duration | written `"1m30s"` |
| `feature` | `{enabled: bool, level: integer}` | |
| `motto` | string | optional: no file sets it |
| `api_key` | secret | reads the service's secret `ApiKey` |

Its files, beside `configs/encore.service.json`, each as written here:

```toml
# configs/settings.config.toml
greeting = "hello"
max_items = 10
tags = ["a", "b"]
timeout = "1m30s"

[feature]
enabled = false
level = 1
```

```toml
# configs/settings.local.config.toml: the local environment type
max_items = 20

[feature]
enabled = true
```

```toml
# configs/settings.@local.config.toml: the environment named local
max_items = 30
```

```toml
# configs/settings.production.config.toml: never applies here
greeting = "production"
max_items = 99
```

`flags`, a shared config, declared with the shared scope, and written beside
`encore.app.json`:

```toml
# flags.config.toml
new_checkout = true
```

## Requests

| Request | Response |
|---|---|
| `GET /settings` | `{"greeting", "max_items", "tags", "timeout_seconds", "feature": {"enabled", "level"}, "motto", "api_key"}`: `settings`' value now, the timeout in whole seconds, `motto` null when unset, and `api_key` the secret's value |
| `GET /flags` | `{"new_checkout"}`: `flags`' value now |
| `GET /settings/changed` | `{"greeting"}`: the greeting of the last value `settings`' change listener was called with, registered as the service starts; null until it is called |

JSON is compared with its keys sorted and without whitespace. Answer JSON
without a trailing newline.
