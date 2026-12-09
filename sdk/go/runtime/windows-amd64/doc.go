// Package runtime links the Encore SDK core for windows/amd64 using the
// static archive libencore_sdk_core_gateway.a alongside this file. That
// gateway variant includes all standard SDK core functions as well, so both
// services and gateways link against it. sdk.encore.dev/v2 imports this
// package automatically when building for windows/amd64; see ../README.md.
package runtime
