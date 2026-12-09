## Python

Match the exact `"name"` declared in the target component's manifest (using hyphens, not underscores):

```python
from encore import env
from encore.clients import httpx as clients

# ❌ "user_billing" does not match a service named "user-billing"
bad = clients.service_client("user_billing")

# ✅ exact manifest names
billing = clients.service_client("user-billing")
web_url = env.frontend("web-app").url
```
