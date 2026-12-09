## Python

Call `service`, `frontend` or `gateway` (from `encore.env`), or an adapter helper (`encore.clients.httpx.service_client`, `sync_service_client`, etc.) directly with a string literal. What it returns can be used freely:

```python
from encore import env
from encore.clients import httpx as clients

target = "orders"

# ❌ variable, f-string, unpacked args, or storing the function
bad1 = env.service(target)
bad2 = env.service(f"{target}")
bad_fn = env.service

# ✅ string literal passed directly (positional or keyword)
orders_url = env.service("orders").url
orders = clients.service_client("orders", timeout=10)
web = env.frontend(name="web")
```

Import aliases (such as `from encore.env import service as lookup`) are allowed.

### Workaround: dynamic dispatch across known services

```python
def url_of(name: str) -> str:
    match name:
        case "orders":
            return env.service("orders").url
        case "billing":
            return env.service("billing").url
        case _:
            raise ValueError(f"unknown service: {name}")
```
