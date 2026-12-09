// The core's static archive for windows/amd64, from the module
// sdk.encore.dev/runtime/windows-amd64/v2, which a plain `go build` of the published SDK
// downloads like any other dependency (see sdkcore.go). Services and gateway
// programs alike link it: it is the gateway variant, a superset of the plain
// library, so that a platform has one module to download rather than two.

package sdkcore

/*
#cgo CFLAGS: -I${SRCDIR}/include
*/
import "C"

import _ "sdk.encore.dev/runtime/windows-amd64/v2"
