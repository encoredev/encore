## Python

### Separate resources vs. binding across services

```python
# users/topics.py
from encore.pubsub import Topic

signups = Topic[SignupEvent]("signups")
```

```python
# mailer/main.py
from encore.pubsub import Topic

# ❌ "signups" is already declared by the users service
signups = Topic[SignupEvent]("signups")

# ✅ bind to the existing topic declared by the users service
signups = Topic[SignupEvent].named("signups")
```

Python services should not import modules from another service directly. Use `.named(...)` to reference a resource declared elsewhere — `objects.Bucket.named`, `postgres.Database.named`, `clickhouse.Database.named`, `redis.Database.named`, `pubsub.Topic[T].named`, `pubsub.OrderedTopic[T].named`, `reqctx.Field[T].named`, and `Secret[str].named` (for shared secrets):

```python
from encore.secrets import Secret

support_email = Secret[str].named("SupportEmail")
```
