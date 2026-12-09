## Go

Bind to existing service resources with `Named(...)` instead of `New*`:

```go
// systemtests/checkout_test.go
package systemtests

import (
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/storage/postgres"
)

// ❌ declares new infrastructure inside the system test suite
var badDB = postgres.NewDatabase("billing", postgres.DatabaseConfig{})

// ✅ binds to resources declared by your app's services
var billingDB = postgres.Named("billing")
var orders = pubsub.Named[*OrderEvent]("orders")
```
