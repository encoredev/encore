## Python

Write `tags` as an inline `dict` literal with lowercase string-literal keys and values:

```python
from encore.storage import postgres

# ❌ uppercase letters and reserved prefix
bad_db = postgres.Database(
    "payments",
    migrations="./migrations",
    tags={"Data": "PCI", "encore_tier": "core"},
)

# ✅ lowercase literal keys and values
db = postgres.Database(
    "payments",
    migrations="./migrations",
    tags={"data": "pci", "tier": "core"},
)
```
