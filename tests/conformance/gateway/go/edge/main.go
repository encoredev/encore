// Command edge serves the app's gateway with three Middleware.
//
// authenticate takes a bearer token, alice-token or bob-token, tells the
// service who the request is for in x-user, and answers the others 401.
// moved answers a route that moved with a redirect. billing logs each request
// once it is done, with who it was for.
package main

import (
	"context"
	"log"
	"log/slog"
	"net/http"
	"strings"

	"go.opentelemetry.io/otel/attribute"

	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/gateway"
)

// users are the bearer tokens the gateway accepts, and whom each is for.
var users = map[string]string{
	"alice-token": "alice",
	"bob-token":   "bob",
}

var authenticate = &gateway.Middleware{
	Name: "authenticate",
	OnRequest: func(ctx context.Context, req *gateway.Request) error {
		token, _ := strings.CutPrefix(req.Header("Authorization"), "Bearer ")
		user, ok := users[token]
		if !ok {
			return gateway.Reject(gateway.Unauthenticated, "missing or unknown token")
		}
		// Replaces whatever the client sent.
		req.SetHeader("x-user", user)
		req.SetAttributes(attribute.String("user.id", user))
		return nil
	},
}

var moved = &gateway.Middleware{
	Name:  "moved",
	Match: gateway.Path("/users/old"),
	OnRequest: func(ctx context.Context, req *gateway.Request) error {
		return gateway.Respond(http.StatusPermanentRedirect, http.Header{"Location": {"/users/me"}}, nil)
	},
}

var billing = &gateway.Middleware{
	Name: "billing",
	OnComplete: func(ctx context.Context, done *gateway.Completed) {
		user := done.Request.Header("x-user")
		if user == "" {
			user = "no one"
		}
		slog.InfoContext(ctx, "billed",
			"user", user,
			"method", done.Request.Method,
			"path", done.Request.Path,
			"status", done.Status,
			"duration", done.Duration,
		)
	},
}

func main() {
	slog.SetDefault(slog.New(env.NewLogHandler(&env.LogHandlerOptions{Name: "edge"})))
	if err := gateway.Serve(authenticate, moved, billing); err != nil {
		log.Fatal(err)
	}
}
