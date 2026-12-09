// Package appconf answers whether the process runs under Encore. The
// runtime configuration itself is the SDK core's: ask it.
package appconf

import (
	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
)

// UnderEncore reports whether this process was launched by Encore, i.e. whether
// the SDK core could obtain a runtime configuration at all. Under `encore test`
// and `encore exec` the configuration reaches the core over the daemon's
// orchestration stream rather than the environment, so the variables that
// mark those modes count too.
//
// ENCORE_TEST=0 turns test mode off, so alone it is not Encore's.
//
// The list mirrors the sources the core's runtime builder reads (see
// `RuntimeBuilder::with_{test,exec}_mode_from_env` and
// `with_runtime_config_from_env` in crates/encore_sdk_core); it is the authority.
func UnderEncore() bool {
	for _, name := range []string{
		"ENCORE_EXEC",
		"ENCORE_INFRA_CONFIG_PATH",
		"ENCORE_RUNTIME_CONFIG",
		"ENCORE_RUNTIME_CONFIG_PATH",
	} {
		if encoreenv.Get(name) != "" {
			return true
		}
	}
	test := encoreenv.Get("ENCORE_TEST")
	return test != "" && test != "0"
}
