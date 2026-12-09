## Go

Name the target gateway explicitly in the `//encore:api` directive (or omit `expose` from the directive and declare the rule under `"api"."expose"` in `encore.service.json`):

```go
package users

import "context"

// ❌ bare `expose` does not name a gateway
//encore:api expose method=GET path=/users/{id}
func (s *Service) GetBad(ctx context.Context, p *GetParams) (*User, error) {
	// ...
}

// ✅ name the gateway explicitly
//encore:api expose=api method=GET path=/users/{id}
func (s *Service) Get(ctx context.Context, p *GetParams) (*User, error) {
	// ...
}
```
