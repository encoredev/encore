## Go

Pass a declared `*pubsub.Topic` or a `pubsub.Named` binding:

```go
package billing

import (
	"context"
	"sdk.encore.dev/v2/pubsub"
)

// ✅ bind to a topic declared in another service (or import its package)
var Orders = pubsub.Named[*OrderEvent]("orders")

var ProcessOrders = pubsub.NewSubscription(Orders, "process-orders", pubsub.SubscriptionConfig[*OrderEvent]{
	Handler: handleOrder,
})

func handleOrder(ctx context.Context, msg pubsub.Message[*OrderEvent]) error {
	return nil
}
```
