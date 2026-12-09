## Go

Pass the resource name as a string literal and pass the config struct directly as an inline composite literal:

```go
package profiles

import "sdk.encore.dev/v2/storage/objects"

const bucketName = "profiles"
var sharedCfg = objects.BucketConfig{Public: true}

// ❌ variable or constant identifier instead of a string literal
var Bad1 = objects.NewBucket(bucketName, objects.BucketConfig{})

// ❌ config passed via a variable instead of an inline struct literal
var Bad2 = objects.NewBucket("profiles", sharedCfg)

// ✅ string literal and inline config struct literal
var Profiles = objects.NewBucket("profiles", objects.BucketConfig{Public: true})
```
