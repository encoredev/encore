## Go

Call `clients.NewServiceClient` (`sdk.encore.dev/v2/clients`), or `env.Service`, `env.Gateway`, or `env.Frontend` (`sdk.encore.dev/v2/env`), directly with a string literal inside a service. What they return can be used freely:

```go
package checkout

import (
	"sdk.encore.dev/v2/clients"
	"sdk.encore.dev/v2/env"
)

const svc = "orders"

// ❌ variable, constant, or function value
var badClient = clients.NewServiceClient(svc)
var badLookup = env.Service

// ✅ string literal passed directly
var orders = clients.NewServiceClient("orders")

// ✅ the returned value can be stored and passed around
var web = env.Frontend("web")

func urls() (string, []string) {
	ordersURL := env.Service("orders").URL
	return ordersURL.String(), web.Origins
}
```

### Workaround: dynamic dispatch across known services

```go
func clientFor(name string) *clients.ServiceClient {
	switch name {
	case "orders":
		return clients.NewServiceClient("orders")
	case "billing":
		return clients.NewServiceClient("billing")
	default:
		panic("unknown service: " + name)
	}
}
```
