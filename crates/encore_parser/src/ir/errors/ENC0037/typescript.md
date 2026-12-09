## TypeScript

Pass an SDK permission type (or an intersection / type alias / interface combining only SDK permission types) as the type argument to `ref<...>()`:

```ts
import {
  Bucket,
  type Uploader,
  type Lister,
} from "@encore.dev/sdk/storage/objects";
import { Topic, type Publisher } from "@encore.dev/sdk/pubsub";

const uploads = new Bucket("uploads");
const signups = new Topic<SignupEvent>("signups");

// ❌ missing permission type argument
const bad1 = uploads.ref();

// ❌ non-SDK interface with custom methods
interface CustomStore { save(key: string): Promise<void> }
const bad2 = uploads.ref<CustomStore>();

// ✅ single permission or intersection of SDK permission types
const uploader = uploads.ref<Uploader>();
const uploadAndList = uploads.ref<Uploader & Lister>();
const publisher = signups.ref<Publisher<SignupEvent>>();

// ✅ named type alias or interface combining only SDK permissions
type UploadLister = Uploader & Lister;
const store = uploads.ref<UploadLister>();
```
