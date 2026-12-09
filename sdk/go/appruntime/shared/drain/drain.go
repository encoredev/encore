// Package drain holds the app's shutdown drains, registered with
// [sdk.encore.dev/v2/shutdown.OnShutdown] and run when the shutdown begins.
package drain

import (
	"context"
	"slices"
	"sync"
)

// Func drains the app's own work, such as its server, by the time ctx is
// canceled.
type Func = func(ctx context.Context) error

var (
	mu     sync.Mutex
	drains []Func
)

// Register adds fn to the drains.
func Register(fn Func) {
	mu.Lock()
	defer mu.Unlock()
	drains = append(drains, fn)
}

// All returns the drains registered so far.
func All() []Func {
	mu.Lock()
	defer mu.Unlock()
	return slices.Clone(drains)
}
