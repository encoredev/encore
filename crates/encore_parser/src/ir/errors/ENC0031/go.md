## Go

```go
// lib/stripe/stripe.go — outside any service directory
package stripe

import "sdk.encore.dev/v2/secrets"

// ❌ service-scoped secret cannot be declared outside a service
var StripeKey = secrets.New[string]("StripeKey")

// ✅ declare as a shared secret if multiple services share one value
var StripeKey = secrets.New[string]("StripeKey", secrets.Config{
	Scope: secrets.Shared,
})
```

Use `secrets.Global` if every service in the app should receive the secret.
