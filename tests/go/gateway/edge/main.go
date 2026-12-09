// Command edge serves the app's gateway with its Middleware: it
// authenticates each request by its bearer token, limits how fast each user
// makes requests, and logs each request once it is done, as billing would
// meter it.
package main

import (
	"context"
	"log"
	"log/slog"
	"strconv"
	"strings"
	"sync"
	"time"

	"go.opentelemetry.io/otel/attribute"

	"gateway-app/auth"

	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/gateway"
)

// tokens are the bearer tokens the gateway accepts, and whom each is for. A
// real app verifies a signed token with a secret instead.
var tokens = map[string]auth.UserInfo{
	"alice-token": {ID: "alice", Plan: "pro"},
	"bob-token":   {ID: "bob", Plan: "free"},
}

// perMinute is how many requests a user may make in a minute: a fourth is
// refused.
const perMinute = 3

// windows are each user's minute of requests: when it began, and how many
// were made in it. A real app counts where every instance of the gateway
// shares the counts, as in a Redis database.
var windows = struct {
	sync.Mutex
	byUser map[string]*window
}{byUser: map[string]*window{}}

type window struct {
	start time.Time
	n     int
}

// take counts a request of user's, and says whether it is within the user's
// rate; when it is not, also how long until the user's next window.
func take(user string) (ok bool, retry time.Duration) {
	windows.Lock()
	defer windows.Unlock()
	now := time.Now()
	w := windows.byUser[user]
	if w == nil || now.Sub(w.start) >= time.Minute {
		w = &window{start: now}
		windows.byUser[user] = w
	}
	w.n++
	if w.n <= perMinute {
		return true, 0
	}
	return false, w.start.Add(time.Minute).Sub(now)
}

// authenticate refuses requests without a known bearer token, and says whom
// the others are for.
var authenticate = &gateway.Middleware{
	Name: "authenticate",
	OnRequest: func(ctx context.Context, req *gateway.Request) error {
		token, ok := strings.CutPrefix(req.Header("Authorization"), "Bearer ")
		user, known := tokens[token]
		if !ok || !known {
			return gateway.Reject(gateway.Unauthenticated, "missing or unknown bearer token")
		}
		req.SetAttributes(attribute.String("user.id", user.ID))
		return gateway.Set(req, auth.User, user)
	},
}

// limit refuses a user's requests beyond their rate. A limiter that fails
// lets requests through.
var limit = &gateway.Middleware{
	Name:    "rate-limit",
	OnError: gateway.FailOpen,
	OnRequest: func(ctx context.Context, req *gateway.Request) error {
		user, _ := gateway.Get(req, auth.User)
		if ok, retry := take(user.ID); !ok {
			return gateway.Reject(gateway.ResourceExhausted, "too many requests").
				WithHeader("Retry-After", strconv.Itoa(int(retry.Seconds())+1))
		}
		return nil
	},
}

// billing logs each request once it is done, off its path: what a billing
// Middleware would meter.
var billing = &gateway.Middleware{
	Name: "billing",
	OnComplete: func(ctx context.Context, done *gateway.Completed) {
		user, _ := gateway.Get(done.Request, auth.User)
		slog.InfoContext(ctx, "request done",
			"user", user.ID,
			"service", done.Request.Service,
			"route", done.Request.Route,
			"status", done.Status,
			"rejected_by", done.RejectedBy,
			"duration", done.Duration,
		)
	},
}

func main() {
	slog.SetDefault(slog.New(env.NewLogHandler(&env.LogHandlerOptions{Name: "edge"})))
	if err := gateway.Serve(authenticate, limit, billing); err != nil {
		log.Fatal(err)
	}
}
