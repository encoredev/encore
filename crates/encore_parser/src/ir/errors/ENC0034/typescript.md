## TypeScript

Do not alias a resource, pass it directly to a helper, or store a Redis command group in a variable. Pass a permissioned handle (`ref<...>`, `read()`, `write()`) instead:

```ts
import { Bucket, type Uploader } from "@encore.dev/sdk/storage/objects";
import { Database } from "@encore.dev/sdk/storage/postgres";

export const uploads = new Bucket("uploads");
export const db = new Database("orders", { migrations: "./migrations" });

// ❌ aliasing or passing the raw resource hides which operations are used
function bad(data: Buffer) {
  const b = uploads;
  return saveFile(uploads, data);
}

// ✅ pass a permissioned reference (`ref<Uploader>()`) or handle (`db.write()`)
async function saveFile(b: Uploader, data: Buffer) {
  await b.upload("report.pdf", data);
}

export async function handleUpload(data: Buffer) {
  await saveFile(uploads.ref<Uploader>(), data);
}
```
