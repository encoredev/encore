//go:build !encore_gateway

package gateway

import (
	"context"
	"strings"
	"testing"

	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
)

func TestServeSaysWhyItCannotServe(t *testing.T) {
	mw := &Middleware{Name: "auth", OnRequest: func(context.Context, *Request) error { return nil }}
	if err := Serve(mw); err == nil || !strings.Contains(err.Error(), "not one") {
		t.Errorf("outside Encore: %v", err)
	}

	encoreenv.Set("ENCORE_RUNTIME_CONFIG", "{}")
	defer encoreenv.Set("ENCORE_RUNTIME_CONFIG", "")
	err := Serve(mw)
	if err == nil || !strings.Contains(err.Error(), `"gateway" section`) || !strings.Contains(err.Error(), "-tags encore_gateway") {
		t.Errorf("without the gateway runtime: %v", err)
	}
}
