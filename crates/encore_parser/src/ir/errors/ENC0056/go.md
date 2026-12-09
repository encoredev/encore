## Go

```go
package storage

import "sdk.encore.dev/v2/storage/objects"

// ❌ infrequent < 30 days and deletion earlier than cold transition
var BadLogs = objects.NewBucket("logs", objects.BucketConfig{
	Lifecycle: []objects.LifecycleRule{
		{MoveToInfrequentAfterDays: 7, MoveToColdAfterDays: 90, DeleteAfterDays: 60},
	},
})

// ✅ valid transition spacing and deletion order
var Logs = objects.NewBucket("logs", objects.BucketConfig{
	Lifecycle: []objects.LifecycleRule{
		{MoveToInfrequentAfterDays: 30, MoveToColdAfterDays: 90, DeleteAfterDays: 365},
	},
})
```
