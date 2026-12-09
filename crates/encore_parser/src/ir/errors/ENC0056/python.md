## Python

```python
from encore.storage import objects

# ❌ infrequent < 30 days and deletion earlier than cold transition
bad_logs = objects.Bucket(
    "logs",
    lifecycle=[
        objects.LifecycleRule(
            move_to_infrequent_after_days=7,
            move_to_cold_after_days=90,
            delete_after_days=60,
        )
    ],
)

# ✅ valid transition spacing and deletion order
logs = objects.Bucket(
    "logs",
    lifecycle=[
        objects.LifecycleRule(
            move_to_infrequent_after_days=30,
            move_to_cold_after_days=90,
            delete_after_days=365,
        )
    ],
)
```
