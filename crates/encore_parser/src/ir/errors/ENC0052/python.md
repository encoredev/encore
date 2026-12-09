## Python

```python
from encore import pubsub

# ❌ the orders service declares no Worker named "fulfilment"
fulfil = pubsub.Subscription(
    orders,
    "fulfil",
    handler=handle_order,
    worker="fulfilment",
)

# ✅
fulfil = pubsub.Subscription(
    orders,
    "fulfil",
    handler=handle_order,
    worker="fulfillment",
)
```
