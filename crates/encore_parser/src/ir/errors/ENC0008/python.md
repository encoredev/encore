## Python

```python
from encore import pubsub
from encore.storage import objects

# ❌ max_retries was replaced by max_attempts (1–100); unknown storage_class
bad_sub = pubsub.Subscription[Order](orders, "process", handler=handle, max_retries=4)
bad_bucket = objects.Bucket("archive", storage_class="glacier")

# ✅ valid field values
process = pubsub.Subscription[Order](
    orders, "process", handler=handle, max_attempts=5
)
archive = objects.Bucket("archive", storage_class="cold")
```
