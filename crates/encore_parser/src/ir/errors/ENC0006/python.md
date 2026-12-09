## Python

```python
from encore import reqctx
from encore.secrets import Secret
from encore.storage import postgres

# ❌ reserved prefix on DB; underscore in Request Context field; hyphen in secret
bad_db = postgres.Database("encore_orders")
bad_field = reqctx.Field[str]("tenant_id")
bad_secret = Secret[str]("stripe-key")

# ✅ valid names for each resource kind
orders_db = postgres.Database("orders")
tenant_id = reqctx.Field[str]("tenant-id")
stripe_key = Secret[str]("StripeKey")
```
