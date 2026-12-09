## Python

Assign every resource directly to a module-level variable (not inside a function, class body, or `if` block):

```python
from encore import metrics
from encore.storage import postgres

# ❌ declared inside a function
def get_db():
    return postgres.Database("billing", migrations="./migrations")

# ✅ module-level variable
db = postgres.Database("billing", migrations="./migrations")

# ✅ metric in shared code outside a service: opt into shared or global scope
requests_total = metrics.Counter("requests_total", scope="shared")
```
