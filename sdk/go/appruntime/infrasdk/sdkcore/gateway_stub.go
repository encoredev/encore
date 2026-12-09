//go:build !encore_gateway

package sdkcore

import (
	"errors"
	"time"
)

// GatewayRuntime reports whether the program links the gateway variant of
// the core, as a program built with the `encore_gateway` tag does.
const GatewayRuntime = false

// errNoGatewayRuntime is what the gateway functions return in a program
// that does not link the gateway variant of the core.
var errNoGatewayRuntime = errors.New("encore: this program is not built with the gateway runtime (the encore_gateway build tag)")

// GatewayRegister fails: the program does not link the gateway variant.
func GatewayRegister(string) (uint32, error) { return 0, errNoGatewayRuntime }

// GatewayServe fails: the program does not link the gateway variant.
func GatewayServe() error { return errNoGatewayRuntime }

// GatewayNext fails: the program does not link the gateway variant.
func GatewayNext(uint32, time.Duration) ([]byte, bool, error) {
	return nil, false, errNoGatewayRuntime
}

// GatewayReply fails: the program does not link the gateway variant.
func GatewayReply(uint64, []byte) (bool, error) { return false, errNoGatewayRuntime }
