## Go

Config values are decoded with `encoding/json/v2`. Supported types are booleans, integers, floats, strings, pointers (for optional fields, never as the root config type), slices, maps with string keys, `any`, `json.RawMessage` (`jsontext.Value`), `config.Duration`, and structs composed of these types (including embedded structs and `json` tags for renaming, skipping with `-`, or marking optional with `omitempty`). Field names match exact case.

Common unsupported types and replacements:

- `time.Duration`: use `config.Duration` (written as `"30s"`, `"1h30m"` in TOML/JSON).
- `[]byte`: use `string` (decode base64 in code).
- Fixed-length arrays (`[4]int`): use slices (`[]int`).
- Custom `UnmarshalJSON` / `UnmarshalJSONFrom` / `UnmarshalText` types (such as `time.Time`), maps with non-string keys, channels, functions, non-empty interfaces, external dependency types, and patterns rejected by `encoding/json/v2` (malformed `json` tags, `format:` option, duplicate JSON field names, `json` tags on unexported fields, structs with no exported fields).

Fields are required unless they are pointers, carry `omitempty`, or are tagged `config:"optional"`. Add constraints with the `config` tag (`pattern=` must appear last because it consumes the remainder of the tag):

```go
package checkout

import (
	"sdk.encore.dev/v2/config"
	"sdk.encore.dev/v2/secrets"
)

type Checkout struct {
	MaxItems       int                     `json:"max_items" config:"min=1,max=500"`
	PaymentTimeout config.Duration         `json:"payment_timeout"`
	Code           string                  `json:"code" config:"min_len=3,pattern=^[A-Z]+$"`
	APIKey         *secrets.Secret[string] `json:"api_key" config:"secret=StripeKey"`
}

var Settings = config.New[Checkout]("checkout")
```
