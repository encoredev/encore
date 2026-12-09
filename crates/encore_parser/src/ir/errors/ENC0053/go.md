## Go

```go
// ❌ in a service with "api": false, nothing would consume it
var Fulfil = pubsub.NewSubscription(Orders, "fulfil",
	pubsub.SubscriptionConfig[*Order]{
		Handler: fulfil,
	})

// ✅ consumed by the service's "fulfillment" Worker
var Fulfil = pubsub.NewSubscription(Orders, "fulfil",
	pubsub.SubscriptionConfig[*Order]{
		Handler: fulfil,
		Worker:  "fulfillment",
	})
```
