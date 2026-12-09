package sdkcore

import (
	"os"
	"testing"

	"sdk.encore.dev/v2/appruntime/shared/encoreenv"
	"sdk.encore.dev/v2/internal/testruntime"
)

// obj is a message of the runtime config, written as JSON.
type obj = testruntime.Object

// TestMain installs a minimal runtime config before any test can trigger the
// lazy Get(), which boots the Rust core from the environment.
func TestMain(m *testing.M) {
	encoded := testruntime.Set(obj{
		"environment": obj{
			"app_id": "test-app", "app_slug": "test-app", "env_id": "test-env", "env_name": "test",
			"env_type": "development", "cloud": "local",
		},
		"deployment": obj{
			"deploy_id":       "test-deploy",
			"hosted_services": []obj{{"name": "svc"}},
			"service_discovery": obj{"services": obj{
				"users": obj{"base_url": "http://users.internal:8080"},
			}},
		},
		"infra": obj{
			"resources": obj{"sql_clusters": []obj{{
				"rid":     "cluster",
				"servers": []obj{{"rid": "server", "host": "db.internal:5432", "kind": "primary"}},
				"databases": []obj{{
					"rid": "db", "encore_name": "orders", "cloud_name": "orders",
					"conn_pools": []obj{
						{"is_readonly": true, "role_rid": "role", "min_connections": 1, "max_connections": 3},
						{"role_rid": "role", "min_connections": 2, "max_connections": 7},
					},
				}},
			}}},
			"credentials": obj{"sql_roles": []obj{{
				"rid":      "role",
				"username": "app",
				"password": obj{"source": obj{"embedded": []byte("hunter2")}},
			}}},
		},
	})
	// What reads the environment at init, as appconf does, reads it too.
	encoreenv.Set("ENCORE_RUNTIME_CONFIG", encoded)
	os.Exit(m.Run())
}
