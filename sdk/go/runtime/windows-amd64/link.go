//go:build windows && amd64

package runtime

/*
#cgo LDFLAGS: ${SRCDIR}/libencore_sdk_core_gateway.a -lkernel32 -lntdll -luserenv -lws2_32 -ladvapi32 -lbcrypt -lcrypt32 -lncrypt -lsecur32 -luser32 -lgdi32 -liphlpapi -lnetapi32 -lpdh -lpowrprof -lpsapi -lshell32 -lole32 -loleaut32
*/
import "C"
