## Go

Pass an SDK permission interface (or an interface that only embeds SDK permission interfaces) as the type argument to `objects.BucketRef` or `pubsub.TopicRef`:

```go
package uploads

import (
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/storage/objects"
)

// ✅ single SDK permission
var uploader = objects.BucketRef[objects.Uploader](Uploads)
var publisher = pubsub.TopicRef[pubsub.Publisher[*Event]](Events)

// ✅ combining multiple SDK permissions in an interface (named or inline)
type UploadLister interface {
	objects.Uploader
	objects.Lister
}

var store = objects.BucketRef[UploadLister](Uploads)
```

An interface that declares methods of its own, or any type that is not composed exclusively of SDK permission interfaces, is rejected.
