## Python

```python
# shared/stripe.py — outside any service directory
from encore.secrets import Secret

# ❌ service-scoped secret cannot be declared outside a service
stripe_key = Secret[str]("StripeKey")

# ✅ declare as a shared secret if multiple services share one value
stripe_key = Secret[str](
    "StripeKey",
    scope="shared",
    description="Stripe API key shared by billing and webhooks",
)
```

Use `scope="global"` if every service in the app should receive the secret. Another Python service can bind to a shared secret with `Secret[str].named("StripeKey")`.
