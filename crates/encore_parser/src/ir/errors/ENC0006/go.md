## Go

```go
package billing

import (
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/secrets"
	"sdk.encore.dev/v2/storage/postgres"
)

// ❌ uppercase in DB name; underscore in Request Context field; hyphen in secret
var BadDB = postgres.NewDatabase("OrdersDB", postgres.DatabaseConfig{})
var BadField = reqctx.NewField[string]("tenant_id", reqctx.FieldConfig{})
var BadSecret = secrets.New[string]("stripe-key")

// ✅ valid names for each resource kind
var OrdersDB = postgres.NewDatabase("orders-db", postgres.DatabaseConfig{})
var TenantID = reqctx.NewField[string]("tenant-id", reqctx.FieldConfig{})
var StripeKey = secrets.New[string]("StripeKey")
```
