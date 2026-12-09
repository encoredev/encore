## Python

```python
from encore import pubsub

# ❌ in a service with "api": false, nothing would consume it
fulfil = pubsub.Subscription(orders, "fulfil", handler=handle_order)

# ✅ consumed by the service's "fulfillment" Worker
fulfil = pubsub.Subscription(
    orders,
    "fulfil",
    handler=handle_order,
    worker="fulfillment",
)
```
