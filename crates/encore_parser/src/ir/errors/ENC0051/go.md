## Go

```go
// ❌ filter must be a string literal
var EUFulfilment = pubsub.NewSubscription(Orders, "eu-fulfilment",
	pubsub.SubscriptionConfig[*Order]{
		Handler: fulfil,
		Filter:  fmt.Sprintf(`attrs.region == "%s"`, region),
	})

// ✅
var EUFulfilment = pubsub.NewSubscription(Orders, "eu-fulfilment",
	pubsub.SubscriptionConfig[*Order]{
		Handler: fulfil,
		Filter:  `attrs.region in ["eu-west-1", "eu-north-1"] && !attrs.kind.startsWith("test-")`,
	})
```
