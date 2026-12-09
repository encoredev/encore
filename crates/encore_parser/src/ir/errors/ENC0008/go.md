## Go

```go
package events

import (
	"sdk.encore.dev/v2/metrics"
	"sdk.encore.dev/v2/pubsub"
)

// ❌ MaxAttempts must be 1–100; histogram buckets must be strictly increasing
var BadSub = pubsub.NewSubscription(Orders, "process", pubsub.SubscriptionConfig[*Order]{
	Handler:     handleOrder,
	MaxAttempts: 200,
})
var BadHist = metrics.NewHistogram[float64]("latency_seconds", metrics.HistogramConfig{
	Buckets: []float64{1.0, 0.5},
})

// ✅ valid field values
var Process = pubsub.NewSubscription(Orders, "process", pubsub.SubscriptionConfig[*Order]{
	Handler:     handleOrder,
	MaxAttempts: 10,
})
var Latency = metrics.NewHistogram[float64]("latency_seconds", metrics.HistogramConfig{
	Buckets: []float64{0.05, 0.1, 0.5, 1.0, 5.0},
})
```
