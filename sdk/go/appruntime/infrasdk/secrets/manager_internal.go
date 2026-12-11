package secrets

import (
	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/internal/testscope"
)

// Manager resolves application secrets. Resolution is delegated entirely to the
// Rust SDK core, which handles the full chain (embedded value, environment
// variable, base64/gzip decoding, and JSON sub-key extraction).
type Manager struct{}

func NewManager() *Manager {
	return &Manager{}
}

// Get resolves the secret key given to the service this process hosts,
// whatever its scope: a name has one scope across the app. In a test, a
// value the test gave it wins (see encoretest.SetSecret). ok is false, with no
// error, when the service is given no value of it and the app runs locally.
func (mgr *Manager) Get(key string) (val string, ok bool, err error) {
	if val, ok := testscope.Secret(key); ok {
		return val, true, nil
	}
	raw, ok, err := sdkcore.SecretGet(key)
	if err != nil || !ok {
		return "", false, err
	}
	return string(raw), true, nil
}

// GetOptional resolves the optional secret key given to the service this
// process hosts. ok is false, with no error, whenever the secret has no value.
func (mgr *Manager) GetOptional(key string) (val string, ok bool, err error) {
	if val, ok := testscope.Secret(key); ok {
		return val, true, nil
	}
	raw, ok, err := sdkcore.SecretGetOptional(key)
	if err != nil || !ok {
		return "", false, err
	}
	return string(raw), true, nil
}

// Load resolves a secret by name. An unconfigured or unresolvable secret yields
// the empty string.
//
// This is the API framework's path, where the service is supplied by generated
// code; the runtime already gives the process only its service's secrets, so
// `inService` is not part of the lookup.
func (mgr *Manager) Load(key string, inService string) string {
	val, _, _ := mgr.Get(key)
	return val
}
