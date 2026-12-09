//go:build linux && arm64

package runtime

/*
#cgo LDFLAGS: ${SRCDIR}/libencore_sdk_core_gateway.a -lpthread -ldl -lm
*/
import "C"
