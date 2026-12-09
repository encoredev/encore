## Go

Match the exact `"name"` declared in the target component's manifest:

```go
package orders

import (
	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/env"
)

// ❌ "user_billing" does not match a service named "user-billing"
var bad = clients.NewServiceClient("user_billing")

// ✅ exact manifest names
var billing = clients.NewServiceClient("user-billing")

func webURL() string {
	web := env.Frontend("web-app")
	return web.URL.String()
}
```
