## Go

```go
package jobs

import "sdk.encore.dev/v2/cron"

// ❌ 45 * cron.Minute does not evenly divide 24 hours
var Bad = cron.NewJob("sync", cron.JobConfig{
	Path:  "/internal/sync",
	Every: 45 * cron.Minute,
})

// ✅ fixed interval dividing 24 hours evenly
var WelcomeEmail = cron.NewJob("welcome-email", cron.JobConfig{
	Path:  "/internal/welcome-email",
	Every: 10 * cron.Minute,
})

// ✅ or a 5-field cron expression (daily at 04:00 UTC)
var Nightly = cron.NewJob("nightly", cron.JobConfig{
	Path:     "/internal/nightly",
	Schedule: "0 4 * * *",
})
```
