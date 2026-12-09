## Go

### Separate resources: use distinct names

```go
package orders

import "sdk.encore.dev/v2/pubsub"

var Orders = pubsub.NewTopic[*OrderEvent]("orders", pubsub.TopicConfig{})

// ❌ "orders" is already declared above
var MoreOrders = pubsub.NewTopic[*OrderEvent]("orders", pubsub.TopicConfig{})

// ✅ give the second topic its own name
var Shipments = pubsub.NewTopic[*ShipmentEvent]("shipments", pubsub.TopicConfig{})
```

### Same resource in another service: bind with `Named`

Use `postgres.Named`, `objects.Named`, `redis.Named`, `clickhouse.Named`, `pubsub.Named[T]`, `pubsub.NamedOrdered[T]`, or `reqctx.Named[T]`:

```go
package mailer

import (
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/reqctx"
)

// ✅ bind to resources declared by another service
var Orders = pubsub.Named[*OrderEvent]("orders")
var CurrentUser = reqctx.Named[User]("user")
```
