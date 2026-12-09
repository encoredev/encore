## Go

Accept a permissioned reference in the shared package and create it inside each calling service:

```go
// lib/storage/storage.go — outside any service
package storage

import (
	"context"
	"sdk.encore.dev/v2/storage/objects"
)

// ❌ calling uploads.Bucket.Upload(...) directly outside a service
// ✅ accept a permissioned interface parameter
func Save(ctx context.Context, b objects.Uploader, data []byte) error {
	w := b.Upload(ctx, "file")
	if _, err := w.Write(data); err != nil {
		w.Abort(err)
		return err
	}
	return w.Close()
}
```

```go
// users/users.go — inside the "users" service
storage.Save(ctx, objects.BucketRef[objects.Uploader](uploads.Bucket), data)
```
