package redis

import (
	"strconv"
	"time"
)

// ExistenceCheck specifies whether a key must exist or not exist for an operation to run.
type ExistenceCheck int

const (
	// NX applies the operation only if the key does not already exist.
	NX ExistenceCheck = iota + 1
	// XX applies the operation only if the key already exists.
	XX
)

// SetOptions configures [StringCommands.SetOptions].
type SetOptions struct {
	// Condition restricts the write to only run if the key exists (XX) or does not exist (NX).
	Condition ExistenceCheck
	// Get returns the key's previous value, or nil if the key did not exist.
	Get bool
	// Expiry sets when the key expires. When zero, any existing expiration is removed.
	Expiry SetExpiry
}

func (o SetOptions) args() []any {
	var out []any
	switch o.Condition {
	case NX:
		out = append(out, "NX")
	case XX:
		out = append(out, "XX")
	}
	if o.Get {
		out = append(out, "GET")
	}
	return append(out, o.Expiry.args...)
}

// SetExpiry specifies the expiration behavior for [StringCommands.SetOptions].
type SetExpiry struct{ args []any }

// SetExpiryEx sets the key to expire after the given number of seconds.
func SetExpiryEx(seconds int64) SetExpiry { return SetExpiry{[]any{"EX", seconds}} }

// SetExpiryPx sets the key to expire after the given number of milliseconds.
func SetExpiryPx(milliseconds int64) SetExpiry { return SetExpiry{[]any{"PX", milliseconds}} }

// SetExpiryExAt sets the key to expire at the given Unix timestamp in seconds.
func SetExpiryExAt(timestamp int64) SetExpiry { return SetExpiry{[]any{"EXAT", timestamp}} }

// SetExpiryPxAt sets the key to expire at the given Unix timestamp in milliseconds.
func SetExpiryPxAt(timestamp int64) SetExpiry { return SetExpiry{[]any{"PXAT", timestamp}} }

// SetExpiryKeepTtl retains the key's existing time to live.
func SetExpiryKeepTtl() SetExpiry { return SetExpiry{[]any{"KEEPTTL"}} }

// Expiry specifies how [StringCommands.GetEx] updates a key's expiration.
type Expiry struct{ args []any }

// ExpiryEx sets the key to expire after the given number of seconds.
func ExpiryEx(seconds int64) Expiry { return Expiry{[]any{"EX", seconds}} }

// ExpiryPx sets the key to expire after the given number of milliseconds.
func ExpiryPx(milliseconds int64) Expiry { return Expiry{[]any{"PX", milliseconds}} }

// ExpiryExAt sets the key to expire at the given Unix timestamp in seconds.
func ExpiryExAt(timestamp int64) Expiry { return Expiry{[]any{"EXAT", timestamp}} }

// ExpiryPxAt sets the key to expire at the given Unix timestamp in milliseconds.
func ExpiryPxAt(timestamp int64) Expiry { return Expiry{[]any{"PXAT", timestamp}} }

// ExpiryPersist removes the key's expiration.
func ExpiryPersist() Expiry { return Expiry{[]any{"PERSIST"}} }

// Direction specifies which end of a list to operate on.
type Direction int

const (
	// Left selects the head of the list.
	Left Direction = iota + 1
	// Right selects the tail of the list.
	Right
)

func (d Direction) arg() string {
	if d == Right {
		return "RIGHT"
	}
	return "LEFT"
}

// Unit specifies a unit of distance for geospatial commands.
type Unit int

const (
	Meters Unit = iota + 1
	Kilometers
	Miles
	Feet
)

func (u Unit) arg() string {
	switch u {
	case Kilometers:
		return "km"
	case Miles:
		return "mi"
	case Feet:
		return "ft"
	default:
		return "m"
	}
}

// RadiusOrder specifies the sort order for geospatial radius search results.
type RadiusOrder int

const (
	// Unsorted returns matches in no particular order.
	Unsorted RadiusOrder = iota
	// Asc sorts matches from nearest to farthest.
	Asc
	// Desc sorts matches from farthest to nearest.
	Desc
)

// RadiusOptions configures geospatial radius searches.
type RadiusOptions struct {
	// WithCoord includes each member's coordinates in the result.
	WithCoord bool
	// WithDist includes each member's distance from the center.
	WithDist bool
	// WithHash includes each member's geohash integer.
	WithHash bool
	// Limit caps the number of returned members when greater than 0.
	Limit int64
	// Order sets the sort order of returned members.
	Order RadiusOrder
}

func (o RadiusOptions) args() []any {
	var out []any
	if o.WithCoord {
		out = append(out, "WITHCOORD")
	}
	if o.WithDist {
		out = append(out, "WITHDIST")
	}
	if o.WithHash {
		out = append(out, "WITHHASH")
	}
	if o.Limit > 0 {
		out = append(out, "COUNT", o.Limit)
	}
	switch o.Order {
	case Asc:
		out = append(out, "ASC")
	case Desc:
		out = append(out, "DESC")
	}
	return out
}

// StreamMaxlen specifies the maximum length to trim a stream to.
type StreamMaxlen struct {
	approx bool
	n      int64
}

// MaxlenEquals trims a stream to at most n entries exactly.
func MaxlenEquals(n int64) StreamMaxlen { return StreamMaxlen{n: n} }

// MaxlenApprox trims a stream to approximately n entries (never fewer), which
// is more efficient than exact trimming.
func MaxlenApprox(n int64) StreamMaxlen { return StreamMaxlen{approx: true, n: n} }

func (m StreamMaxlen) args() []any {
	op := "="
	if m.approx {
		op = "~"
	}
	return []any{"MAXLEN", op, m.n}
}

// Field represents a name-value field pair in a stream entry.
type Field struct {
	Name  string
	Value any
}

func fieldArgs(fields []Field) []any {
	out := make([]any, 0, 2*len(fields))
	for _, f := range fields {
		out = append(out, f.Name, f.Value)
	}
	return out
}

// ScanOptions configures SCAN, HSCAN, SSCAN, and ZSCAN iterations.
type ScanOptions struct {
	// Pattern filters elements using a glob-style pattern such as "user:*".
	Pattern string
	// Count hints how many elements Redis should inspect per round trip when greater than 0.
	Count int64
}

// bitArg is a bit as Redis takes one.
func bitArg(b bool) int {
	if b {
		return 1
	}
	return 0
}

// countArg is LPOP's and RPOP's optional count: none for 0.
func countArg(count int64) []any {
	if count == 0 {
		return nil
	}
	return []any{strconv.FormatInt(count, 10)}
}

// seconds is a timeout as Redis's blocking pops take it: seconds, to the
// millisecond.
func seconds(d time.Duration) string {
	return strconv.FormatFloat(float64(d.Milliseconds())/1000, 'f', -1, 64)
}

// MinMax selects which end of a sorted set Bzmpop pops from.
type MinMax string

const (
	// Min pops the lowest-scored members.
	Min MinMax = "MIN"
	// Max pops the highest-scored members.
	Max MinMax = "MAX"
)
