// Package env provides metadata about the running Encore application: its
// environment, build, and deployment ([AppMeta]), and the services, gateways,
// and frontends it reaches, looked up by name ([Service], [Gateway], and
// [Frontend]).
//
// For more information, see https://encore.dev/docs/develop/metadata.
package env

import (
	"encoding/json/v2"
	"sync"
	"time"

	"sdk.encore.dev/v2/appruntime/infrasdk/sdkcore"
	"sdk.encore.dev/v2/appruntime/shared/appconf"
)

// AppMeta returns metadata about the running application.
//
// Metadata is loaded from the Encore runtime on first use and cached for
// subsequent calls, so callers must not modify the returned value. Outside an
// Encore process, AppMeta returns empty metadata.
//
// AppMeta never returns nil.
func AppMeta() *AppMetadata { return meta() }

// meta reads the metadata from the SDK core (over the C ABI) on first use. The
// core holds the *effective* configuration: under `encore test` and `encore
// exec` it is supplied by the daemon over the orchestration stream and never
// reaches the process environment.
//
// Lazily, because constructing the core requires a runtime config; doing it at
// package init would make merely importing this package fatal outside an Encore
// process.
var meta = sync.OnceValue(loadMeta)

// wireMeta mirrors the JSON encoding of the core's AppMeta
// (crates/encore_sdk_core/src/meta/mod.rs). It exists so the public types below
// can stay Go-idiomatic — a typed time.Time rather than a string —
// independently of the wire shape.
type wireMeta struct {
	AppID       string `json:"app_id"`
	AppSlug     string `json:"app_slug"`
	Environment struct {
		Name  string `json:"name"`
		Type  string `json:"type"`
		Cloud string `json:"cloud"`
	} `json:"environment"`
	Build struct {
		Revision string `json:"revision"`
	} `json:"build"`
	Deploy struct {
		ID             string    `json:"id"`
		DeployTime     time.Time `json:"deploy_time"`
		HostedServices []struct {
			Name string `json:"name"`
		} `json:"hosted_services"`
		Worker *string `json:"worker"`
	} `json:"deploy"`
}

func loadMeta() *AppMetadata {
	if !appconf.UnderEncore() {
		// Not running under Encore, so there is no configuration to report and
		// nothing to ask the core about — booting it would be fatal. Report empty
		// metadata instead: calling AppMeta() outside an Encore process is not the
		// same as touching a resource, and a plain `go test` must not die for it.
		return &AppMetadata{}
	}

	data, err := sdkcore.AppMetaJSON()
	if err != nil {
		// The core reports metadata straight from the config it was built with;
		// a failure here means the core is unusable, not that the app is
		// unlinked. Fail loudly rather than hand back plausible-looking zeros.
		panic("encore: unable to read application metadata: " + err.Error())
	}

	var w wireMeta
	if err := json.Unmarshal(data, &w); err != nil {
		// A shape mismatch between the Go SDK and the core it is linked against
		// is a build problem (version skew), not a runtime condition.
		panic("encore: malformed application metadata from the SDK core: " + err.Error())
	}

	hosted := make([]HostedService, 0, len(w.Deploy.HostedServices))
	for _, svc := range w.Deploy.HostedServices {
		hosted = append(hosted, HostedService{Name: svc.Name})
	}

	return &AppMetadata{
		// AppID reports the application *slug* — the identifier `encore platform link`
		// establishes and the platform displays. The core's opaque `app_id` is
		// deliberately not published here; this field's meaning predates it.
		AppID: w.AppSlug,
		Environment: EnvironmentMeta{
			Name:  w.Environment.Name,
			Type:  EnvironmentType(w.Environment.Type),
			Cloud: CloudProvider(w.Environment.Cloud),
		},
		Build: BuildMeta{
			Revision: w.Build.Revision,
		},
		Deploy: DeployMeta{
			ID:             w.Deploy.ID,
			Time:           w.Deploy.DeployTime,
			HostedServices: hosted,
			Worker:         deref(w.Deploy.Worker),
		},
	}
}

