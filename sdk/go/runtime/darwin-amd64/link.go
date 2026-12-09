//go:build darwin && amd64

package runtime

/*
#cgo LDFLAGS: ${SRCDIR}/libencore_sdk_core_gateway.a -framework CoreFoundation -framework SystemConfiguration -framework Security -framework IOKit -lobjc -liconv -lm
*/
import "C"
