package api

import (
	"io"
	"log/slog"
	"os"
	"testing"
)

func TestMain(m *testing.M) {
	os.Setenv("ENCORE_RUNTIME_CONFIG", `{
		"environment":{"app_id":"app","env_name":"test","env_type":"development","cloud":"local"},
		"deployment":{"hosted_services":[{"name":"app","routes":[
			{"path":"/users/{id}","methods":["GET"],"endpoint":{"name":"get"}},
			{"path":"/private/{id}","methods":["GET"],"endpoint":{"name":"private","recording":{"redaction":{
				"path_params":["id"],"query":["token","fields"],"request_headers":["user-agent"]
			}}}}
		]}]}
	}`)
	// The errors and panics the tests provoke are logged.
	slog.SetDefault(slog.New(slog.NewTextHandler(io.Discard, nil)))
	os.Exit(m.Run())
}
