## Python

Pass one of the SDK's permission `Protocol` types to `ref()`:

```python
from typing import Protocol
from encore import pubsub
from encore.storage import objects

signups = pubsub.Topic[Signup]("signups")
uploads = objects.Bucket("uploads")

# ✅ single SDK permission type
publisher = signups.ref(pubsub.Publisher[Signup])
uploader = uploads.ref(objects.Uploader)

# ✅ combine multiple permissions in a Protocol subclass (body must be `...`, `pass`, or docstring)
class UploadLister(objects.Uploader, objects.Lister, Protocol): ...

store = uploads.ref(UploadLister)
```

Combined protocols may be defined in the same module or imported from another module in the app, and may only inherit from SDK permission types, other permission protocols, and `Protocol`. Classes with custom methods/attributes or non-permission base classes are rejected.

Ordered topics use `pubsub.OrderedPublisher[T]` (not `pubsub.Publisher[T]`), and a metric's `ref()` takes no arguments.
