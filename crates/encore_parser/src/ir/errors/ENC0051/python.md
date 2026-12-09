## Python

```python
from encore import pubsub

# ❌ `endsWith` is not supported: filters can only match a value's start
eu_fulfilment = pubsub.Subscription(
    orders,
    "eu-fulfilment",
    handler=fulfil,
    filter='attrs.region.endsWith("-1")',
)

# ✅
eu_fulfilment = pubsub.Subscription(
    orders,
    "eu-fulfilment",
    handler=fulfil,
    filter='attrs.region in ["eu-west-1", "eu-north-1"]',
)
```
