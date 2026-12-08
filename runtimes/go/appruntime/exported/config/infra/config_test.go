package infra

import (
	"encoding/json"
	"os"
	"testing"

	qt "github.com/frankban/quicktest"
)

func TestInfraConfigMarshalUnmarshal(t *testing.T) {
	c := qt.New(t)
	// Read the test data file
	data, err := os.ReadFile("testdata/infra.config.json")
	c.Assert(err, qt.IsNil)

	// Unmarshal the JSON data into InfraConfig
	var config InfraConfig
	err = json.Unmarshal(data, &config)
	c.Assert(err, qt.IsNil)

	// Marshal the InfraConfig back to JSON
	marshaledData, err := json.Marshal(config)
	c.Assert(err, qt.IsNil)

	// Unmarshal the marshaled JSON data back to InfraConfig and compare the two objects
	var newConfig InfraConfig
	err = json.Unmarshal(marshaledData, &newConfig)
	c.Assert(err, qt.IsNil)

	c.Assert(newConfig, qt.DeepEquals, config)
}

// The socket settings are numbers of milliseconds or seconds, so a negative
// one is a mistake to report rather than something to pass on to the client.
func TestSQLServerSocketSettingsAreValidated(t *testing.T) {
	c := qt.New(t)

	cfg := &InfraConfig{
		SQLServers: []*SQLServer{{
			Host:                "my-db-host:5432",
			TCPUserTimeoutMS:    30_000,
			KeepalivesIdleS:     30,
			KeepalivesIntervalS: 10,
			KeepalivesRetries:   3,
			ConnectTimeoutMS:    10_000,
		}},
	}
	_, errs := Validate(cfg)
	c.Assert(errs, qt.HasLen, 0)

	cfg.SQLServers[0].TCPUserTimeoutMS = -1
	_, errs = Validate(cfg)
	c.Assert(errs, qt.HasLen, 1)
	c.Assert(errs[JSONPath(".sql_servers[0].tcp_user_timeout_ms")], qt.IsNotNil)
}
