## Go

Ensure a primary declaration with the same name, resource kind, and (for Request Context fields) JSON shape exists in the app:

```go
package billing

import (
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/storage/postgres"
)

// ❌ no Postgres database named "user" (the primary declaration is "users")
var badDB = postgres.Named("user")

// ✅ matches the primary declaration
var usersDB = postgres.Named("users")

// ✅ JSON field tags must match the primary reqctx.NewField[User]("user", ...) shape
type User struct {
	ID string `json:"id"`
}
var CurrentUser = reqctx.Named[User]("user")
```
