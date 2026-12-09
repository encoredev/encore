// Package testhook holds the tracer provider tracing.TracerProvider returns
// in place of the runtime's while one is set: tracingtest records Encore's
// own spans with it.
package testhook

import (
	"sync/atomic"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
)

// Provider is a *tracing.Provider, nil when unset.
var Provider atomic.Value

// NewProvider returns a *tracing.Provider over backend. Set by package
// tracing.
var NewProvider func(backend sdkcore.Telemetry) any
