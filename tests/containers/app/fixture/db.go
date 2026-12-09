//go:build encore_parser_only

// The app's database, declared in a module no service's directory holds, so
// no service is found using it. Encore's parser reads this file; the build
// tag keeps it out of the services, which do not import the SDK.
package fixture

import "sdk.encore.dev/v2/storage/postgres"

var Users = postgres.NewDatabase("users", postgres.DatabaseConfig{})
