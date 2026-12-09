## Go

A Go service with `"type": "encore-api"` declares **exactly one** package-level `api.Service[S]` (or `api.Stateless`) variable anywhere in the service's directory subtree, binding handlers via typed adapters from `framework.encore.dev/v2/api`:

```go
package users

import (
	"context"

	"framework.encore.dev/v2/api"
)

type GetParams struct {
	ID     int64  `path:"id"`
	Locale string `header:"Accept-Language"`
}

var API = api.Service[*Service]{
	Routes: api.Routes[*Service]{
		"GET /users/{id}": {
			Expose: []string{"api"},
			Tags:   api.Tags{"access": "public"},
			Handle: api.Handler((*Service).Get),
		},
	},
}

// Get returns a user.
func (s *Service) Get(ctx context.Context, p *GetParams) (*User, error) {
	// ...
}
```

Supported handler adapters:

- **Typed:** `api.Handler` (`(S, ctx, *Req) (*Resp, error)`), `api.NoReq` (`(S, ctx) (*Resp, error)`), `api.NoResp` (`(S, ctx, *Req) error`), `api.Void` (`(S, ctx) error`).
- **Raw:** `api.Raw` (`(S, http.ResponseWriter, *http.Request)`).
- **Streams:** `api.HandleStreamIn*`, `api.HandleStreamOut*`, `api.HandleStreamInOut*`.
- **Stateless (`api.Stateless`):** `api.Func`, `api.FuncNoReq`, `api.FuncNoResp`, `api.FuncVoid`, `api.FuncRaw`, and `api.FuncStream*`.

Key rules:

- **Request and response types** must be structs. Each `{param}` in the route path must match a request field tagged with `path:"param"`.
- **Path, header, query, and cookie fields** must be strings, booleans, or numbers (header and query fields may also be slices of those types), and each field may carry at most one wire-location tag.
- **JSON bodies** are encoded with `encoding/json/v2`, so anything it rejects is also rejected here: `time.Duration` (use an integer count of nanoseconds or a custom type implementing `MarshalJSON`/`UnmarshalJSON`), the unsupported `format` tag option, malformed `json` tags (such as `omitEmpty` or a trailing comma), duplicate JSON field names, `json` tags on unexported fields, structs with no exported fields, maps with non-stringable keys, channels, functions, and complex numbers.
- **Response fields** may also be tagged `cookie:"name"` (using an `http.Cookie` or a plain value) or `encore:"httpstatus"` (an integer HTTP status code).
- **Headers, body limits, tags, and wildcards**: headers prefixed with `X-Encore-` are reserved by Encore. `BodyLimit` accepts a byte count (with constants `api.KB`, `api.KiB`, `api.MB`, `api.MiB`, `api.GB`, `api.GiB`) or `api.NoBodyLimit` (`-1`). `Tags` are key-value string maps (`api.Tags{...}`). Path wildcards (`*name` or `{*name}`) must be the final segment and bind to a `string` field.
