## Python

Bind to a topic declared in another service with `Topic[T].named(...)`, then pass that binding to `Subscription`:

```python
from encore import pubsub

# ✅ bind to a topic declared by another service (or import from the same service)
orders = pubsub.Topic[OrderEvent].named("orders")

async def handle_order(msg: pubsub.Message[OrderEvent]) -> None:
    ...

process_orders = pubsub.Subscription[OrderEvent](
    orders,
    "process-orders",
    handler=handle_order,
)
```
