## Go

Call methods directly on the package-level resource variable, or pass a permissioned reference (`BucketRef`, `TopicRef`, `db.Read()`, `db.Write()`):

```go
package uploads

import (
	"context"
	"sdk.encore.dev/v2/storage/objects"
)

var Uploads = objects.NewBucket("uploads", objects.BucketConfig{})

// ❌ aliasing or passing the raw bucket variable
func badSave(ctx context.Context, data []byte) error {
	b := Uploads
	_ = b
	return store(ctx, Uploads, data)
}

// ✅ create a permissioned reference at the call site
func save(ctx context.Context, data []byte) error {
	ref := objects.BucketRef[objects.Uploader](Uploads)
	return store(ctx, ref, data)
}

func store(ctx context.Context, b objects.Uploader, data []byte) error {
	w := b.Upload(ctx, "file")
	_, err := w.Write(data)
	if err != nil {
		w.Abort(err)
		return err
	}
	return w.Close()
}
```
