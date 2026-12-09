## Go

```go
// ❌ the orders service declares no Worker named "fulfilment"
var Fulfil = pubsub.NewSubscription(Orders, "fulfil",
	pubsub.SubscriptionConfig[*Order]{
		Handler: fulfil,
		Worker:  "fulfilment",
	})

// ✅
var Fulfil = pubsub.NewSubscription(Orders, "fulfil",
	pubsub.SubscriptionConfig[*Order]{
		Handler: fulfil,
		Worker:  "fulfillment",
	})
```
