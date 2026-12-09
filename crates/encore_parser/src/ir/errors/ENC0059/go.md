## Go

Write `Tags` as an inline `map[string]string` literal with lowercase string-literal keys and values:

```go
package payments

import "sdk.encore.dev/v2/storage/postgres"

// ❌ uppercase key/value and reserved prefix
var BadDB = postgres.NewDatabase("payments", postgres.DatabaseConfig{
	Migrations: "./migrations",
	Tags:       map[string]string{"Data": "PCI", "encore_tier": "core"},
})

// ✅ lowercase literal keys and values
var DB = postgres.NewDatabase("payments", postgres.DatabaseConfig{
	Migrations: "./migrations",
	Tags:       map[string]string{"data": "pci", "tier": "core"},
})
```
