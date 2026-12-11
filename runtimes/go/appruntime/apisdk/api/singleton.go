//go:build encore_app

package api

import (
	"context"

	"github.com/benbjohnson/clock"

	encore "encore.dev"
	"encore.dev/appruntime/shared/appconf"
	"encore.dev/appruntime/shared/health"
	"encore.dev/appruntime/shared/jsonapi"
	"encore.dev/appruntime/shared/logging"
	"encore.dev/appruntime/shared/platform"
	"encore.dev/appruntime/shared/reqtrack"
	"encore.dev/appruntime/shared/testsupport"
	"encore.dev/metrics"
	"encore.dev/pubsub"
)

var Singleton = NewServer(
	appconf.Static, appconf.Runtime, reqtrack.Singleton, platform.Singleton,
	encore.Singleton, pubsub.Singleton, logging.RootLogger, metrics.Singleton,
	health.Singleton, testsupport.Singleton,
	jsonapi.Default, clock.New(),
)

// The egress check starts with the app, so it has tried by the time the
// startup probe first calls healthz.
func init() {
	if r := appconf.Runtime.EgressReadiness; r != nil {
		if c := health.NewEgressCheck(r.Targets, r.GiveUpAfter, logging.RootLogger); c != nil {
			health.Singleton.Register(c)
			go c.Run(context.Background())
		}
	}
}
