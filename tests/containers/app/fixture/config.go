package fixture

import (
	"bytes"
	"compress/gzip"
	"encoding/base64"
	"encoding/binary"
	"io"
	"strings"
)

// config is what the fixture reads from its runtime config.
type config struct {
	// Each service's base URL, by name.
	services map[string]string
	// Each database, by its Encore name.
	databases map[string]database
	// The auth method its calls name.
	auth string
}

// database is where one of the service's databases is reached, and as whom.
type database struct {
	addr string
	name string
	user string
}

// Field numbers in encore/runtime/v1/runtime.proto and infra.proto.
const (
	runtimeInfra      = 2
	runtimeDeployment = 3

	infraResources   = 1
	infraCredentials = 2
	credSQLRoles     = 2
	roleRID          = 1
	roleUsername     = 2
	resSQLClusters   = 2
	clusterServers   = 2
	clusterDatabases = 3
	serverHost       = 2
	dbEncoreName     = 2
	dbCloudName      = 3
	dbConnPools      = 4
	poolRoleRID      = 2

	deployAuthMethods = 6
	deployDiscovery   = 8
	discoveryServices = 1
	mapKey            = 1
	mapValue          = 2
	locationBaseURL   = 1
	authNoop          = 10
	authEncoreAuth    = 11
)

// readConfig reads an ENCORE_RUNTIME_CONFIG value: a RuntimeConfig in
// base64, gzipped first when it starts with "gzip:".
func readConfig(value string) (config, error) {
	msg, err := decodeEnv(value)
	if err != nil {
		return config{}, err
	}
	cfg := config{services: map[string]string{}, databases: map[string]database{}}
	for _, entry := range path(msg, runtimeDeployment, deployDiscovery, discoveryServices) {
		cfg.services[str(entry, mapKey)] = str(first(path(entry, mapValue)), locationBaseURL)
	}
	users := map[string]string{}
	for _, role := range path(msg, runtimeInfra, infraCredentials, credSQLRoles) {
		users[str(role, roleRID)] = str(role, roleUsername)
	}
	for _, cluster := range path(msg, runtimeInfra, infraResources, resSQLClusters) {
		addr := str(first(path(cluster, clusterServers)), serverHost)
		for _, db := range path(cluster, clusterDatabases) {
			cfg.databases[str(db, dbEncoreName)] = database{
				addr: addr,
				name: str(db, dbCloudName),
				user: users[str(first(path(db, dbConnPools)), poolRoleRID)],
			}
		}
	}
	if auth := first(path(msg, runtimeDeployment, deployAuthMethods)); auth != nil {
		switch {
		case path(auth, authNoop) != nil:
			cfg.auth = "noop"
		case path(auth, authEncoreAuth) != nil:
			cfg.auth = "encore-auth"
		}
	}
	return cfg, nil
}

func decodeEnv(value string) ([]byte, error) {
	encoded, gzipped := strings.CutPrefix(value, "gzip:")
	raw, err := base64.StdEncoding.DecodeString(encoded)
	if err != nil || !gzipped {
		return raw, err
	}
	r, err := gzip.NewReader(bytes.NewReader(raw))
	if err != nil {
		return nil, err
	}
	return io.ReadAll(r)
}

// path follows the field numbers nums down from the protobuf message msg,
// through every occurrence of each, and returns the values of the last. Only
// length-delimited fields are found: messages, strings and bytes.
func path(msg []byte, nums ...uint64) [][]byte {
	found := [][]byte{msg}
	for _, num := range nums {
		var next [][]byte
		for _, m := range found {
			next = append(next, fields(m, num)...)
		}
		found = next
	}
	return found
}

// fields returns the values of msg's length-delimited fields numbered num.
// Just enough of the wire format to read a runtime config: a malformed
// message ends the walk.
func fields(msg []byte, num uint64) [][]byte {
	var found [][]byte
	for len(msg) > 0 {
		key, n := binary.Uvarint(msg)
		if n <= 0 {
			break
		}
		msg = msg[n:]
		var size uint64
		switch key & 7 {
		case 0:
			if _, n = binary.Uvarint(msg); n <= 0 {
				return found
			}
			msg = msg[n:]
			continue
		case 1:
			size = 8
		case 5:
			size = 4
		case 2:
			if size, n = binary.Uvarint(msg); n <= 0 {
				return found
			}
			msg = msg[n:]
		default:
			return found
		}
		if uint64(len(msg)) < size {
			break
		}
		if key&7 == 2 && key>>3 == num {
			found = append(found, msg[:size])
		}
		msg = msg[size:]
	}
	return found
}

func first(found [][]byte) []byte {
	if len(found) == 0 {
		return nil
	}
	return found[0]
}

// str is msg's first field numbered num, as a string.
func str(msg []byte, num uint64) string {
	return string(first(fields(msg, num)))
}
