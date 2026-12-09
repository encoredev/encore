## TypeScript

Pass the resource name directly as a string literal, matching the constructor signature:

```ts
import { Bucket, type Uploader } from "@encore.dev/sdk/storage/objects";

// ❌ resource name comes from a variable
const name = "profiles";
const profiles = new Bucket(name);

// ❌ resource name is missing
const unnamed = new Bucket();

// ✅ string literal directly in the constructor
export const profiles = new Bucket("profiles");
```

### Selecting between buckets dynamically

Declare each bucket statically at module scope, then return a permissioned reference based on runtime input:

```ts
export const avatars = new Bucket("avatars");
export const documents = new Bucket("documents");

export function bucketFor(kind: "avatar" | "doc"): Uploader {
  return kind === "avatar" ? avatars.ref<Uploader>() : documents.ref<Uploader>();
}
```
