## Go

Write struct and slice literals inline with constant literal values rather than building configuration in variables or functions:

```go
package uploads

import "sdk.encore.dev/v2/storage/objects"

func defaultRules() []objects.LifecycleRule {
	return []objects.LifecycleRule{{DeleteAfterDays: 30}}
}

// ❌ helper call cannot be evaluated statically
var BadBucket = objects.NewBucket("exports", objects.BucketConfig{
	Lifecycle: defaultRules(),
})

// ✅ inline composite literal with constant values
var Exports = objects.NewBucket("exports", objects.BucketConfig{
	Lifecycle: []objects.LifecycleRule{
		{Prefix: "tmp/", DeleteAfterDays: 30},
	},
})
```
