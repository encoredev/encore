## Python

Ensure a primary declaration exists with the matching name, kind, and scope (for `Secret[str].named`, the primary secret must be declared with `scope="shared"`):

```python
from encore.secrets import Secret
from encore.storage import postgres

# ❌ no Postgres database named "user" (primary declaration is "users")
bad_db = postgres.Database.named("user")

# ✅ matches the primary Postgres declaration
users_db = postgres.Database.named("users")

# ✅ matches a Secret[str]("SupportEmail", scope="shared") declaration
support_email = Secret[str].named("SupportEmail")
```
