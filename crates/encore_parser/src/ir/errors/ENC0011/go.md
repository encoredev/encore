## Go

The `Migrations` path is resolved relative to the `.go` file declaring the database:

```go
// orders/db.go
package orders

import "sdk.encore.dev/v2/storage/postgres"

// ❌ escapes the declaring file's directory
var Bad = postgres.NewDatabase("orders", postgres.DatabaseConfig{
	Migrations: "../migrations",
})

// ✅ subdirectory under orders/ (e.g. orders/migrations/1_init.up.sql)
var DB = postgres.NewDatabase("orders", postgres.DatabaseConfig{
	Migrations: "./migrations",
})
```