// AppMetadata contains metadata about the running Encore application.
type AppMetadata struct {
	// AppID is the application slug. If the application is not linked to the
	// Encore platform, AppID is empty.
	//
	// To link to the Encore platform, run `encore platform link` in the root
	// directory of your Encore app.
	AppID string

	// Environment describes the environment the application is running in.
	Environment EnvironmentMeta

	// Build describes the running build of the application.
	Build BuildMeta

	// Deploy describes the current deployment of the application.
	Deploy DeployMeta
}

// EnvironmentMeta describes the environment the application is running in.
type EnvironmentMeta struct {
	// Name is the name of the environment. For local development, this is
	// "local".
	Name string

	// Type is the type of environment the application is running in. For local
	// development, this is EnvDevelopment paired with CloudLocal.
	Type EnvironmentType

	// Cloud is the cloud provider hosting this environment. For local
	// development, this is CloudLocal.
	Cloud CloudProvider
}

// BuildMeta describes the running build of the application.
type BuildMeta struct {
	// Revision is the Git commit hash that this build was created from.
	Revision string
}

// DeployMeta describes the current deployment of the application.
type DeployMeta struct {
	// ID is the deployment ID assigned by the Encore Platform.
	ID string

	// Time is when the Encore Platform deployed this build to the environment.
	Time time.Time

	// HostedServices lists the services hosted by this deployment.
	HostedServices []HostedService

	// Worker is the name of the service worker running in this process, as
	// declared in the "workers" section of encore.service.json. It is empty
	// for the service's main process.
	Worker string
}

func deref(s *string) string {
	if s == nil {
		return ""
	}
	return *s
}

// HostedService describes a service hosted by this deployment.
type HostedService struct {
	// Name is the name of the service.
	Name string
}

// EnvironmentType represents the type of environment.
//
// For more information, see https://encore.dev/docs/deploy/environments#environment-types.
//
// Additional environment types may be added in the future.
type EnvironmentType string

const (
	// EnvProduction represents a production environment.
	EnvProduction EnvironmentType = "production"

	// EnvDevelopment represents a long-lived non-production environment, such
	// as a staging or development environment.
	EnvDevelopment EnvironmentType = "development"

	// EnvEphemeral represents a short-lived non-production environment, such as
	// a preview environment tied to a pull request.
	EnvEphemeral EnvironmentType = "ephemeral"

	// EnvLocal represents the local development environment when running
	// `encore run` or `encore test`.
	//
	// Deprecated: Encore no longer returns EnvLocal. Identify local
	// environments by checking EnvDevelopment && CloudLocal instead. This
	// constant will be removed in a future version of Encore.
	EnvLocal EnvironmentType = "local"

	// EnvTest represents a test environment.
	EnvTest EnvironmentType = "test"
)

// Set describes a set of environments using Encore's envset syntax, parsed and
// validated statically at compile time.
//
// Examples:
//
//	"production"
//	"production | development"
//	"production | name(staging)"
//	"deployed ~ preview"
//	"production & cloud(aws)"
//	`production & region(glob:"eu-*")`
type Set string

const (
	// Production matches all production environments.
	Production Set = "production"
	// Development matches all long-lived cloud development environments.
	Development Set = "development"
	// Preview matches all ephemeral / PR preview environments.
	Preview Set = "preview"
	// Local matches local development (`encore run`).
	Local Set = "local"
	// Test matches automated test runs (`encore test`).
	Test Set = "test"
	// Deployed matches all cloud-deployed environments (production, development, and preview).
	Deployed Set = "deployed"
	// All matches every environment.
	All Set = "all"
	// None matches no environments.
	None Set = "none"
)

// CloudProvider represents the cloud provider hosting this environment.
//
// For more information, see https://encore.dev/docs/deploy/own-cloud.
//
// Additional cloud providers may be added in the future.
type CloudProvider string

const (
	CloudAWS   CloudProvider = "aws"
	CloudGCP   CloudProvider = "gcp"
	CloudAzure CloudProvider = "azure"

	// EncoreCloud is Encore's own cloud offering and the default provider for
	// new environments.
	EncoreCloud CloudProvider = "encore"

	// CloudLocal indicates the application is running locally via the Encore
	// CLI (`encore run` or `encore test`).
	CloudLocal CloudProvider = "local"
)
