## Go

Declare resources as package-level `var` bindings, never inside `func main()`, `init()`, or handlers:

```go
package billing

import (
	"sdk.encore.dev/v2/metrics"
	"sdk.encore.dev/v2/storage/postgres"
)

// ❌ declared inside a function
func openDB() {
	db := postgres.NewDatabase("billing", postgres.DatabaseConfig{Migrations: "./migrations"})
	_ = db
}

// ✅ package-level var
var db = postgres.NewDatabase("billing", postgres.DatabaseConfig{
	Migrations: "./migrations",
})

// ✅ metric in a shared package outside any service: set Shared or Global scope
var Requests = metrics.NewCounter[uint64]("requests_total", metrics.MetricConfig{
	Scope: metrics.Shared,
})
```
