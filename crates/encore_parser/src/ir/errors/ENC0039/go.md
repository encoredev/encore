## Go

```go
// lib/flags/flags.go — outside any service directory
package flags

import "sdk.encore.dev/v2/config"

type Flags struct {
	EnableNewCheckout bool `json:"enable_new_checkout"`
}

// ❌ service-scoped config outside a service
var badFlags = config.New[Flags]("flags")

// ✅ shared config (values live in flags.config.toml beside encore.app.json)
var FlagsConfig = config.New[Flags]("flags", config.Options{Scope: config.Shared})
```

Use `config.Global` instead for a config that every service can read without recording per-service dependencies.
