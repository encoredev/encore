## Rust

Specify permissions directly at the call site using the SDK's `perms` module (or a tuple to combine multiple permissions):

```rust
use encore::objects::{self, Bucket};
use encore::pubsub::{self, Topic};

static UPLOADS: Bucket = Bucket::new("uploads");
static SIGNUPS: Topic<Signup> = Topic::new("signups");

// ✅ single permission
let uploader = UPLOADS.reference::<objects::perms::Uploader>();
let publisher = SIGNUPS.reference::<pubsub::perms::Publisher>();

// ✅ multiple permissions combined in a tuple
let store = UPLOADS.reference::<(objects::perms::Uploader, objects::perms::Lister)>();
```

Write the permission types directly at the `reference::<...>()` call site — type aliases and application-defined types are rejected because Encore inspects the type argument syntactically without full Rust type resolution.
