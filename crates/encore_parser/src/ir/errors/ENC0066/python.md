## Python

Bind to existing service resources with `.named(...)` instead of constructing new ones:

```python
# systemtests/test_checkout.py
from encore import pubsub
from encore.storage import postgres

# ❌ declares new infrastructure inside the system test suite
bad_db = postgres.Database("billing")

# ✅ binds to resources declared by your app's services
billing_db = postgres.Database.named("billing")
orders = pubsub.Topic[OrderEvent].named("orders")
```
