## Python

The `migrations` path is resolved relative to the `.py` file declaring the database:

```python
# orders/db.py
from encore.storage import postgres

# ❌ climbs out of orders/
bad = postgres.Database("orders", migrations="../migrations")

# ✅ subdirectory under orders/ (e.g. orders/migrations/1_init.up.sql)
db = postgres.Database("orders", migrations="./migrations")

# ✅ omit migrations when Django or another tool manages the schema
django_db = postgres.Database("orders")
```
