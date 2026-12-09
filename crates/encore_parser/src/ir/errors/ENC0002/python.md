## Python

Pass configuration options as direct keyword arguments with literal values — avoid variables, helper calls, and `**kwargs` unpacking:

```python
from encore.storage import objects

retention_days = 365
rule_opts = {"prefix": "tmp/", "delete_after_days": 30}

# ❌ variable and `**` unpacking cannot be evaluated statically
bad = objects.Bucket(
    "exports",
    retention=objects.Retention(days=retention_days),
    lifecycle=[objects.LifecycleRule(**rule_opts)],
)

# ✅ inline literal arguments directly on the constructors
exports = objects.Bucket(
    "exports",
    retention=objects.Retention(days=365),
    lifecycle=[objects.LifecycleRule(prefix="tmp/", delete_after_days=30)],
)
```
