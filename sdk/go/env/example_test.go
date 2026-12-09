package env_test

import (
	"fmt"

	"sdk.encore.dev/v2/env"
)

type Client interface{}

var client Client

func NewRedshiftClient() Client         { return nil }
func NewBigQueryClient() Client         { return nil }
func LocalFileWriter(dir string) Client { return nil }

// Change the implementation of some code based on which cloud provider is being used.
//
// This example has no "Output" comment on purpose, so `go test` compiles it but
// does not run it: the cloud is only known inside a running Encore application,
// and outside one the switch would fall through to the panic.
func ExampleAppMeta() {
	switch env.AppMeta().Environment.Cloud {
	case env.CloudAWS:
		client = NewRedshiftClient()
	case env.CloudGCP:
		client = NewBigQueryClient()
	case env.CloudLocal:
		client = LocalFileWriter("/tmp/app-writes.txt")
	default:
		panic("unsupported cloud provider")
	}
}

// Check if the application is running in production.
func ExampleAppMeta_environment() {
	if env.AppMeta().Environment.Type == env.EnvProduction {
		fmt.Println("running in production")
	} else {
		fmt.Println("running in development")
	}
	// Output: running in development
}
